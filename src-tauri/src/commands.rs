use crate::config::{find_app_config, load_apps_config, AppConfig, InstallMode, SourceConfig};
use crate::downloads_state::{
    open_app_download_in_folder, remove_downloaded_app, scan_downloaded_apps, DownloadedAppRecord,
};
use crate::github::{
    emit_progress, resolve_github_fallback_release, DownloadCancelRegistry, FallbackDecision,
    InstallProgressEvent, InstallStage, SELF_UPDATE_CANCEL_KEY,
};
use crate::installer::{download_and_install_sequential, InstallLock, InstallPipelineError};
use crate::logger::{self, ExportedLogFile};
use crate::process::{find_running_processes, terminate_processes};
use crate::registry::{scan_installed_apps_cancellable, InstalledAppInfo};
use crate::self_update::{
    check_self_update_status, download_and_launch_self_update, SelfUpdateCache, SelfUpdateCheckDto,
    SelfUpdateLock,
};
use crate::settings::{AppSettings, SettingsState};
use crate::sources::{check_latest_version, fetch_release_notes, ReleaseNotesResult};
use crate::translate::{translate_release_notes_cached, TranslationCache};
use crate::tray::{update_tray_activity_tooltip, ActiveOpGuard, TrayRuntimeState};
use crate::uninstaller::run_registry_uninstall;
use crate::version::normalize_version;
use reqwest::Client;
use serde::Serialize;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tokio::task::JoinSet;
use url::Url;

const REGISTRY_SCAN_TIMEOUT: Duration = Duration::from_secs(10);
const UNINSTALL_VERIFY_ATTEMPTS: usize = 60;
const UNINSTALL_VERIFY_INTERVAL: Duration = Duration::from_millis(250);

/// Клиенты HTTP для HEAD-запросов без редиректов, управляемого скачивания/чтения фидов и перевода.
pub struct HttpClients {
    pub head: Client,
    pub download: Client,
    pub translate: Client,
}

/// Кэш описаний релизов (Release Notes) в памяти на время текущей сессии приложения.
#[derive(Default)]
pub struct ReleaseNotesCache {
    entries: RwLock<HashMap<String, ReleaseNotesResult>>,
}

impl ReleaseNotesCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn get(&self, key: &str) -> Option<ReleaseNotesResult> {
        let guard = self.entries.read().await;
        guard.get(key).cloned()
    }

    pub async fn insert(&self, key: String, notes: ReleaseNotesResult) {
        let mut guard = self.entries.write().await;
        guard.insert(key, notes);
    }
}

pub fn build_release_notes_cache_key(
    app_id: &str,
    known_tag: Option<&str>,
    known_version: Option<&str>,
) -> String {
    let ver_key = known_tag
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| known_version.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("latest");
    format!("{app_id}::{ver_key}")
}

/// Состояние проверки конкретной программы.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStatus {
    NotInstalled,
    Unchecked,
    UpToDate,
    UpdateAvailable,
    Error,
}

/// Локальное состояние программы (из реестра Windows либо из журнала скачиваний).
enum LocalAppPresence {
    Missing,
    InstalledRegistry {
        version: String,
        hive: &'static str,
        can_uninstall: bool,
    },
    DownloadedFile {
        version: String,
        file_path: String,
    },
}

struct LocalScanSnapshot {
    registry_map: HashMap<String, InstalledAppInfo>,
    downloads_map: HashMap<String, DownloadedAppRecord>,
}

/// Информация о программе для отображения в UI.
#[derive(Debug, Clone, Serialize)]
pub struct AppStatusDto {
    pub id: String,
    pub name: String,
    pub category: String,
    pub description: String,
    pub source_label: String,
    pub homepage_url: String,
    pub repo: String,
    pub process_name: String,
    pub install_mode: InstallMode,
    pub is_interactive_installer: bool,
    pub can_uninstall: bool,
    pub installed_version: Option<String>,
    pub latest_version: Option<String>,
    pub latest_tag: Option<String>,
    pub registry_source: Option<String>,
    pub download_file_path: Option<String>,
    pub status: UpdateStatus,
    pub error_message: Option<String>,
    pub reboot_required: bool,
}

/// Быстрое чтение конфигурации, локального реестра и `downloads_state.json` без сетевых запросов.
#[tauri::command]
pub async fn get_apps_status() -> Result<Vec<AppStatusDto>, String> {
    let handle = tokio::spawn(async move {
        let started = Instant::now();
        logger::log_line("Команда get_apps_status: старт");

        let apps = load_apps_config()?;
        let snapshot = collect_local_snapshot(&apps).await?;

        let result: Vec<AppStatusDto> = apps
            .iter()
            .map(|app| build_local_dto(app, resolve_presence(app, &snapshot)))
            .collect();

        logger::log_line(&format!(
            "Команда get_apps_status: успешно завершена за {} мс (реестр: {}, скачано: {})",
            started.elapsed().as_millis(),
            snapshot.registry_map.len(),
            snapshot.downloads_map.len()
        ));

        Ok(result)
    });

    handle.await.map_err(|err| {
        let msg = if err.is_panic() {
            format!(
                "Внутренний сбой при чтении реестра и списка программ. Подробности в логе: {}",
                logger::log_path_display()
            )
        } else {
            format!("Задача чтения локального статуса была прервана: {err}")
        };
        logger::log_line(&msg);
        msg
    })?
}

