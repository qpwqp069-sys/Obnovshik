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
use crate::logger;
use crate::sources::{resolve_download_target, ResolveDownloadError};
use crate::tray::update_tray_activity_tooltip;
use crate::version::normalize_version;
use reqwest::Client;
use std::ffi::OsStr;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::AppHandle;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_CAPTURE_BYTES: usize = 8192;
const MAX_MSI_LOG_TAIL_BYTES: u64 = 4096;
const MAX_SNIPPET_CHARS: usize = 240;
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);
const SILENT_PROCESS_TIMEOUT: Duration = Duration::from_secs(600);
const RENAME_RETRY_DELAYS_MS: &[u64] = &[50, 100, 200, 400];

static TEMP_NONCE: AtomicU64 = AtomicU64::new(0);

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

struct ProcessRunError {
    exit_code: Option<i32>,
    message: String,
}

struct CapturedPipe {
    handle: JoinHandle<()>,
    buffer: Arc<StdMutex<Vec<u8>>>,
}

fn next_temp_nonce() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
    format!("{}.{ms}.{seq}", std::process::id())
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

    update_tray_activity_tooltip(app_handle, Some(format!("подготовка {}…", app.name)));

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
        ResolveDownloadError::GithubAssetMissing {
            failed_tag,
            message,
        } if !has_explicit_target => InstallPipelineError::GithubAssetMissing {
            failed_tag,
            message,
        },
        ResolveDownloadError::GithubAssetMissing { message, .. }
        | ResolveDownloadError::Other(message) => InstallPipelineError::Final(message),
    })?;

    let allow_download_fallback = resolved.is_github && !has_explicit_target;
    let effective_mode = app.effective_install_mode();

    if effective_mode == InstallMode::Download {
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

    update_tray_activity_tooltip(app_handle, Some(format!("установка {}…", app.name)));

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

    let effective_args = if effective_mode == InstallMode::Interactive {
        &[][..]
    } else {
        &app.silent_args[..]
    };

    let outcome = run_installer(&temp_guard.path, effective_args, effective_mode, &app.name)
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

fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..=RENAME_RETRY_DELAYS_MS.len() {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let retryable = err.kind() == ErrorKind::PermissionDenied
                    || matches!(err.raw_os_error(), Some(5 | 32 | 33));
                last_err = Some(err);
                if !retryable || attempt >= RENAME_RETRY_DELAYS_MS.len() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(RENAME_RETRY_DELAYS_MS[attempt]));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("неизвестная ошибка переименования")))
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
    let nonce = next_temp_nonce();
    let part_path = downloads_dir.join(format!("{safe_filename}.{nonce}.obnovshik.part"));
    let backup_path = downloads_dir.join(format!("{safe_filename}.{nonce}.obnovshik.bak"));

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

    let created_backup = tokio::task::spawn_blocking({
        let part = part_guard.path.clone();
        let target = target_path.clone();
        let backup = backup_path.clone();
        let safe_filename = safe_filename.clone();
        move || -> Result<bool, String> {
            let had_existing = target.exists();
            if had_existing {
                rename_with_retry(&target, &backup).map_err(|err| {
                    format!(
                        "Не удалось заменить файл «{safe_filename}» в папке «Загрузки» (возможно, программа сейчас запущена): {err}"
                    )
                })?;
            }

            if let Err(err) = rename_with_retry(&part, &target) {
                if had_existing {
                    if let Err(rb_err) = rename_with_retry(&backup, &target) {
                        logger::log_line(&format!(
                            "Не удалось восстановить резервную копию «{safe_filename}» после ошибки замены: {rb_err}"
                        ));
                    }
                }
                return Err(format!(
                    "Не удалось сохранить файл «{safe_filename}» в папку «Загрузки» (возможно, программа сейчас запущена): {err}"
                ));
            }
            Ok(had_existing)
        }
    })
    .await
    .map_err(|err| InstallPipelineError::Final(format!("Сбой сохранения файла «{safe_filename}»: {err}")))?
    .map_err(InstallPipelineError::Final)?;

    part_guard.disarm();

    let clean_version = normalize_version(&resolved.tag)
        .map(|v| v.clean)
        .unwrap_or_else(|_| resolved.tag.clone());

    let save_res = save_download_record_and_cleanup_old(
        &app.id,
        clean_version,
        resolved.tag.clone(),
        &target_path,
        safe_filename.clone(),
        old_file_path.as_deref(),
        &downloads_dir,
    );

    if let Err(err) = save_res {
        if created_backup {
            let rollback_res = tokio::task::spawn_blocking({
                let backup = backup_path.clone();
                let target = target_path.clone();
                move || rename_with_retry(&backup, &target)
            })
            .await;
            match rollback_res {
                Ok(Ok(())) => logger::log_line(&format!(
                    "Откат «{safe_filename}» из резервной копии после ошибки записи журнала загрузок"
                )),
                other => logger::log_line(&format!(
                    "Не удалось выполнить откат «{safe_filename}» из резервной копии: {other:?}"
                )),
            }
        }
        return Err(InstallPipelineError::Final(err));
    }

    if created_backup {
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(&backup_path)).await;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn stream_app_download(
    client: &Client,
    url: &str,
    policy: &RedirectPolicy,
    target_path: PathBuf,
    app: &AppConfig,
    expected_sha256: Option<&str>,
    suggest_vpn_on_timeout: bool,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    app_handle: &AppHandle,
) -> Result<TempFileGuard, AssetFetchError> {
    update_tray_activity_tooltip(app_handle, Some(format!("скачивание {}…", app.name)));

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

/// Возвращает полный путь к системному `msiexec.exe` (`%SystemRoot%\System32\msiexec.exe`).
#[cfg(windows)]
pub(crate) fn resolve_msiexec_path() -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    let mut buf = vec![0u16; 260];
    // SAFETY: `buf` валидный буфер из `buf.len()` UTF-16 единиц.
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) };
    if len > 0 && (len as usize) < buf.len() {
        let dir = PathBuf::from(OsString::from_wide(&buf[..len as usize]));
        let candidate = dir.join("msiexec.exe");
        if candidate.is_file() {
            return candidate;
        }
    }

    if let Some(root) = std::env::var_os("SystemRoot").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(root).join("System32").join("msiexec.exe");
        if candidate.is_file() {
            return candidate;
        }
    }

    PathBuf::from("msiexec.exe")
}

