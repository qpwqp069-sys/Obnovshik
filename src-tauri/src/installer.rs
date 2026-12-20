use crate::config::{AppConfig, InstallMode};
use crate::downloads_state::{
    get_recorded_file_path, resolve_downloads_dir, sanitize_download_filename,
    save_download_record_and_cleanup_old,
};
use crate::github::{
    await_cancellable, build_unique_temp_path, download_to_path_streaming_callback, emit_progress,
    AssetFetchError, DownloadCancelRegistry, InstallProgressEvent, InstallStage, RedirectPolicy,
    TempFileGuard,
};
use crate::tray::update_tray_activity_tooltip;
use crate::sources::{resolve_download_target, ResolveDownloadError};
use crate::version::normalize_version;
use reqwest::Client;
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::AppHandle;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_CAPTURE_BYTES: usize = 8192;
const MAX_SNIPPET_CHARS: usize = 240;
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

/// Состояние очереди установок: гарантирует строго последовательное скачивание и установку.
pub struct InstallLock(pub Mutex<()>);

impl InstallLock {
    pub fn new() -> Self {
        Self(Mutex::new(()))
    }
}

/// Результат завершения дочернего процесса установщика или деинсталлятора.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessOutcome {
    Success,
    RebootRequired,
    CancelledByUser,
}

/// Результат успешной установки или обновления программы.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallSuccess {
    pub tag: String,
    pub reboot_required: bool,
}

/// Ошибка конвейера скачивания/установки с отделением отсутствия GitHub-ассета и отмены от прочих сбоев.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallPipelineError {
    GithubAssetMissing { failed_tag: String, message: String },
    Cancelled,
    CancelledByUser,
    Final(String),
}

fn map_download_error(
    err: AssetFetchError,
    tag: &str,
    allow_github_fallback: bool,
) -> InstallPipelineError {
    match err {
        AssetFetchError::NotFound(msg) if allow_github_fallback => {
            InstallPipelineError::GithubAssetMissing {
                failed_tag: tag.to_string(),
                message: msg,
            }
        }
        AssetFetchError::Cancelled => InstallPipelineError::Cancelled,
        other => InstallPipelineError::Final(other.into_message()),
    }
}

/// Скачивает и (для `silent`/`interactive`) устанавливает/обновляет программу под блокировкой очереди.
/// При `target_tag = Some(...)` скачивает строго заданный тег без права повторного fallback.
#[allow(clippy::too_many_arguments)]
pub async fn download_and_install_sequential(
    app: &AppConfig,
    known_tag: Option<String>,
    target_tag: Option<String>,
    head_client: &Client,
    download_client: &Client,
    install_lock: &InstallLock,
    cancel_registry: &DownloadCancelRegistry,
    app_handle: &AppHandle,
) -> Result<InstallSuccess, InstallPipelineError> {
    let _queue_guard = install_lock.0.lock().await;

    let result = execute_install_pipeline(
        app,
        known_tag,
        target_tag,
        head_client,
        download_client,
        cancel_registry,
        app_handle,
    )
    .await;

    if let Ok(ref ok) = result {
        let message = ok
            .reboot_required
            .then(|| "Требуется перезагрузка компьютера".to_string());
        emit_progress(
            app_handle,
            InstallProgressEvent {
                app_id: app.id.clone(),
                stage: InstallStage::Completed,
                downloaded_bytes: 0,
                total_bytes: None,
                percent: Some(100.0),
                message,
                fallback_tag: None,
                fallback_version: None,
            },
        );
    }

    result
}