/// Сканирует локальное состояние и параллельно проверяет последние версии на GitHub и сайтах.
#[tauri::command]
pub async fn check_updates(
    clients: tauri::State<'_, HttpClients>,
) -> Result<Vec<AppStatusDto>, String> {
    let head_client = clients.head.clone();
    let download_client = clients.download.clone();

    let handle = tokio::spawn(async move {
        let apps = load_apps_config()?;
        let snapshot = collect_local_snapshot(&apps).await?;

        let mut join_set = JoinSet::new();
        for (idx, app) in apps.iter().cloned().enumerate() {
            let head = head_client.clone();
            let download = download_client.clone();
            join_set.spawn(async move {
                let version_result = check_latest_version(&head, &download, &app)
                    .await
                    .map(|res| (res.raw_tag, res.clean_version));
                (idx, version_result)
            });
        }

        let mut version_results: Vec<Option<Result<(String, String), String>>> =
            vec![None; apps.len()];
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok((idx, res)) => {
                    if let Some(slot) = version_results.get_mut(idx) {
                        *slot = Some(res);
                    }
                }
                Err(err) => {
                    return Err(format!("Сбой фоновой задачи проверки обновлений: {err}"));
                }
            }
        }

        let mut dtos = Vec::with_capacity(apps.len());
        for (idx, app) in apps.iter().enumerate() {
            let presence = resolve_presence(app, &snapshot);
            let version_result = version_results
                .get_mut(idx)
                .and_then(Option::take)
                .unwrap_or_else(|| Err("Результат проверки не получен".to_string()));

            dtos.push(build_checked_dto(app, presence, version_result));
        }

        Ok(dtos)
    });

    handle.await.map_err(|err| {
        let msg = if err.is_panic() {
            format!(
                "Внутренний сбой при проверке обновлений. Подробности в логе: {}",
                logger::log_path_display()
            )
        } else {
            format!("Задача проверки обновлений была прервана: {err}")
        };
        logger::log_line(&msg);
        msg
    })?
}

/// Возвращает список запущенных процессов указанной программы (пустой, если ничего не запущено).
#[tauri::command]
pub async fn check_process_running(app_id: String) -> Result<Vec<String>, String> {
    let app = find_app_config(&app_id)?;
    let process_names = app.all_process_names();
    if process_names.is_empty() {
        return Ok(Vec::new());
    }

    tokio::task::spawn_blocking(move || find_running_processes(&process_names))
        .await
        .map_err(|err| format!("Сбой проверки запущенных процессов: {err}"))?
}

/// Принудительно завершает все отслеживаемые процессы указанной программы перед установкой или удалением.
#[tauri::command]
pub async fn close_process(app_id: String) -> Result<(), String> {
    let app = find_app_config(&app_id)?;
    terminate_processes(&app.all_process_names()).await
}

/// Структурированная ошибка установки/обновления с необязательным fallback на предыдущий стабильный релиз.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct InstallFailureDto {
    pub message: String,
    pub fallback_tag: Option<String>,
    pub fallback_version: Option<String>,
    pub cancelled: bool,
}