#[cfg(not(windows))]
pub(crate) fn resolve_msiexec_path() -> PathBuf {
    PathBuf::from("msiexec")
}

pub(crate) fn build_msi_install_args(
    path_str: &str,
    is_interactive: bool,
    log_path: Option<&Path>,
) -> Vec<String> {
    let mut args = vec!["/i".to_string(), path_str.to_string()];
    if !is_interactive {
        args.push("/qn".to_string());
        args.push("/norestart".to_string());
        if let Some(log) = log_path {
            args.push("/l*v".to_string());
            args.push(log.to_string_lossy().into_owned());
        }
    }
    args
}

/// Запускает `.msi` (в тихом режиме через `msiexec /i <путь> /qn /norestart /l*v <log>`,
/// в интерактивном — `msiexec /i <путь>`), либо `.exe` с `silent_args`,
/// либо интерактивный мастер `.exe` при пустом `silent_args` и ждёт его завершения.
async fn run_installer(
    installer_path: &Path,
    silent_args: &[String],
    install_mode: InstallMode,
    app_name: &str,
) -> Result<ProcessOutcome, String> {
    let is_msi = installer_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("msi"));

    if is_msi {
        let path_str = installer_path
            .to_str()
            .ok_or_else(|| format!("Некорректный путь к MSI-установщику для «{app_name}»"))?;
        let is_interactive = install_mode == InstallMode::Interactive;
        let log_guard = if !is_interactive {
            let log_path = std::env::temp_dir().join(format!("obnovshik-msi-{}.log", next_temp_nonce()));
            Some(TempFileGuard::new(log_path))
        } else {
            None
        };
        let args = build_msi_install_args(
            path_str,
            is_interactive,
            log_guard.as_ref().map(|g| g.path.as_path()),
        );
        let msiexec = resolve_msiexec_path();
        let res = run_process_detailed(
            &msiexec,
            &args,
            &[],
            is_interactive,
            app_name,
            "Установщик",
        )
        .await;

        match res {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                if let Some(ref guard) = log_guard {
                    let tail = read_log_tail_async(guard.path.clone()).await;
                    if !tail.is_empty() {
                        logger::log_line(&format!(
                            "Хвост MSI-лога для «{app_name}» (код {:?}): {tail}",
                            err.exit_code
                        ));
                        if matches!(err.exit_code, Some(1603 | 1618 | 1605)) {
                            let snippet = normalize_snippet(&tail);
                            if !snippet.is_empty() {
                                return Err(format!("{} | MSI-лог: {snippet}", err.message));
                            }
                        }
                    }
                }
                Err(err.message)
            }
        }
    } else {
        let is_interactive_exe = if install_mode == InstallMode::Interactive {
            true
        } else if silent_args.is_empty() {
            logger::log_line(&format!(
                "Предупреждение: для «{app_name}» выбран режим Silent, но silent_args пуст — запускаем установщик в интерактивном режиме без CREATE_NO_WINDOW"
            ));
            true
        } else {
            false
        };

        run_process_with_raw_args(
            installer_path,
            silent_args,
            &[],
            is_interactive_exe,
            app_name,
            "Установщик",
        )
        .await
    }
}