async fn execute_install_pipeline(
    app: &AppConfig,
    known_tag: Option<String>,
    target_tag: Option<String>,
    head_client: &Client,
    download_client: &Client,
    cancel_registry: &DownloadCancelRegistry,
    app_handle: &AppHandle,
) -> Result<InstallSuccess, InstallPipelineError> {
    let explicit_target = target_tag.filter(|t| !t.trim().is_empty());
    let has_explicit_target = explicit_target.is_some();

    let mut cancel_reg = cancel_registry.register(&app.id);

    emit_progress(
        app_handle,
        InstallProgressEvent {
            app_id: app.id.clone(),
            stage: InstallStage::Downloading,
            downloaded_bytes: 0,
            total_bytes: None,
            percent: Some(0.0),
            message: None,
            fallback_tag: None,
            fallback_version: None,
        },
    );

    update_tray_activity_tooltip(
        app_handle,
        Some(format!("подготовка {}…", app.name)),
    );

    let resolved = await_cancellable(
        Some(&mut cancel_reg.rx),
        resolve_download_target(
            head_client,
            download_client,
            app,
            known_tag,
            explicit_target,
        ),
    )
    .await
    .map_err(|()| InstallPipelineError::Cancelled)?
    .map_err(|err| match err {
        ResolveDownloadError::GithubAssetMissing { failed_tag, message }
            if !has_explicit_target =>
        {
            InstallPipelineError::GithubAssetMissing {
                failed_tag,
                message,
            }
        }
        ResolveDownloadError::GithubAssetMissing { message, .. }
        | ResolveDownloadError::Other(message) => InstallPipelineError::Final(message),
    })?;

    let allow_download_fallback = resolved.is_github && !has_explicit_target;

    if app.effective_install_mode() == InstallMode::Download {
        execute_portable_download(
            app,
            &resolved,
            download_client,
            allow_download_fallback,
            &mut cancel_reg.rx,
            app_handle,
        )
        .await?;
        drop(cancel_reg);
        return Ok(InstallSuccess {
            tag: resolved.tag,
            reboot_required: false,
        });
    }

    let temp_path = build_unique_temp_path(&app.id, &resolved.filename);
    let temp_guard = stream_app_download(
        download_client,
        &resolved.url,
        &resolved.policy,
        temp_path,
        app,
        resolved.expected_sha256.as_deref(),
        resolved.suggest_vpn_on_timeout,
        &mut cancel_reg.rx,
        app_handle,
    )
    .await
    .map_err(|err| map_download_error(err, &resolved.tag, allow_download_fallback))?;

    // Снимаем регистрацию отмены до запуска .exe/.msi, чтобы не прерывать системный установщик.
    drop(cancel_reg);

    update_tray_activity_tooltip(
        app_handle,
        Some(format!("установка {}…", app.name)),
    );

    emit_progress(
        app_handle,
        InstallProgressEvent {
            app_id: app.id.clone(),
            stage: InstallStage::Installing,
            downloaded_bytes: 0,
            total_bytes: None,
            percent: None,
            message: None,
            fallback_tag: None,
            fallback_version: None,
        },
    );

    let effective_args = if app.effective_install_mode() == InstallMode::Interactive {
        &[][..]
    } else {
        &app.silent_args[..]
    };

    let outcome = run_installer(&temp_guard.path, effective_args, &app.name)
        .await
        .map_err(InstallPipelineError::Final)?;
    match outcome {
        ProcessOutcome::Success => Ok(InstallSuccess {
            tag: resolved.tag,
            reboot_required: false,
        }),
        ProcessOutcome::RebootRequired => Ok(InstallSuccess {
            tag: resolved.tag,
            reboot_required: true,
        }),
        ProcessOutcome::CancelledByUser => Err(InstallPipelineError::CancelledByUser),
    }
}

async fn execute_portable_download(
    app: &AppConfig,
    resolved: &crate::sources::ResolvedDownload,
    download_client: &Client,
    allow_download_fallback: bool,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    app_handle: &AppHandle,
) -> Result<(), InstallPipelineError> {
    let safe_filename =
        sanitize_download_filename(&resolved.filename).map_err(InstallPipelineError::Final)?;
    let downloads_dir = resolve_downloads_dir().map_err(InstallPipelineError::Final)?;
    let old_file_path = get_recorded_file_path(&app.id).map_err(InstallPipelineError::Final)?;

    let target_path = downloads_dir.join(&safe_filename);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let part_path = downloads_dir.join(format!(
        "{safe_filename}.{}.{nonce}.obnovshik.part",
        std::process::id()
    ));

    let mut part_guard = stream_app_download(
        download_client,
        &resolved.url,
        &resolved.policy,
        part_path,
        app,
        resolved.expected_sha256.as_deref(),
        resolved.suggest_vpn_on_timeout,
        cancel_rx,
        app_handle,
    )
    .await
    .map_err(|err| map_download_error(err, &resolved.tag, allow_download_fallback))?;

    std::fs::rename(&part_guard.path, &target_path)
        .map_err(|err| {
            InstallPipelineError::Final(format!(
                "Не удалось сохранить файл «{safe_filename}» в папку «Загрузки» (возможно, программа сейчас запущена): {err}"
            ))
        })?;
    part_guard.disarm();

    let clean_version = normalize_version(&resolved.tag)
        .map(|v| v.clean)
        .unwrap_or_else(|_| resolved.tag.clone());

    save_download_record_and_cleanup_old(
        &app.id,
        clean_version,
        resolved.tag.clone(),
        &target_path,
        safe_filename,
        old_file_path.as_deref(),
        &downloads_dir,
    )
    .map_err(InstallPipelineError::Final)
}