/// Последовательно скачивает, устанавливает/сохраняет программу и пересканирует её локальный статус.
/// При отсутствии файла установщика в `latest` GitHub-релизе (если не задан явный `target_tag`)
/// проверяет предыдущий стабильный релиз и при `fallback > installed` предлагает его в `Err`.
#[tauri::command]
pub async fn install_or_update_app(
    app_id: String,
    known_tag: Option<String>,
    target_tag: Option<String>,
    clients: tauri::State<'_, HttpClients>,
    install_lock: tauri::State<'_, InstallLock>,
    cancel_registry: tauri::State<'_, DownloadCancelRegistry>,
    tray_state: tauri::State<'_, TrayRuntimeState>,
    app_handle: tauri::AppHandle,
) -> Result<AppStatusDto, InstallFailureDto> {
    let app = find_app_config(&app_id).map_err(|msg| InstallFailureDto {
        message: msg,
        fallback_tag: None,
        fallback_version: None,
        cancelled: false,
    })?;

    let _op_guard = ActiveOpGuard::start(&app_handle, tray_state.inner());

    let clean_target_tag = target_tag
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());

    let install_ok = match download_and_install_sequential(
        &app,
        known_tag,
        clean_target_tag.clone(),
        &clients.head,
        &clients.download,
        install_lock.inner(),
        cancel_registry.inner(),
        &app_handle,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(InstallPipelineError::Cancelled) => {
            logger::log_line(&format!("Скачивание «{}» отменено пользователем", app.name));
            tray_state.record_task_outcome(&app.name, false, true, None);
            emit_cancelled_install(&app_handle, &app.id, "Скачивание отменено");
            return Err(InstallFailureDto {
                message: "Скачивание отменено".to_string(),
                fallback_tag: None,
                fallback_version: None,
                cancelled: true,
            });
        }
        Err(InstallPipelineError::CancelledByUser) => {
            logger::log_line(&format!("Установка «{}» отменена пользователем (код 1223)", app.name));
            tray_state.record_task_outcome(&app.name, false, true, None);
            emit_cancelled_install(&app_handle, &app.id, "Установка отменена");
            return Err(InstallFailureDto {
                message: "Установка отменена".to_string(),
                fallback_tag: None,
                fallback_version: None,
                cancelled: true,
            });
        }
        Err(InstallPipelineError::Final(msg)) => {
            tray_state.record_task_outcome(&app.name, false, false, None);
            emit_failed_install(&app_handle, &app.id, msg.clone(), None, None);
            return Err(InstallFailureDto {
                message: msg,
                fallback_tag: None,
                fallback_version: None,
                cancelled: false,
            });
        }
        Err(InstallPipelineError::GithubAssetMissing {
            failed_tag,
            message,
        }) => {
            let failure = if clean_target_tag.is_some() {
                InstallFailureDto {
                    message,
                    fallback_tag: None,
                    fallback_version: None,
                    cancelled: false,
                }
            } else {
                build_github_fallback_failure(
                    &app,
                    &clients.download,
                    &failed_tag,
                    &message,
                )
                .await
            };
            tray_state.record_task_outcome(&app.name, false, false, None);
            emit_failed_install(
                &app_handle,
                &app.id,
                failure.message.clone(),
                failure.fallback_tag.clone(),
                failure.fallback_version.clone(),
            );
            return Err(failure);
        }
    };

    let snapshot = collect_local_snapshot(std::slice::from_ref(&app))
        .await
        .map_err(|msg| InstallFailureDto {
            message: msg,
            fallback_tag: None,
            fallback_version: None,
            cancelled: false,
        })?;
    let presence = resolve_presence(&app, &snapshot);
    let mut dto = build_checked_dto(
        &app,
        presence,
        Ok((install_ok.tag.clone(), install_ok.tag)),
    );
    dto.reboot_required = install_ok.reboot_required;
    let version_suffix = dto
        .installed_version
        .as_deref()
        .or(dto.latest_version.as_deref())
        .map(|v| format!(" {v}"))
        .unwrap_or_default();
    let reboot_suffix = if dto.reboot_required {
        " (требуется перезагрузка)"
    } else {
        ""
    };
    tray_state.record_task_outcome(
        &app.name,
        true,
        false,
        Some(format!("{}{version_suffix}{reboot_suffix}", app.name)),
    );
    Ok(dto)
}

fn emit_cancelled_install(app_handle: &tauri::AppHandle, app_id: &str, message: &str) {
    emit_progress(
        app_handle,
        InstallProgressEvent {
            app_id: app_id.to_string(),
            stage: InstallStage::Cancelled,
            downloaded_bytes: 0,
            total_bytes: None,
            percent: None,
            message: Some(message.to_string()),
            fallback_tag: None,
            fallback_version: None,
        },
    );
}

fn emit_failed_install(
    app_handle: &tauri::AppHandle,
    app_id: &str,
    message: String,
    fallback_tag: Option<String>,
    fallback_version: Option<String>,
) {
    emit_progress(
        app_handle,
        InstallProgressEvent {
            app_id: app_id.to_string(),
            stage: InstallStage::Failed,
            downloaded_bytes: 0,
            total_bytes: None,
            percent: None,
            message: Some(message),
            fallback_tag,
            fallback_version,
        },
    );
}

async fn build_github_fallback_failure(
    app: &AppConfig,
    download_client: &Client,
    failed_tag: &str,
    original_message: &str,
) -> InstallFailureDto {
    let Ok(SourceConfig::Github {
        repo,
        installer_mask,
        installer_exclude,
    }) = app.resolved_source()
    else {
        return InstallFailureDto {
            message: original_message.to_string(),
            fallback_tag: None,
            fallback_version: None,
            cancelled: false,
        };
    };

    let installed_version = lookup_installed_version_for_app(app).await;

    match resolve_github_fallback_release(
        download_client,
        &repo,
        &installer_mask,
        &installer_exclude,
        failed_tag,
        &app.name,
        installed_version.as_deref(),
    )
    .await
    {
        Ok(FallbackDecision::Offer {
            tag,
            version,
            message,
        }) => {
            logger::log_line(&format!(
                "Найден fallback-релиз для «{}»: {tag} ({version}) вместо {failed_tag}",
                app.name
            ));
            InstallFailureDto {
                message,
                fallback_tag: Some(tag),
                fallback_version: Some(version),
                cancelled: false,
            }
        }
        Ok(FallbackDecision::NotNewer(reason)) => {
            logger::log_line(&format!(
                "Fallback отклонён для «{}»: {reason}",
                app.name
            ));
            InstallFailureDto {
                message: reason,
                fallback_tag: None,
                fallback_version: None,
                cancelled: false,
            }
        }
        Ok(FallbackDecision::NoneFound) => InstallFailureDto {
            message: original_message.to_string(),
            fallback_tag: None,
            fallback_version: None,
            cancelled: false,
        },
        Err(api_err) => {
            logger::log_line(&format!(
                "Не удалось получить список fallback-релизов для «{}»: {api_err}",
                app.name
            ));
            InstallFailureDto {
                message: original_message.to_string(),
                fallback_tag: None,
                fallback_version: None,
                cancelled: false,
            }
        }
    }
}