async fn read_log_tail_async(path: PathBuf) -> String {
    tokio::task::spawn_blocking(move || {
        let Ok(mut file) = std::fs::File::open(&path) else {
            return String::new();
        };
        let Ok(meta) = file.metadata() else {
            return String::new();
        };
        let len = meta.len();
        if len == 0 {
            return String::new();
        }
        let mut start = len.saturating_sub(MAX_MSI_LOG_TAIL_BYTES);
        // Не сдвигаемся на нечётную позицию внутри UTF-16LE-лога MSI.
        if start > 0 && (start % 2) != 0 {
            start = start.saturating_add(1).min(len);
        }
        if file.seek(SeekFrom::Start(start)).is_err() {
            return String::new();
        }
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() {
            return String::new();
        }
        decode_process_output(&buf)
    })
    .await
    .unwrap_or_default()
}

/// Запускает дочерний процесс установщика или деинсталлятора (поддерживая `raw_args` для NSIS `/D=...`),
/// при тихом режиме скрывает консоль, ограничивает ожидание 10 минутами и захватывает `stderr`/`stdout`.
pub(crate) async fn run_process_with_raw_args(
    program: &Path,
    args: &[String],
    raw_args: &[String],
    is_interactive: bool,
    app_name: &str,
    tool_label: &str,
) -> Result<ProcessOutcome, String> {
    run_process_detailed(program, args, raw_args, is_interactive, app_name, tool_label)
        .await
        .map_err(|err| err.message)
}

async fn run_process_detailed(
    program: &Path,
    args: &[String],
    raw_args: &[String],
    is_interactive: bool,
    app_name: &str,
    tool_label: &str,
) -> Result<ProcessOutcome, ProcessRunError> {
    let mut command = tokio::process::Command::new(program);
    if !args.is_empty() {
        command.args(args.iter().map(OsStr::new));
    }
    for raw in raw_args {
        #[cfg(windows)]
        command.raw_arg(raw);
        #[cfg(not(windows))]
        command.arg(raw);
    }

    if is_interactive {
        command.stdout(Stdio::null()).stderr(Stdio::null());
    } else {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }

    #[cfg(windows)]
    if !is_interactive {
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let action_noun = if tool_label == "Деинсталлятор" {
        "удаление"
    } else {
        "установка"
    };

    let mut child = command.spawn().map_err(|err| ProcessRunError {
        exit_code: None,
        message: format_spawn_error(&err, app_name, tool_label),
    })?;

    let stdout_pipe = if is_interactive {
        None
    } else {
        spawn_pipe_reader(child.stdout.take())
    };
    let stderr_pipe = if is_interactive {
        None
    } else {
        spawn_pipe_reader(child.stderr.take())
    };

    let status = if is_interactive {
        child.wait().await.map_err(|err| ProcessRunError {
            exit_code: None,
            message: format!(
                "Ошибка ожидания завершения ({tool_label}) для «{app_name}»: {err}"
            ),
        })?
    } else {
        match tokio::time::timeout(SILENT_PROCESS_TIMEOUT, child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => {
                abort_reader(stdout_pipe);
                abort_reader(stderr_pipe);
                return Err(ProcessRunError {
                    exit_code: None,
                    message: format!(
                        "Ошибка ожидания завершения ({tool_label}) для «{app_name}»: {err}"
                    ),
                });
            }
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                abort_reader(stdout_pipe);
                abort_reader(stderr_pipe);
                return Err(ProcessRunError {
                    exit_code: None,
                    message: format!(
                        "{tool_label} «{app_name}» не завершился за 10 минут и был остановлен. Проверьте, не ожидает ли процесс скрытого диалога, или повторите попытку в интерактивном режиме"
                    ),
                });
            }
        }
    };

    match classify_process_exit_code(status.code()) {
        Some(outcome) => {
            abort_reader(stdout_pipe);
            abort_reader(stderr_pipe);
            Ok(outcome)
        }
        None => {
            let stderr_text = collect_stream_output(stderr_pipe).await;
            let stdout_text = collect_stream_output(stdout_pipe).await;
            Err(ProcessRunError {
                exit_code: status.code(),
                message: format_process_error(
                    tool_label,
                    action_noun,
                    app_name,
                    status.code(),
                    &stderr_text,
                    &stdout_text,
                ),
            })
        }
    }
}