#[allow(clippy::too_many_arguments)]
async fn stream_app_download(
    client: &Client,
    url: &str,
    policy: &RedirectPolicy,
    target_path: std::path::PathBuf,
    app: &AppConfig,
    expected_sha256: Option<&str>,
    suggest_vpn_on_timeout: bool,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    app_handle: &AppHandle,
) -> Result<TempFileGuard, AssetFetchError> {
    update_tray_activity_tooltip(
        app_handle,
        Some(format!("скачивание {}…", app.name)),
    );

    let app_id = app.id.clone();
    let app_name = app.name.clone();
    let handle_clone = app_handle.clone();

    download_to_path_streaming_callback(
        client,
        url,
        policy,
        target_path,
        expected_sha256,
        suggest_vpn_on_timeout,
        Some(cancel_rx),
        move |downloaded_bytes, total_bytes, percent| {
            let pct_suffix = percent
                .map(|p| format!(" ({}%)", p.round() as u64))
                .unwrap_or_default();
            update_tray_activity_tooltip(
                &handle_clone,
                Some(format!("скачивание {app_name}{pct_suffix}")),
            );
            emit_progress(
                &handle_clone,
                InstallProgressEvent {
                    app_id: app_id.clone(),
                    stage: InstallStage::Downloading,
                    downloaded_bytes,
                    total_bytes,
                    percent,
                    message: None,
                    fallback_tag: None,
                    fallback_version: None,
                },
            );
        },
    )
    .await
}

/// Запускает `.msi` (через `msiexec /i <путь> /qn /norestart`), либо `.exe` с `silent_args`,
/// либо интерактивный мастер `.exe` при пустом `silent_args` и ждёт его завершения.
async fn run_installer(
    installer_path: &Path,
    silent_args: &[String],
    app_name: &str,
) -> Result<ProcessOutcome, String> {
    let is_msi = installer_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("msi"));
    let is_interactive_exe = !is_msi && silent_args.is_empty();

    if is_msi {
        let path_str = installer_path.to_str().ok_or_else(|| {
            format!("Некорректный путь к MSI-установщику для «{app_name}»")
        })?;
        let args = vec![
            "/i".to_string(),
            path_str.to_string(),
            "/qn".to_string(),
            "/norestart".to_string(),
        ];
        run_process_with_output(Path::new("msiexec"), &args, false, app_name, "Установщик").await
    } else {
        run_process_with_output(
            installer_path,
            silent_args,
            is_interactive_exe,
            app_name,
            "Установщик",
        )
        .await
    }
}

/// Запускает дочерний процесс установщика или деинсталлятора, при тихом режиме скрывает консоль,
/// ждёт завершения и захватывает `stderr`/`stdout` при ненулевом коде возврата.
pub(crate) async fn run_process_with_output(
    program: &Path,
    args: &[String],
    is_interactive: bool,
    app_name: &str,
    tool_label: &str,
) -> Result<ProcessOutcome, String> {
    let mut command = tokio::process::Command::new(program);
    if !args.is_empty() {
        command.args(args.iter().map(OsStr::new));
    }

    command.stdout(Stdio::piped()).stderr(Stdio::piped());

    #[cfg(windows)]
    if !is_interactive {
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let action_noun = if tool_label == "Деинсталлятор" {
        "удаление"
    } else {
        "установка"
    };

    let mut child = command.spawn().map_err(|err| {
        if err.raw_os_error() == Some(740) || err.kind() == ErrorKind::PermissionDenied {
            format!(
                "Недостаточно прав администратора для запуска «{app_name}» (ошибка 740). В режиме разработки (tauri dev) запустите терминал от имени администратора."
            )
        } else {
            format!("Не удалось запустить {tool_label} для «{app_name}»: {err}")
        }
    })?;

    let stdout_handle = spawn_pipe_reader(child.stdout.take());
    let stderr_handle = spawn_pipe_reader(child.stderr.take());

    let status = child.wait().await.map_err(|err| {
        format!("Ошибка ожидания завершения ({tool_label}) для «{app_name}»: {err}")
    })?;

    match classify_process_exit_code(status.code()) {
        Some(outcome) => {
            abort_reader(stdout_handle);
            abort_reader(stderr_handle);
            Ok(outcome)
        }
        None => {
            let stderr_text = collect_stream_output(stderr_handle).await;
            let stdout_text = collect_stream_output(stdout_handle).await;
            Err(format_process_error(
                tool_label,
                action_noun,
                app_name,
                status.code(),
                &stderr_text,
                &stdout_text,
            ))
        }
    }
}

pub(crate) fn classify_process_exit_code(code: Option<i32>) -> Option<ProcessOutcome> {
    match code {
        Some(0) => Some(ProcessOutcome::Success),
        Some(3010) => Some(ProcessOutcome::RebootRequired),
        Some(1223) => Some(ProcessOutcome::CancelledByUser),
        _ => None,
    }
}

fn spawn_pipe_reader<R>(reader: Option<R>) -> Option<JoinHandle<Vec<u8>>>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut reader = reader?;
    Some(tokio::spawn(async move {
        let mut captured = Vec::new();
        let mut chunk = [0u8; 1024];
        while let Ok(read_len) = reader.read(&mut chunk).await {
            if read_len == 0 {
                break;
            }
            if captured.len() < MAX_CAPTURE_BYTES {
                let remaining = MAX_CAPTURE_BYTES - captured.len();
                let to_copy = remaining.min(read_len);
                captured.extend_from_slice(&chunk[..to_copy]);
            }
        }
        captured
    }))
}