async fn lookup_installed_version_for_app(app: &AppConfig) -> Option<String> {
    let snapshot = collect_local_snapshot(std::slice::from_ref(app)).await.ok()?;
    match resolve_presence(app, &snapshot) {
        LocalAppPresence::Missing => None,
        LocalAppPresence::InstalledRegistry { version, .. }
        | LocalAppPresence::DownloadedFile { version, .. } => Some(version),
    }
}

/// Удаляет установленную программу через реестр Windows (тихо или интерактивно)
/// либо скачанный файл в режиме `download` и возвращает обновлённый `AppStatusDto`.
#[tauri::command]
pub async fn uninstall_app(
    app_id: String,
    known_tag: Option<String>,
    install_lock: tauri::State<'_, InstallLock>,
    tray_state: tauri::State<'_, TrayRuntimeState>,
    app_handle: tauri::AppHandle,
) -> Result<AppStatusDto, String> {
    let app = find_app_config(&app_id)?;
    let _op_guard = ActiveOpGuard::start(&app_handle, tray_state.inner());
    let _queue_guard = install_lock.0.lock().await;

    update_tray_activity_tooltip(
        &app_handle,
        Some(format!("удаление {}…", app.name)),
    );

    let result = execute_uninstall(&app, &app_handle).await;
    match &result {
        Ok(()) => {
            tray_state.record_task_outcome(
                &app.name,
                true,
                false,
                Some(format!("удаление {}", app.name)),
            );
            emit_progress(
                &app_handle,
                InstallProgressEvent {
                    app_id: app.id.clone(),
                    stage: InstallStage::Completed,
                    downloaded_bytes: 0,
                    total_bytes: None,
                    percent: Some(100.0),
                    message: None,
                    fallback_tag: None,
                    fallback_version: None,
                },
            );
            let snapshot = collect_local_snapshot(std::slice::from_ref(&app)).await?;
            let presence = resolve_presence(&app, &snapshot);
            if let Some(tag) = known_tag.filter(|t| !t.trim().is_empty()) {
                Ok(build_checked_dto(&app, presence, Ok((tag.clone(), tag))))
            } else {
                Ok(build_local_dto(&app, presence))
            }
        }
        Err(err) => {
            tray_state.record_task_outcome(&app.name, false, false, None);
            emit_progress(
                &app_handle,
                InstallProgressEvent {
                    app_id: app.id.clone(),
                    stage: InstallStage::Failed,
                    downloaded_bytes: 0,
                    total_bytes: None,
                    percent: None,
                    message: Some(err.clone()),
                    fallback_tag: None,
                    fallback_version: None,
                },
            );
            Err(err.clone())
        }
    }
}

async fn execute_uninstall(app: &AppConfig, app_handle: &tauri::AppHandle) -> Result<(), String> {
    if app.effective_install_mode() == InstallMode::Download {
        emit_progress(
            app_handle,
            InstallProgressEvent {
                app_id: app.id.clone(),
                stage: InstallStage::Uninstalling,
                downloaded_bytes: 0,
                total_bytes: None,
                percent: None,
                message: Some("Удаление…".to_string()),
                fallback_tag: None,
                fallback_version: None,
            },
        );
        let id = app.id.clone();
        return tokio::task::spawn_blocking(move || remove_downloaded_app(&id))
            .await
            .map_err(|err| format!("Сбой задачи удаления файла: {err}"))?;
    }

    let initial_map = scan_registry_async(vec![app.clone()]).await?;
    let Some(info) = initial_map.get(&app.id) else {
        return Err(format!(
            "Запись программы «{}» не найдена в реестре Windows",
            app.name
        ));
    };

    let was_interactive = run_registry_uninstall(app, info, app_handle).await?;

    if !was_interactive {
        for _ in 0..UNINSTALL_VERIFY_ATTEMPTS {
            let post_map = scan_registry_async(vec![app.clone()]).await?;
            if !post_map.contains_key(&app.id) {
                return Ok(());
            }
            tokio::time::sleep(UNINSTALL_VERIFY_INTERVAL).await;
        }
        return Err(format!(
            "Удаление «{}» не завершилось за отведённое время: запись всё ещё присутствует в реестре",
            app.name
        ));
    }

    let post_map = scan_registry_async(vec![app.clone()]).await?;
    if post_map.contains_key(&app.id) {
        return Err(format!(
            "Удаление «{}» было отменено или не завершилось",
            app.name
        ));
    }

    Ok(())
}

/// Открывает папку «Загрузки» в Проводнике Windows с выделенным файлом для программы режима `download`.
#[tauri::command]
pub async fn open_in_folder(app_id: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || open_app_download_in_folder(&app_id))
        .await
        .map_err(|err| format!("Сбой открытия папки Проводника: {err}"))?
}