fn format_spawn_error(err: &std::io::Error, app_name: &str, tool_label: &str) -> String {
    match err.raw_os_error() {
        Some(740) => format!(
            "Требуется запуск от имени администратора для «{app_name}» (ошибка 740). В режиме разработки (tauri dev) запустите терминал от имени администратора."
        ),
        Some(5) => format!(
            "Доступ к файлу «{app_name}» запрещён (ошибка 5): проверьте права доступа или карантин антивируса"
        ),
        _ => format!("Не удалось запустить {tool_label} для «{app_name}»: {err}"),
    }
}

pub(crate) fn classify_process_exit_code(code: Option<i32>) -> Option<ProcessOutcome> {
    match code {
        Some(0) => Some(ProcessOutcome::Success),
        Some(3010 | 1641) => Some(ProcessOutcome::RebootRequired),
        Some(1223 | 1602) => Some(ProcessOutcome::CancelledByUser),
        _ => None,
    }
}

fn spawn_pipe_reader<R>(reader: Option<R>) -> Option<CapturedPipe>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut reader = reader?;
    let buffer = Arc::new(StdMutex::new(Vec::new()));
    let buffer_clone = Arc::clone(&buffer);

    let handle = tokio::spawn(async move {
        let mut chunk = [0u8; 1024];
        while let Ok(read_len) = reader.read(&mut chunk).await {
            if read_len == 0 {
                break;
            }
            let mut guard = buffer_clone.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() < MAX_CAPTURE_BYTES {
                let remaining = MAX_CAPTURE_BYTES - guard.len();
                let to_copy = remaining.min(read_len);
                guard.extend_from_slice(&chunk[..to_copy]);
            }
        }
    });

    Some(CapturedPipe { handle, buffer })
}

fn abort_reader(pipe: Option<CapturedPipe>) {
    if let Some(p) = pipe {
        p.handle.abort();
    }
}

async fn collect_stream_output(pipe: Option<CapturedPipe>) -> String {
    let Some(mut pipe) = pipe else {
        return String::new();
    };

    if tokio::time::timeout(OUTPUT_DRAIN_TIMEOUT, &mut pipe.handle)
        .await
        .is_err()
    {
        pipe.handle.abort();
    }

    let bytes = pipe
        .buffer
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    decode_process_output(&bytes)
}

fn decode_process_output(bytes: &[u8]) -> String {
    decode_process_output_with_oem(bytes, get_system_oem_cp())
}

fn decode_process_output_with_oem(bytes: &[u8], oem_cp: u32) -> String {
    if bytes.is_empty() {
        return String::new();
    }

    if let Some(after_bom) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16le(after_bom);
    }

    if looks_like_utf16le(bytes) {
        return decode_utf16le(bytes);
    }

    match std::str::from_utf8(bytes) {
        Ok(valid) => return valid.to_string(),
        Err(err) => {
            // Если поток обрезан на границе MAX_CAPTURE_BYTES посреди многобайтного UTF-8 символа,
            // возвращаем корректный префикс без подмены последнего символа.
            if err.error_len().is_none() && err.valid_up_to() > 0 {
                if let Ok(prefix) = std::str::from_utf8(&bytes[..err.valid_up_to()]) {
                    return prefix.to_string();
                }
            }
        }
    }

    let codepage = detect_legacy_windows_codepage(bytes, oem_cp);
    decode_with_codepage(bytes, codepage)
}