fn abort_reader(handle: Option<JoinHandle<Vec<u8>>>) {
    if let Some(h) = handle {
        h.abort();
    }
}

async fn collect_stream_output(handle: Option<JoinHandle<Vec<u8>>>) -> String {
    let Some(mut handle) = handle else {
        return String::new();
    };

    match tokio::time::timeout(OUTPUT_DRAIN_TIMEOUT, &mut handle).await {
        Ok(Ok(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
        Ok(Err(_)) => String::new(),
        Err(_) => {
            handle.abort();
            String::new()
        }
    }
}

fn format_process_error(
    tool_label: &str,
    action_noun: &str,
    app_name: &str,
    exit_code: Option<i32>,
    stderr: &str,
    stdout: &str,
) -> String {
    let base = match exit_code {
        Some(code) => format!("{tool_label} «{app_name}» завершился с кодом ошибки {code}"),
        None => format!("Операция ({action_noun}) для «{app_name}» была прервана системой"),
    };

    let snippet = pick_output_snippet(stderr, stdout);
    match snippet {
        Some(details) => format!("{base}: {details}"),
        None => base,
    }
}

#[cfg(test)]
fn format_installer_error(
    app_name: &str,
    exit_code: Option<i32>,
    stderr: &str,
    stdout: &str,
) -> String {
    format_process_error("Установщик", "установка", app_name, exit_code, stderr, stdout)
}

fn pick_output_snippet(stderr: &str, stdout: &str) -> Option<String> {
    let clean_err = normalize_snippet(stderr);
    if !clean_err.is_empty() {
        return Some(clean_err);
    }
    let clean_out = normalize_snippet(stdout);
    if !clean_out.is_empty() {
        return Some(clean_out);
    }
    None
}

fn normalize_snippet(raw: &str) -> String {
    let collapsed = raw
        .replace('\0', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    let mut chars = collapsed.chars();
    let truncated: String = chars.by_ref().take(MAX_SNIPPET_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_installer_error_with_stderr_or_stdout() {
        let with_err = format_installer_error(
            "AmneziaVPN",
            Some(1),
            "  Unknown\n  option: --confirm-command \0",
            "ignored stdout",
        );
        assert_eq!(
            with_err,
            "Установщик «AmneziaVPN» завершился с кодом ошибки 1: Unknown option: --confirm-command"
        );

        let with_out = format_installer_error("App", Some(2), "   ", "Failed to unpack");
        assert_eq!(
            with_out,
            "Установщик «App» завершился с кодом ошибки 2: Failed to unpack"
        );

        let without_output = format_installer_error("App", Some(1603), "", "");
        assert_eq!(
            without_output,
            "Установщик «App» завершился с кодом ошибки 1603"
        );
    }

    #[test]
    fn explicit_target_tag_disables_fallback_even_on_not_found() {
        let not_found_err = AssetFetchError::NotFound(
            "В релизе v7.5.2 для «Telegram Desktop» не найден файл".to_string(),
        );
        let mapped_explicit = map_download_error(not_found_err.clone(), "v7.5.2", false);
        assert!(matches!(mapped_explicit, InstallPipelineError::Final(_)));

        let mapped_auto = map_download_error(not_found_err, "v7.5.3", true);
        assert!(matches!(
            mapped_auto,
            InstallPipelineError::GithubAssetMissing { ref failed_tag, .. } if failed_tag == "v7.5.3"
        ));

        let network_err = AssetFetchError::Other("Сетевая ошибка при скачивании файла".to_string());
        let mapped_network = map_download_error(network_err, "v7.5.3", true);
        assert!(matches!(mapped_network, InstallPipelineError::Final(_)));
    }

    #[test]
    fn classifies_installer_exit_codes_0_3010_and_1223() {
        assert_eq!(classify_process_exit_code(Some(0)), Some(ProcessOutcome::Success));
        assert_eq!(
            classify_process_exit_code(Some(3010)),
            Some(ProcessOutcome::RebootRequired)
        );
        assert_eq!(
            classify_process_exit_code(Some(1223)),
            Some(ProcessOutcome::CancelledByUser)
        );
        assert_eq!(classify_process_exit_code(Some(1603)), None);
        assert_eq!(classify_process_exit_code(None), None);
    }
}