/// Читает содержимое диагностического лога (последние ~200 КБ) для просмотра в окне приложения.
#[tauri::command]
pub async fn read_app_log() -> Result<String, String> {
    tokio::task::spawn_blocking(logger::read_app_log)
        .await
        .map_err(|err| format!("Сбой чтения диагностического лога: {err}"))?
}

/// Сохраняет текущий диагностический лог в папку «Загрузки» с опциональной ошибкой фронтенда.
#[tauri::command]
pub async fn export_log_to_downloads(
    frontend_error: Option<String>,
) -> Result<ExportedLogFile, String> {
    tokio::task::spawn_blocking(move || logger::export_log_to_downloads(frontend_error))
        .await
        .map_err(|err| format!("Сбой экспорта диагностического лога: {err}"))?
}

/// Лениво загружает описание изменений (Release Notes) для новой версии программы с кэшированием на сессию.
#[tauri::command]
pub async fn get_release_notes(
    app_id: String,
    known_tag: Option<String>,
    known_version: Option<String>,
    clients: tauri::State<'_, HttpClients>,
    cache: tauri::State<'_, ReleaseNotesCache>,
) -> Result<ReleaseNotesResult, String> {
    let primary_key =
        build_release_notes_cache_key(&app_id, known_tag.as_deref(), known_version.as_deref());
    if let Some(cached) = cache.get(&primary_key).await {
        return Ok(cached);
    }

    let app = find_app_config(&app_id)?;
    let (notes, matches_requested_tag) = fetch_release_notes(
        &clients.head,
        &clients.download,
        &app,
        known_tag,
        known_version,
    )
    .await?;

    logger::log_line(&format!(
        "Загружен список изменений для «{}» (версия: {}, пустой: {})",
        app.name, notes.version, notes.is_empty
    ));

    store_release_notes_in_cache(&cache, &app_id, primary_key, notes.clone(), matches_requested_tag)
        .await;

    Ok(notes)
}

async fn store_release_notes_in_cache(
    cache: &ReleaseNotesCache,
    app_id: &str,
    primary_key: String,
    notes: ReleaseNotesResult,
    matches_requested_tag: bool,
) {
    // Если запрошенный тег вернул 404 и подгрузился /releases/latest другой версии,
    // не записываем чужие release notes под ключом отсутствующего тега.
    if matches_requested_tag {
        cache.insert(primary_key, notes.clone()).await;
    }
    if !notes.version.trim().is_empty() {
        let resolved_key =
            build_release_notes_cache_key(app_id, None, Some(notes.version.as_str()));
        cache.insert(resolved_key, notes).await;
    }
}

/// Переводит список изменений (Release Notes) на русский язык через Google Translate с кэшированием на сессию.
#[tauri::command]
pub async fn translate_release_notes(
    app_id: String,
    version_key: String,
    text: String,
    clients: tauri::State<'_, HttpClients>,
    cache: tauri::State<'_, TranslationCache>,
) -> Result<String, String> {
    let translated =
        translate_release_notes_cached(&clients.translate, cache.inner(), &app_id, &version_key, &text)
            .await?;
    logger::log_line(&format!(
        "Переведён список изменений для \"{app_id}\" (ключ: {version_key})"
    ));
    Ok(translated)
}

/// Безопасно открывает внешнюю HTTPS-ссылку в системном браузере по умолчанию (без shell-инъекций).
#[tauri::command]
pub async fn open_external_url(url: String) -> Result<(), String> {
    let clean_url = validate_external_https_url(&url)?;
    tokio::task::spawn_blocking(move || launch_url_in_default_browser(&clean_url))
        .await
        .map_err(|err| format!("Сбой запуска браузера: {err}"))?
}

/// Отменяет активное скачивание программы (возвращает `false`, если загрузка уже перешла в установку или завершена).
#[tauri::command]
pub fn cancel_download(
    app_id: String,
    cancel_registry: tauri::State<'_, DownloadCancelRegistry>,
) -> bool {
    let cancelled = cancel_registry.cancel(&app_id);
    if cancelled {
        logger::log_line(&format!("Запрошена отмена скачивания для \"{app_id}\""));
    }
    cancelled
}

/// Отменяет все текущие активные загрузки (например, при остановке очереди «Обновить всё»).
#[tauri::command]
pub async fn cancel_all_downloads(
    cancel_registry: tauri::State<'_, DownloadCancelRegistry>,
) -> Result<(), String> {
    cancel_registry
        .cancel_all_and_wait(Duration::from_millis(800))
        .await;
    Ok(())
}

/// Отмечает начало пакетной очереди задач на фронтенде, чтобы фон в трее не считался завершённым между элементами очереди.
#[tauri::command]
pub fn begin_task_batch(tray_state: tauri::State<'_, TrayRuntimeState>) {
    tray_state.begin_task_batch();
}