fn looks_like_utf16le(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    let pairs = bytes.len() / 2;
    let mut odd_zeros = 0usize;
    let mut even_zeros = 0usize;
    let mut cyrillic_hi = 0usize;

    for chunk in bytes.chunks_exact(2) {
        let lo = chunk[0];
        let hi = chunk[1];
        if lo == 0 {
            even_zeros += 1;
        }
        if hi == 0 && lo != 0 {
            odd_zeros += 1;
        } else if hi == 0x04 {
            cyrillic_hi += 1;
        }
    }

    even_zeros == 0
        && (odd_zeros * 2 >= pairs || (odd_zeros >= 1 && (odd_zeros + cyrillic_hi) * 4 >= pairs * 3))
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn detect_legacy_windows_codepage(bytes: &[u8], oem_cp: u32) -> u32 {
    let mut cp866_score = 0usize;
    let mut cp1251_score = 0usize;

    for &b in bytes {
        if b < 0x80 {
            continue;
        }
        match b {
            0x80..=0xAF => cp866_score += 2,
            0xC0..=0xDF => cp1251_score += 2,
            0xF0..=0xFF => cp1251_score += 2,
            0xE0..=0xEF => {
                // В обоих наборах здесь лежат строчные русские буквы.
                cp866_score += 1;
                cp1251_score += 1;
            }
            _ => {}
        }
    }

    if cp866_score > cp1251_score {
        866
    } else if cp1251_score > cp866_score {
        1251
    } else if oem_cp != 0 {
        oem_cp
    } else {
        1251
    }
}

#[cfg(windows)]
fn get_system_oem_cp() -> u32 {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetOEMCP() -> u32;
    }
    // SAFETY: функция без аргументов из kernel32.dll.
    unsafe { GetOEMCP() }
}

#[cfg(not(windows))]
fn get_system_oem_cp() -> u32 {
    866
}

#[cfg(windows)]
fn decode_with_codepage(bytes: &[u8], codepage: u32) -> String {
    #[link(name = "kernel32")]
    extern "system" {
        fn MultiByteToWideChar(
            codepage: u32,
            dwflags: u32,
            lpmultibytestr: *const u8,
            cbmultibyte: i32,
            lpwidecharstr: *mut u16,
            cchwidechar: i32,
        ) -> i32;
    }

    let Ok(in_len) = i32::try_from(bytes.len()) else {
        return String::from_utf8_lossy(bytes).into_owned();
    };
    if in_len == 0 {
        return String::new();
    }

    // SAFETY: при `lpwidecharstr = null` и `cchwidechar = 0` возвращается размер в UTF-16 единицах.
    let needed = unsafe {
        MultiByteToWideChar(codepage, 0, bytes.as_ptr(), in_len, std::ptr::null_mut(), 0)
    };
    if needed <= 0 {
        return String::from_utf8_lossy(bytes).into_owned();
    }

    let mut wide = vec![0u16; needed as usize];
    // SAFETY: `wide` вмещает ровно `needed` UTF-16 единиц.
    let written = unsafe {
        MultiByteToWideChar(codepage, 0, bytes.as_ptr(), in_len, wide.as_mut_ptr(), needed)
    };
    if written <= 0 {
        return String::from_utf8_lossy(bytes).into_owned();
    }

    String::from_utf16_lossy(&wide[..written as usize])
}