/// Отмечает завершение пакетной очереди и при скрытом в трей окне отправляет итоговое уведомление (и выполняет автовыход при включённой опции).
#[tauri::command]
pub async fn finish_task_batch(
    app_handle: tauri::AppHandle,
    tray_state: tauri::State<'_, TrayRuntimeState>,
) -> Result<(), String> {
    tray_state.finish_task_batch();
    crate::tray::maybe_handle_tray_completion(&app_handle).await;
    Ok(())
}

/// Возвращает текущие пользовательские настройки из памяти/диска.
#[tauri::command]
pub fn get_app_settings(settings_state: tauri::State<'_, SettingsState>) -> AppSettings {
    settings_state.snapshot()
}

/// Сохраняет пользовательские настройки атомарно в `%LOCALAPPDATA%\Obnovshik\settings.json`.
#[tauri::command]
pub async fn save_app_settings(
    settings: AppSettings,
    settings_state: tauri::State<'_, SettingsState>,
) -> Result<AppSettings, String> {
    settings_state.save_and_update(settings)
}

/// Проверяет наличие новой версии самого «Обновщика» на GitHub Releases (`qpwqp069-sys/Obnovshik`).
#[tauri::command]
pub async fn check_self_update(
    clients: tauri::State<'_, HttpClients>,
    self_cache: tauri::State<'_, SelfUpdateCache>,
    app_handle: tauri::AppHandle,
) -> Result<SelfUpdateCheckDto, String> {
    check_self_update_status(&clients.download, self_cache.inner(), &app_handle).await
}

/// Скачивает `*Setup*.exe` новой версии в `%TEMP%`, запускает мастер обновления и закрывает текущий процесс.
#[tauri::command]
pub async fn start_self_update(
    clients: tauri::State<'_, HttpClients>,
    self_lock: tauri::State<'_, SelfUpdateLock>,
    self_cache: tauri::State<'_, SelfUpdateCache>,
    cancel_registry: tauri::State<'_, DownloadCancelRegistry>,
    app_handle: tauri::AppHandle,
) -> Result<bool, String> {
    download_and_launch_self_update(
        &clients.download,
        self_lock.inner(),
        self_cache.inner(),
        cancel_registry.inner(),
        &app_handle,
    )
    .await
}

/// Отменяет текущее скачивание самообновления.
#[tauri::command]
pub fn cancel_self_update(cancel_registry: tauri::State<'_, DownloadCancelRegistry>) -> bool {
    let cancelled = cancel_registry.cancel(SELF_UPDATE_CANCEL_KEY);
    if cancelled {
        logger::log_line("Запрошена отмена скачивания самообновления Обновщика");
    }
    cancelled
}

pub fn validate_external_https_url(raw_url: &str) -> Result<String, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains('\r')
        || trimmed.contains('\n')
        || trimmed.contains('"')
    {
        return Err("Некорректная или небезопасная внешняя ссылка".to_string());
    }

    let parsed = Url::parse(trimmed)
        .map_err(|err| format!("Не удалось разобрать ссылку \"{trimmed}\": {err}"))?;
    if parsed.scheme() != "https" {
        return Err("Разрешены только безопасные ссылки HTTPS".to_string());
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("В ссылке отсутствует имя хоста".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Запрещены ссылки с учётными данными".to_string());
    }

    Ok(parsed.to_string())
}

#[cfg(windows)]
fn launch_url_in_default_browser(clean_url: &str) -> Result<(), String> {
    use std::ptr;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = clean_url.encode_utf16().chain(std::iter::once(0)).collect();

    // SAFETY: `verb` и `target` валидные null-terminated UTF-16 строки; результат <= 32 проверяется как код ошибки ShellExecuteW.
    let res = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };

    if (res as isize) <= 32 {
        return Err(format!(
            "Не удалось открыть ссылку {clean_url} в системном браузере (код {})",
            res as isize
        ));
    }

    Ok(())
}

#[cfg(not(windows))]
fn launch_url_in_default_browser(_clean_url: &str) -> Result<(), String> {
    Err("Открытие ссылок через ShellExecuteW поддерживается только в Windows".to_string())
}

async fn collect_local_snapshot(apps: &[AppConfig]) -> Result<LocalScanSnapshot, String> {
    let registry_apps: Vec<AppConfig> = apps
        .iter()
        .filter(|app| app.effective_install_mode() != InstallMode::Download)
        .cloned()
        .collect();

    let registry_map = if registry_apps.is_empty() {
        HashMap::new()
    } else {
        scan_registry_async(registry_apps).await?
    };

    let download_apps: Vec<AppConfig> = apps
        .iter()
        .filter(|app| app.effective_install_mode() == InstallMode::Download)
        .cloned()
        .collect();

    let downloads_map = if download_apps.is_empty() {
        HashMap::new()
    } else {
        tokio::task::spawn_blocking(move || scan_downloaded_apps(&download_apps))
            .await
            .map_err(|err| format!("Сбой проверки скачанных файлов в Загрузках: {err}"))??
    };

    Ok(LocalScanSnapshot {
        registry_map,
        downloads_map,
    })
}

async fn scan_registry_async(
    apps: Vec<AppConfig>,
) -> Result<HashMap<String, InstalledAppInfo>, String> {
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel_flag);
    let started = Instant::now();

    let handle = tokio::task::spawn_blocking(move || {
        scan_installed_apps_cancellable(&apps, &worker_cancel)
    });

    match tokio::time::timeout(REGISTRY_SCAN_TIMEOUT, handle).await {
        Ok(joined) => {
            let result = joined.map_err(|err| {
                let msg = format!("Сбой задачи сканирования реестра Windows: {err}");
                logger::log_line(&msg);
                msg
            })?;
            logger::log_line(&format!(
                "Общее сканирование реестра завершено за {} мс",
                started.elapsed().as_millis()
            ));
            result
        }
        Err(_) => {
            cancel_flag.store(true, AtomicOrdering::Relaxed);
            let msg = format!(
                "Превышено время ожидания сканирования реестра Windows (10 сек). Подробности в логе: {}",
                logger::log_path_display()
            );
            logger::log_line(&msg);
            Err(msg)
        }
    }
}

fn resolve_presence(app: &AppConfig, snapshot: &LocalScanSnapshot) -> LocalAppPresence {
    if app.effective_install_mode() == InstallMode::Download {
        return match snapshot.downloads_map.get(&app.id) {
            Some(record) => LocalAppPresence::DownloadedFile {
                version: record.version.clone(),
                file_path: record.file_path.clone(),
            },
            None => LocalAppPresence::Missing,
        };
    }

    match snapshot.registry_map.get(&app.id) {
        Some(info) => LocalAppPresence::InstalledRegistry {
            version: info.display_version.clone(),
            hive: info.source_hive,
            can_uninstall: info.can_uninstall(),
        },
        None => LocalAppPresence::Missing,
    }
}

fn build_local_dto(app: &AppConfig, presence: LocalAppPresence) -> AppStatusDto {
    let install_mode = app.effective_install_mode();
    let source_label = app.source_label();
    let homepage_url = app.resolve_homepage_url();

    let (installed_version, registry_source, download_file_path, can_uninstall, status) =
        match presence {
            LocalAppPresence::Missing => (None, None, None, false, UpdateStatus::NotInstalled),
            LocalAppPresence::InstalledRegistry {
                version,
                hive,
                can_uninstall,
            } => {
                let version_label = if version == "неизвестно" {
                    version
                } else {
                    normalize_version(&version)
                        .map(|v| v.clean)
                        .unwrap_or(version)
                };
                (
                    Some(version_label),
                    Some(hive.to_string()),
                    None,
                    can_uninstall,
                    UpdateStatus::Unchecked,
                )
            }
            LocalAppPresence::DownloadedFile { version, file_path } => {
                let version_label = normalize_version(&version)
                    .map(|v| v.clean)
                    .unwrap_or(version);
                (
                    Some(version_label),
                    Some("Загрузки".to_string()),
                    Some(file_path),
                    true,
                    UpdateStatus::Unchecked,
                )
            }
        };

    AppStatusDto {
        id: app.id.clone(),
        name: app.name.clone(),
        category: app.category.clone(),
        description: app.description.clone(),
        source_label: source_label.clone(),
        homepage_url,
        repo: app.repo.clone().unwrap_or(source_label),
        process_name: app.process_name.clone(),
        install_mode,
        is_interactive_installer: install_mode == InstallMode::Interactive,
        can_uninstall,
        installed_version,
        latest_version: None,
        latest_tag: None,
        registry_source,
        download_file_path,
        status,
        error_message: None,
        reboot_required: false,
    }
}