#[cfg(not(windows))]
fn decode_with_codepage(bytes: &[u8], codepage: u32) -> String {
    match codepage {
        866 => bytes.iter().map(|&b| decode_cp866_byte(b)).collect(),
        1251 => bytes.iter().map(|&b| decode_cp1251_byte(b)).collect(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

#[cfg(not(windows))]
fn decode_cp866_byte(b: u8) -> char {
    match b {
        0x00..=0x7F => b as char,
        0x80..=0xAF => char::from_u32(0x0410 + (b - 0x80) as u32).unwrap_or('\u{FFFD}'),
        0xE0..=0xEF => char::from_u32(0x0440 + (b - 0xE0) as u32).unwrap_or('\u{FFFD}'),
        0xF0 => 'Ё',
        0xF1 => 'ё',
        _ => '\u{FFFD}',
    }
}

#[cfg(not(windows))]
fn decode_cp1251_byte(b: u8) -> char {
    match b {
        0x00..=0x7F => b as char,
        0xA8 => 'Ё',
        0xB8 => 'ё',
        0xC0..=0xFF => char::from_u32(0x0410 + (b - 0xC0) as u32).unwrap_or('\u{FFFD}'),
        _ => '\u{FFFD}',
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
    fn classifies_installer_exit_codes_0_1602_1641_3010_and_1223() {
        assert_eq!(classify_process_exit_code(Some(0)), Some(ProcessOutcome::Success));
        assert_eq!(
            classify_process_exit_code(Some(3010)),
            Some(ProcessOutcome::RebootRequired)
        );
        assert_eq!(
            classify_process_exit_code(Some(1641)),
            Some(ProcessOutcome::RebootRequired)
        );
        assert_eq!(
            classify_process_exit_code(Some(1223)),
            Some(ProcessOutcome::CancelledByUser)
        );
        assert_eq!(
            classify_process_exit_code(Some(1602)),
            Some(ProcessOutcome::CancelledByUser)
        );
        assert_eq!(classify_process_exit_code(Some(1603)), None);
        assert_eq!(classify_process_exit_code(None), None);
    }

    #[test]
    fn decodes_utf16le_cp866_and_cp1251_outputs() {
        let utf16_source = "Ошибка 1603";
        let mut with_bom = vec![0xFF, 0xFE];
        let mut raw_utf16 = Vec::new();
        for u in utf16_source.encode_utf16() {
            let le = u.to_le_bytes();
            with_bom.extend_from_slice(&le);
            raw_utf16.extend_from_slice(&le);
        }
        assert_eq!(decode_process_output_with_oem(&with_bom, 866), utf16_source);
        assert_eq!(decode_process_output_with_oem(&raw_utf16, 866), utf16_source);

        // "Ошибка" в CP866: 0x8E 0xE8 0xA8 0xA1 0xAA 0xA0
        let cp866_bytes = [0x8E, 0xE8, 0xA8, 0xA1, 0xAA, 0xA0];
        assert_eq!(decode_process_output_with_oem(&cp866_bytes, 866), "Ошибка");

        // "Ошибка" в CP1251: 0xCE 0xF8 0xE8 0xE1 0xEA 0xE0
        let cp1251_bytes = [0xCE, 0xF8, 0xE8, 0xE1, 0xEA, 0xE0];
        assert_eq!(decode_process_output_with_oem(&cp1251_bytes, 1251), "Ошибка");

        // Обрезанный UTF-8 символ в конце не превращается в мусор.
        let mut truncated_utf8 = "Ошибка".as_bytes().to_vec();
        truncated_utf8.pop();
        assert_eq!(decode_process_output_with_oem(&truncated_utf8, 866), "Ошибк");
    }

    #[test]
    fn builds_msiexec_args_for_interactive_and_silent_modes() {
        assert_eq!(
            build_msi_install_args(r"C:\Temp\app.msi", true, None),
            vec![r"/i", r"C:\Temp\app.msi"]
        );
        let log = Path::new(r"C:\Temp\obnovshik-msi-1.log");
        assert_eq!(
            build_msi_install_args(r"C:\Temp\app.msi", false, Some(log)),
            vec![
                r"/i",
                r"C:\Temp\app.msi",
                "/qn",
                "/norestart",
                "/l*v",
                r"C:\Temp\obnovshik-msi-1.log"
            ]
        );
    }

    #[test]
    fn distinguishes_spawn_os_errors_5_and_740() {
        let err_740 = std::io::Error::from_raw_os_error(740);
        let msg_740 = format_spawn_error(&err_740, "MyApp", "Установщик");
        assert!(msg_740.contains("740"));
        assert!(msg_740.contains("администратора"));

        let err_5 = std::io::Error::from_raw_os_error(5);
        let msg_5 = format_spawn_error(&err_5, "MyApp", "Установщик");
        assert!(msg_5.contains("ошибка 5"));
        assert!(msg_5.contains("антивирус"));
    }
}