fn build_checked_dto(
    app: &AppConfig,
    presence: LocalAppPresence,
    version_result: Result<(String, String), String>,
) -> AppStatusDto {
    let local_raw_version = match &presence {
        LocalAppPresence::Missing => None,
        LocalAppPresence::InstalledRegistry { version, .. }
        | LocalAppPresence::DownloadedFile { version, .. } => Some(version.clone()),
    };

    let mut dto = build_local_dto(app, presence);

    let (raw_tag, version_for_parse) = match version_result {
        Ok(pair) => pair,
        Err(err) => {
            dto.status = UpdateStatus::Error;
            dto.error_message = Some(err);
            return dto;
        }
    };

    dto.latest_tag = Some(raw_tag.clone());

    let latest_norm = match normalize_version(&version_for_parse) {
        Ok(ver) => ver,
        Err(err) => {
            dto.status = UpdateStatus::Error;
            dto.error_message = Some(format!(
                "Не удалось разобрать версию \"{version_for_parse}\": {err}"
            ));
            return dto;
        }
    };

    dto.latest_version = Some(latest_norm.clean.clone());

    let Some(local_raw) = local_raw_version else {
        dto.status = UpdateStatus::NotInstalled;
        return dto;
    };

    let installed_norm = match normalize_version(&local_raw) {
        Ok(ver) => ver,
        Err(err) => {
            if local_raw == "неизвестно" {
                // Оставляем возможность обновить программу поверх, даже если локальная версия не определилась.
                dto.installed_version = Some("неизвестно".to_string());
                dto.status = UpdateStatus::UpdateAvailable;
                dto.error_message = None;
                return dto;
            }
            dto.status = UpdateStatus::Error;
            dto.error_message = Some(format!(
                "Не удалось распознать локальную версию \"{local_raw}\": {err}"
            ));
            return dto;
        }
    };

    dto.installed_version = Some(installed_norm.clean.clone());
    dto.status = match installed_norm.cmp(&latest_norm) {
        Ordering::Less => UpdateStatus::UpdateAvailable,
        Ordering::Equal | Ordering::Greater => UpdateStatus::UpToDate,
    };

    dto
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_external_https_urls_strictly() {
        assert_eq!(
            validate_external_https_url("https://github.com/ip7z/7zip").ok(),
            Some("https://github.com/ip7z/7zip".to_string())
        );
        assert_eq!(
            validate_external_https_url("  https://www.videolan.org/vlc/ ").ok(),
            Some("https://www.videolan.org/vlc/".to_string())
        );

        assert!(validate_external_https_url("http://www.voidtools.com/").is_err());
        assert!(validate_external_https_url("file:///C:/Windows/win.ini").is_err());
        assert!(validate_external_https_url("javascript:alert(1)").is_err());
        assert!(validate_external_https_url("https://user:pass@github.com/a/b").is_err());
        assert!(validate_external_https_url("https://github.com/a\"b").is_err());
        assert!(validate_external_https_url("").is_err());
    }

    #[test]
    fn handles_unknown_registry_version_without_panicking_or_dropping_app() {
        let app = AppConfig {
            id: "obs-studio".to_string(),
            name: "OBS Studio".to_string(),
            category: "Медиа".to_string(),
            description: "Запись экрана".to_string(),
            registry_patterns: vec!["OBS Studio*".to_string()],
            registry_pattern: None,
            process_name: "obs64.exe".to_string(),
            extra_process_names: vec![],
            repo: Some("obsproject/obs-studio".to_string()),
            installer_mask: "OBS-Studio-*.exe".to_string(),
            installer_exclude: vec![],
            silent_args: vec!["/S".to_string()],
            install_mode: None,
            homepage_url: None,
            source: None,
        };

        let presence = LocalAppPresence::InstalledRegistry {
            version: "неизвестно".to_string(),
            hive: "HKLM (64-bit)",
            can_uninstall: true,
        };

        let local_dto = build_local_dto(&app, presence);
        assert_eq!(local_dto.installed_version.as_deref(), Some("неизвестно"));
        assert!(matches!(local_dto.status, UpdateStatus::Unchecked));

        let checked_presence = LocalAppPresence::InstalledRegistry {
            version: "неизвестно".to_string(),
            hive: "HKLM (64-bit)",
            can_uninstall: true,
        };
        let checked_dto =
            build_checked_dto(&app, checked_presence, Ok(("31.0.3".to_string(), "31.0.3".to_string())));
        assert!(matches!(checked_dto.status, UpdateStatus::UpdateAvailable));
        assert_eq!(checked_dto.installed_version.as_deref(), Some("неизвестно"));
        assert_eq!(checked_dto.latest_version.as_deref(), Some("31.0.3"));
        assert!(checked_dto.error_message.is_none());
    }

    #[tokio::test]
    async fn does_not_cache_latest_notes_under_missing_404_tag_key() {
        let cache = ReleaseNotesCache::new();
        let requested_key = build_release_notes_cache_key("app", Some("v1.0.0"), Some("1.0.0"));
        let notes = ReleaseNotesResult {
            app_id: "app".to_string(),
            version: "1.1.0".to_string(),
            body_markdown: "- Latest release notes".to_string(),
            release_url: "https://github.com/o/r/releases/tag/v1.1.0".to_string(),
            is_empty: false,
        };

        store_release_notes_in_cache(&cache, "app", requested_key.clone(), notes.clone(), false)
            .await;
        assert!(cache.get(&requested_key).await.is_none());
        let resolved_key = build_release_notes_cache_key("app", None, Some("1.1.0"));
        assert_eq!(cache.get(&resolved_key).await, Some(notes));
    }

    #[tokio::test]
    async fn caches_release_notes_per_app_and_version() {
        let cache = ReleaseNotesCache::new();
        let key_v1 = build_release_notes_cache_key("7zip", Some("26.06"), Some("26.06"));
        let key_v2 = build_release_notes_cache_key("7zip", Some("26.07"), Some("26.07"));
        assert_eq!(key_v1, "7zip::26.06");
        assert_ne!(key_v1, key_v2);

        let dto = ReleaseNotesResult {
            app_id: "7zip".to_string(),
            version: "26.06".to_string(),
            body_markdown: "- Improved split".to_string(),
            release_url: "https://github.com/ip7z/7zip/releases/tag/26.06".to_string(),
            is_empty: false,
        };

        assert!(cache.get(&key_v1).await.is_none());
        cache.insert(key_v1.clone(), dto.clone()).await;
        assert_eq!(cache.get(&key_v1).await, Some(dto));
        assert!(cache.get(&key_v2).await.is_none());
    }
}
