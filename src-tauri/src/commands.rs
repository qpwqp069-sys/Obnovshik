use crate::config::{find_app_config, load_apps_config, AppConfig, InstallMode, SourceConfig};
use crate::downloads_state::{
    open_app_download_in_folder, remove_downloaded_app, scan_downloaded_apps, DownloadedAppRecord,
    OpenFolderError,
};
use crate::github::{
    emit_progress, resolve_github_fallback_release, DownloadCancelRegistry, FallbackDecision,
    InstallProgressEvent, InstallStage, SELF_UPDATE_CANCEL_KEY,
};
use crate::installer::{download_and_install_sequential, InstallLock, InstallPipelineError};
use crate::logger::{self, ExportedLogFile};
use crate::process::{
    find_running_processes_scoped, terminate_processes_scoped, ProcessMatchScope,
};
use crate::registry::{scan_installed_apps_cancellable, InstalledAppInfo};
use crate::self_update::{
    check_self_update_status, download_and_launch_self_update, SelfUpdateCache, SelfUpdateCheckDto,
    SelfUpdateLock,
};
use crate::settings::{AppSettings, SettingsState};
use crate::sources::{check_latest_version, fetch_release_notes, ReleaseNotesResult};
use crate::translate::{translate_release_notes_cached, TranslationCache};
use crate::tray::{update_tray_activity_tooltip, ActiveOpGuard, TaskOutcomeKind, TrayRuntimeState};
use crate::uninstaller::{run_registry_uninstall, UninstallRunOutcome};
use crate::version::normalize_version;
use reqwest::Client;
use serde::Serialize;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, Semaphore};
use tokio::task::JoinSet;
use url::{Host, Url};

const REGISTRY_SCAN_TIMEOUT: Duration = Duration::from_secs(10);
const UNINSTALL_VERIFY_DEADLINE: Duration = Duration::from_secs(18);
const UNINSTALL_VERIFY_INTERVAL: Duration = Duration::from_millis(250);
const CHECK_UPDATES_CONCURRENCY: usize = 8;
const RELEASE_NOTES_CACHE_MAX_ENTRIES: usize = 64;
const RELEASE_NOTES_LATEST_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_VERSION_KEY_LEN: usize = 128;

/// Хранит `app_id` программ, для которых установка или удаление вернуло `reboot_required: true`,
/// чтобы `get_apps_status` и `check_updates` не сбрасывали этот флаг до перезапуска приложения.
#[derive(Default)]
pub struct PendingRebootApps {
    apps: StdMutex<HashSet<String>>,
}

impl PendingRebootApps {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark(&self, app_id: &str) {
        let mut guard = self.apps.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(app_id.to_string());
    }

    pub fn contains(&self, app_id: &str) -> bool {
        self.apps
            .lock()
            .map(|guard| guard.contains(app_id))
            .unwrap_or_else(|e| e.into_inner().contains(app_id))
    }

    pub fn snapshot(&self) -> HashSet<String> {
        self.apps
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }
}

/// Клиенты HTTP для HEAD-запросов без редиректов, управляемого скачивания/чтения фидов и перевода.
pub struct HttpClients {
    pub head: Client,
    pub download: Client,
    pub translate: Client,
}

#[derive(Clone)]
struct CachedReleaseNotes {
    notes: ReleaseNotesResult,
    inserted_at: Instant,
    is_latest: bool,
}

impl CachedReleaseNotes {
    fn is_expired(&self, now: Instant) -> bool {
        self.is_latest && now.saturating_duration_since(self.inserted_at) > RELEASE_NOTES_LATEST_TTL
    }
}

/// Ограниченный по размеру кэш описаний релизов (Release Notes) с коротким TTL для ключей `::latest`.
#[derive(Default)]
pub struct ReleaseNotesCache {
    entries: RwLock<HashMap<String, CachedReleaseNotes>>,
}

impl ReleaseNotesCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn get(&self, key: &str) -> Option<ReleaseNotesResult> {
        let now = Instant::now();
        let (value, expired) = {
            let guard = self.entries.read().await;
            match guard.get(key) {
                Some(entry) if !entry.is_expired(now) => (Some(entry.notes.clone()), false),
                Some(_) => (None, true),
                None => (None, false),
            }
        };

        if expired {
            let mut guard = self.entries.write().await;
            if guard.get(key).is_some_and(|entry| entry.is_expired(now)) {
                guard.remove(key);
            }
        }

        value
    }

    pub async fn insert(&self, key: String, notes: ReleaseNotesResult) {
        self.insert_at(key, notes, Instant::now()).await;
    }

    async fn insert_at(&self, key: String, notes: ReleaseNotesResult, inserted_at: Instant) {
        let now = Instant::now();
        let is_latest = key.ends_with("::latest");
        let mut guard = self.entries.write().await;
        guard.retain(|_, entry| !entry.is_expired(now));

        if !guard.contains_key(&key) && guard.len() >= RELEASE_NOTES_CACHE_MAX_ENTRIES {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.inserted_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }

        guard.insert(
            key,
            CachedReleaseNotes {
                notes,
                inserted_at,
                is_latest,
            },
        );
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
    pub is_installed: bool,
    pub installed_version: Option<String>,
    pub latest_version: Option<String>,
    pub latest_tag: Option<String>,
    pub download_file_path: Option<String>,
    pub status: UpdateStatus,
    pub error_message: Option<String>,
    pub reboot_required: bool,
}

async fn load_apps_config_async() -> Result<Vec<AppConfig>, String> {
    tokio::task::spawn_blocking(load_apps_config)
        .await
        .map_err(|err| format!("Сбой загрузки конфигурации программ: {err}"))?
}

async fn find_app_config_async(app_id: String) -> Result<AppConfig, String> {
    tokio::task::spawn_blocking(move || find_app_config(&app_id))
        .await
        .map_err(|err| format!("Сбой загрузки конфигурации программы: {err}"))?
}

/// Быстрое чтение конфигурации, локального реестра и `downloads_state.json` без сетевых запросов.
#[tauri::command]
pub async fn get_apps_status(
    pending_reboot: tauri::State<'_, PendingRebootApps>,
) -> Result<Vec<AppStatusDto>, String> {
    let pending_set = pending_reboot.snapshot();
    let handle = tokio::spawn(async move {
        let started = Instant::now();
        logger::log_line("Команда get_apps_status: старт");

        let apps = load_apps_config_async().await?;
        let snapshot = collect_local_snapshot(&apps).await?;

        let result: Vec<AppStatusDto> = apps
            .iter()
            .map(|app| {
                let mut dto = build_local_dto(app, resolve_presence(app, &snapshot));
                dto.reboot_required = pending_set.contains(&dto.id);
                dto
            })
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

/// Сканирует локальное состояние и параллельно (не более 8 запросов одновременно) проверяет
/// последние версии на GitHub и сайтах. Сбой отдельной задачи помечает только её карточку как `Error`.
#[tauri::command]
pub async fn check_updates(
    clients: tauri::State<'_, HttpClients>,
    pending_reboot: tauri::State<'_, PendingRebootApps>,
) -> Result<Vec<AppStatusDto>, String> {
    let head_client = clients.head.clone();
    let download_client = clients.download.clone();
    let pending_set = pending_reboot.snapshot();

    let handle = tokio::spawn(async move {
        let apps = load_apps_config_async().await?;
        let snapshot = collect_local_snapshot(&apps).await?;

        let semaphore = Arc::new(Semaphore::new(CHECK_UPDATES_CONCURRENCY));
        let mut join_set = JoinSet::new();
        let mut task_indices: HashMap<tokio::task::Id, usize> = HashMap::with_capacity(apps.len());

        for (idx, app) in apps.iter().cloned().enumerate() {
            let head = head_client.clone();
            let download = download_client.clone();
            let sem = Arc::clone(&semaphore);
            let abort_handle = join_set.spawn(async move {
                let _permit = match sem.acquire_owned().await {
                    Ok(permit) => permit,
                    Err(err) => {
                        return (
                            idx,
                            Err(format!("Очередь проверки обновлений закрыта: {err}")),
                        );
                    }
                };
                let version_result = check_latest_version(&head, &download, &app)
                    .await
                    .map(|res| (res.raw_tag, res.clean_version));
                (idx, version_result)
            });
            task_indices.insert(abort_handle.id(), idx);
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
                    let task_id = err.id();
                    if let Some(idx) = task_indices.remove(&task_id) {
                        let app_name = apps.get(idx).map(|a| a.name.as_str()).unwrap_or("<неизвестно>");
                        let msg = if err.is_panic() {
                            format!("Внутренний сбой проверки обновлений для «{app_name}»")
                        } else {
                            format!("Проверка обновлений для «{app_name}» была прервана")
                        };
                        logger::log_line(&format!("{msg}: {err}"));
                        if let Some(slot) = version_results.get_mut(idx) {
                            *slot = Some(Err(msg));
                        }
                    } else {
                        logger::log_line(&format!(
                            "Сбой фоновой задачи проверки обновлений (id={task_id}): {err}"
                        ));
                    }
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

            let mut dto = build_checked_dto(app, presence, version_result);
            dto.reboot_required = pending_set.contains(&dto.id);
            dtos.push(dto);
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

async fn build_process_match_scope(app: &AppConfig) -> ProcessMatchScope {
    let process_names = app.non_scoped_process_names();
    let scoped_process_names = app.scoped_process_names_clean();
    let install_dir = if !scoped_process_names.is_empty()
        && app.effective_install_mode() != InstallMode::Download
    {
        match scan_registry_async(vec![app.clone()]).await {
            Ok(map) => map.get(&app.id).and_then(|info| info.install_location.clone()),
            Err(err) => {
                logger::log_line(&format!(
                    "Не удалось определить каталог установки для проверки процессов «{}»: {err}",
                    app.name
                ));
                None
            }
        }
    } else {
        None
    };

    ProcessMatchScope {
        process_names,
        scoped_process_names,
        install_dir,
    }
}

/// Возвращает список запущенных процессов указанной программы (пустой, если ничего не запущено).
#[tauri::command]
pub async fn check_process_running(app_id: String) -> Result<Vec<String>, String> {
    let app = find_app_config_async(app_id).await?;
    let scope = build_process_match_scope(&app).await;
    if scope.process_names.is_empty() && scope.scoped_process_names.is_empty() {
        return Ok(Vec::new());
    }

    tokio::task::spawn_blocking(move || find_running_processes_scoped(&scope))
        .await
        .map_err(|err| format!("Сбой проверки запущенных процессов: {err}"))?
}

/// Принудительно завершает все отслеживаемые процессы указанной программы перед установкой или удалением.
#[tauri::command]
pub async fn close_process(app_id: String) -> Result<(), String> {
    let app = find_app_config_async(app_id).await?;
    let scope = build_process_match_scope(&app).await;
    terminate_processes_scoped(&scope).await
}

/// Причина отмены операции установки/обновления.
#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InstallCancelReason {
    DownloadCancelled,
    InstallCancelled,
}

/// Структурированная ошибка установки/обновления с необязательным fallback на предыдущий стабильный релиз.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct InstallFailureDto {
    pub message: String,
    pub fallback_tag: Option<String>,
    pub fallback_version: Option<String>,
    pub cancelled: bool,
    pub cancel_reason: Option<InstallCancelReason>,
}

/// Код ошибки открытия скачанного файла в Проводнике Windows.
#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OpenFolderErrorCode {
    FileMissing,
    InvalidPath,
    LaunchFailed,
}

/// Структурированная ошибка открытия папки Проводника.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct OpenFolderFailureDto {
    pub code: OpenFolderErrorCode,
    pub message: String,
}

/// Последовательно скачивает, устанавливает/сохраняет программу и пересканирует её локальный статус.
/// При отсутствии файла установщика в `latest` GitHub-релизе (если не задан явный `target_tag`)
/// проверяет предыдущий стабильный релиз и при `fallback > installed` предлагает его в `Err`.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn install_or_update_app(
    app_id: String,
    known_tag: Option<String>,
    target_tag: Option<String>,
    clients: tauri::State<'_, HttpClients>,
    install_lock: tauri::State<'_, InstallLock>,
    cancel_registry: tauri::State<'_, DownloadCancelRegistry>,
    pending_reboot: tauri::State<'_, PendingRebootApps>,
    tray_state: tauri::State<'_, TrayRuntimeState>,
    app_handle: tauri::AppHandle,
) -> Result<AppStatusDto, InstallFailureDto> {
    let app = find_app_config_async(app_id)
        .await
        .map_err(|msg| InstallFailureDto {
            message: msg,
            fallback_tag: None,
            fallback_version: None,
            cancelled: false,
            cancel_reason: None,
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
            tray_state.record_task_outcome(
                &app.name,
                TaskOutcomeKind::InstallOrUpdate,
                false,
                true,
                None,
            );
            emit_cancelled_install(&app_handle, &app.id, "Скачивание отменено");
            return Err(InstallFailureDto {
                message: "Скачивание отменено".to_string(),
                fallback_tag: None,
                fallback_version: None,
                cancelled: true,
                cancel_reason: Some(InstallCancelReason::DownloadCancelled),
            });
        }
        Err(InstallPipelineError::CancelledByUser) => {
            logger::log_line(&format!(
                "Установка «{}» отменена пользователем (код 1223)",
                app.name
            ));
            tray_state.record_task_outcome(
                &app.name,
                TaskOutcomeKind::InstallOrUpdate,
                false,
                true,
                None,
            );
            emit_cancelled_install(&app_handle, &app.id, "Установка отменена");
            return Err(InstallFailureDto {
                message: "Установка отменена".to_string(),
                fallback_tag: None,
                fallback_version: None,
                cancelled: true,
                cancel_reason: Some(InstallCancelReason::InstallCancelled),
            });
        }
        Err(InstallPipelineError::Final(msg)) => {
            tray_state.record_task_outcome(
                &app.name,
                TaskOutcomeKind::InstallOrUpdate,
                false,
                false,
                None,
            );
            emit_failed_install(&app_handle, &app.id, msg.clone(), None, None);
            return Err(InstallFailureDto {
                message: msg,
                fallback_tag: None,
                fallback_version: None,
                cancelled: false,
                cancel_reason: None,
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
                    cancel_reason: None,
                }
            } else {
                build_github_fallback_failure(
                    &app,
                    &clients.download,
                    &failed_tag,
                    &message,
                    None,
                )
                .await
            };
            tray_state.record_task_outcome(
                &app.name,
                TaskOutcomeKind::InstallOrUpdate,
                false,
                false,
                None,
            );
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

    if install_ok.reboot_required {
        pending_reboot.mark(&app.id);
    }

    // `download_and_install_sequential` уже отправил `InstallStage::Completed`, поэтому сбой
    // повторного сканирования реестра логируем и возвращаем аккуратный `Ok(dto)` без противоречивого `Err`.
    let mut dto = match collect_local_snapshot(std::slice::from_ref(&app)).await {
        Ok(snapshot) => {
            let presence = resolve_presence(&app, &snapshot);
            build_checked_dto(
                &app,
                presence,
                Ok((install_ok.tag.clone(), install_ok.tag.clone())),
            )
        }
        Err(scan_err) => {
            logger::log_line(&format!(
                "Предупреждение: установка «{}» завершилась, но пересканировать локальный статус не удалось: {scan_err}",
                app.name
            ));
            let mut fallback = build_local_dto(&app, LocalAppPresence::Missing);
            fallback.is_installed = true;
            fallback.status = UpdateStatus::Unchecked;
            fallback.latest_tag = Some(install_ok.tag.clone());
            fallback.latest_version = normalize_version(&install_ok.tag).ok().map(|v| v.clean);
            fallback.error_message = Some(format!(
                "Установка завершена, но не удалось обновить локальный статус: {scan_err}"
            ));
            fallback
        }
    };

    dto.reboot_required = pending_reboot.contains(&app.id);

    let label = format_install_success_label(
        &app.name,
        dto.installed_version.as_deref(),
        dto.latest_version.as_deref(),
        dto.reboot_required,
    );
    tray_state.record_task_outcome(
        &app.name,
        TaskOutcomeKind::InstallOrUpdate,
        true,
        false,
        Some(label),
    );
    Ok(dto)
}

fn format_install_success_label(
    app_name: &str,
    installed_version: Option<&str>,
    latest_version: Option<&str>,
    reboot_required: bool,
) -> String {
    let version = installed_version
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("неизвестно"))
        .or_else(|| {
            latest_version
                .map(str::trim)
                .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("неизвестно"))
        });
    let version_suffix = version.map(|v| format!(" {v}")).unwrap_or_default();
    let reboot_suffix = if reboot_required {
        " (требуется перезагрузка)"
    } else {
        ""
    };
    format!("{app_name}{version_suffix}{reboot_suffix}")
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
    known_installed_version: Option<&str>,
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
            cancel_reason: None,
        };
    };

    let owned_version = match known_installed_version {
        Some(ver) => Some(ver.to_string()),
        None => {
            logger::log_line(&format!(
                "Запрос локальной версии «{}» для оценки fallback-релиза",
                app.name
            ));
            lookup_installed_version_for_app(app).await
        }
    };

    match resolve_github_fallback_release(
        download_client,
        &repo,
        &installer_mask,
        &installer_exclude,
        failed_tag,
        &app.name,
        owned_version.as_deref(),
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
                cancel_reason: None,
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
                cancel_reason: None,
            }
        }
        Ok(FallbackDecision::NoneFound) => InstallFailureDto {
            message: original_message.to_string(),
            fallback_tag: None,
            fallback_version: None,
            cancelled: false,
            cancel_reason: None,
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
                cancel_reason: None,
            }
        }
    }
}

async fn lookup_installed_version_for_app(app: &AppConfig) -> Option<String> {
    let snapshot = match collect_local_snapshot(std::slice::from_ref(app)).await {
        Ok(snap) => snap,
        Err(err) => {
            logger::log_line(&format!(
                "Не удалось определить локальную версию «{}» для fallback-проверки: {err}",
                app.name
            ));
            return None;
        }
    };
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
    pending_reboot: tauri::State<'_, PendingRebootApps>,
    tray_state: tauri::State<'_, TrayRuntimeState>,
    app_handle: tauri::AppHandle,
) -> Result<AppStatusDto, String> {
    let app = find_app_config_async(app_id).await?;
    let _op_guard = ActiveOpGuard::start(&app_handle, tray_state.inner());
    let _queue_guard = install_lock.0.lock().await;

    update_tray_activity_tooltip(
        &app_handle,
        Some(format!("удаление {}…", app.name)),
    );

    match execute_uninstall(&app, &app_handle).await {
        Ok(uninstall_reboot_required) => {
            if uninstall_reboot_required {
                pending_reboot.mark(&app.id);
            }

            let mut dto = match collect_local_snapshot(std::slice::from_ref(&app)).await {
                Ok(snapshot) => {
                    let presence = resolve_presence(&app, &snapshot);
                    let valid_tag = known_tag
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty() && normalize_version(t).is_ok());
                    if let Some(tag) = valid_tag {
                        build_checked_dto(&app, presence, Ok((tag.clone(), tag)))
                    } else {
                        build_local_dto(&app, presence)
                    }
                }
                Err(scan_err) => {
                    logger::log_line(&format!(
                        "Предупреждение: удаление «{}» завершено, но пересканировать локальный статус не удалось: {scan_err}",
                        app.name
                    ));
                    let mut fallback = build_local_dto(&app, LocalAppPresence::Missing);
                    fallback.error_message = Some(format!(
                        "Удаление завершено, но не удалось обновить локальный статус: {scan_err}"
                    ));
                    fallback
                }
            };

            dto.reboot_required = pending_reboot.contains(&app.id);
            let outcome_label = if dto.reboot_required {
                format!("{} (требуется перезагрузка)", app.name)
            } else {
                app.name.clone()
            };
            let completed_msg = dto
                .reboot_required
                .then(|| "Требуется перезагрузка компьютера".to_string());

            tray_state.record_task_outcome(
                &app.name,
                TaskOutcomeKind::Uninstall,
                true,
                false,
                Some(outcome_label),
            );
            emit_progress(
                &app_handle,
                InstallProgressEvent {
                    app_id: app.id.clone(),
                    stage: InstallStage::Completed,
                    downloaded_bytes: 0,
                    total_bytes: None,
                    percent: Some(100.0),
                    message: completed_msg,
                    fallback_tag: None,
                    fallback_version: None,
                },
            );

            Ok(dto)
        }
        Err(err) => {
            tray_state.record_task_outcome(
                &app.name,
                TaskOutcomeKind::Uninstall,
                false,
                false,
                None,
            );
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
            Err(err)
        }
    }
}

async fn execute_uninstall(
    app: &AppConfig,
    app_handle: &tauri::AppHandle,
) -> Result<bool, String> {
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
        tokio::task::spawn_blocking(move || remove_downloaded_app(&id))
            .await
            .map_err(|err| format!("Сбой задачи удаления файла: {err}"))??;
        return Ok(false);
    }

    let initial_map = scan_registry_async(vec![app.clone()]).await?;
    let Some(info) = initial_map.get(&app.id) else {
        return Err(format!(
            "Запись программы «{}» не найдена в реестре Windows",
            app.name
        ));
    };

    let outcome: UninstallRunOutcome = run_registry_uninstall(app, info, app_handle).await?;

    if !outcome.is_interactive || outcome.is_nsis_self_copying {
        let deadline = Instant::now() + UNINSTALL_VERIFY_DEADLINE;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let scan_timeout = remaining.min(REGISTRY_SCAN_TIMEOUT);
            match scan_registry_with_timeout(vec![app.clone()], scan_timeout).await {
                Ok(post_map) => {
                    if !post_map.contains_key(&app.id) {
                        return Ok(outcome.reboot_required);
                    }
                }
                Err(err) => {
                    let after_scan = deadline.saturating_duration_since(Instant::now());
                    if after_scan.is_zero() {
                        break;
                    }
                    logger::log_line(&format!(
                        "Повторная проверка реестра после удаления «{}» завершилась ошибкой: {err}",
                        app.name
                    ));
                }
            }

            let sleep_for = UNINSTALL_VERIFY_INTERVAL
                .min(deadline.saturating_duration_since(Instant::now()));
            if sleep_for.is_zero() {
                break;
            }
            tokio::time::sleep(sleep_for).await;
        }

        return if outcome.is_nsis_self_copying && outcome.is_interactive {
            Err(format!(
                "Удаление «{}» было отменено или не завершилось за отведённое время",
                app.name
            ))
        } else {
            Err(format!(
                "Удаление «{}» не завершилось за отведённое время: запись всё ещё присутствует в реестре",
                app.name
            ))
        };
    }

    let post_map = scan_registry_async(vec![app.clone()]).await?;
    if post_map.contains_key(&app.id) {
        return Err(format!(
            "Удаление «{}» было отменено или не завершилось",
            app.name
        ));
    }

    Ok(outcome.reboot_required)
}

/// Открывает папку «Загрузки» в Проводнике Windows с выделенным файлом для программы режима `download`.
#[tauri::command]
pub async fn open_in_folder(app_id: String) -> Result<(), OpenFolderFailureDto> {
    let result = tokio::task::spawn_blocking(move || open_app_download_in_folder(&app_id))
        .await
        .map_err(|err| OpenFolderFailureDto {
            code: OpenFolderErrorCode::LaunchFailed,
            message: format!("Сбой открытия папки Проводника: {err}"),
        })?;

    result.map_err(|err| match err {
        OpenFolderError::FileMissing(message) => OpenFolderFailureDto {
            code: OpenFolderErrorCode::FileMissing,
            message,
        },
        OpenFolderError::InvalidPath(message) => OpenFolderFailureDto {
            code: OpenFolderErrorCode::InvalidPath,
            message,
        },
        OpenFolderError::LaunchFailed(message) => OpenFolderFailureDto {
            code: OpenFolderErrorCode::LaunchFailed,
            message,
        },
    })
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

    let app = find_app_config_async(app_id.clone()).await?;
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
    let app = find_app_config_async(app_id).await?;
    let clean_version_key = validate_version_key(&version_key)?;
    let translated = translate_release_notes_cached(
        &clients.translate,
        cache.inner(),
        &app.id,
        clean_version_key,
        &text,
    )
    .await?;
    logger::log_line(&format!(
        "Переведён список изменений для \"{}\" (ключ: {clean_version_key})",
        app.id
    ));
    Ok(translated)
}

fn validate_version_key(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Ключ версии для перевода не может быть пустым".to_string());
    }
    if trimmed.chars().count() > MAX_VERSION_KEY_LEN {
        return Err(format!(
            "Ключ версии слишком длинный (максимум {MAX_VERSION_KEY_LEN} символов)"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("Ключ версии содержит недопустимые управляющие символы".to_string());
    }
    Ok(trimmed)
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
    settings_state.save_and_update(settings).await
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

fn check_disallowed_ipv4(ip: Ipv4Addr) -> Result<(), String> {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
    if ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || is_cgnat
    {
        return Err("Запрещены ссылки на локальные или служебные IP-адреса".to_string());
    }
    Ok(())
}

fn check_disallowed_ipv6(ip: Ipv6Addr) -> Result<(), String> {
    let segments = ip.segments();
    let is_ula = (segments[0] & 0xfe00) == 0xfc00;
    let is_link_local = (segments[0] & 0xffc0) == 0xfe80;
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_ula
        || is_link_local
    {
        return Err("Запрещены ссылки на локальные или служебные IPv6-адреса".to_string());
    }
    if segments[0..6] == [0, 0, 0, 0, 0, 0xffff] {
        let mapped = Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            segments[6] as u8,
            (segments[7] >> 8) as u8,
            segments[7] as u8,
        );
        check_disallowed_ipv4(mapped)?;
    }
    Ok(())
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
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Запрещены ссылки с учётными данными".to_string());
    }
    if parsed.port().is_some_and(|port| port != 443) {
        return Err("Запрещены ссылки с нестандартным портом".to_string());
    }

    match parsed.host() {
        Some(Host::Domain(domain)) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower.is_empty()
                || lower == "localhost"
                || lower.ends_with(".localhost")
                || lower.ends_with(".local")
                || lower.ends_with(".internal")
            {
                return Err("Запрещены ссылки на локальные домены".to_string());
            }
        }
        Some(Host::Ipv4(ip)) => check_disallowed_ipv4(ip)?,
        Some(Host::Ipv6(ip)) => check_disallowed_ipv6(ip)?,
        None => return Err("В ссылке отсутствует имя хоста".to_string()),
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
    scan_registry_with_timeout(apps, REGISTRY_SCAN_TIMEOUT).await
}

async fn scan_registry_with_timeout(
    apps: Vec<AppConfig>,
    timeout: Duration,
) -> Result<HashMap<String, InstalledAppInfo>, String> {
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel_flag);
    let started = Instant::now();

    let handle = tokio::task::spawn_blocking(move || {
        scan_installed_apps_cancellable(&apps, &worker_cancel)
    });

    match tokio::time::timeout(timeout, handle).await {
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
                "Превышено время ожидания сканирования реестра Windows ({} сек). Подробности в логе: {}",
                timeout.as_secs().max(1),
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
            can_uninstall: info.can_uninstall(),
        },
        None => LocalAppPresence::Missing,
    }
}

fn build_local_dto(app: &AppConfig, presence: LocalAppPresence) -> AppStatusDto {
    let install_mode = app.effective_install_mode();
    let source_label = app.source_label();
    let homepage_url = app.resolve_homepage_url();

    let (is_installed, installed_version, download_file_path, can_uninstall, status) =
        match presence {
            LocalAppPresence::Missing => (false, None, None, false, UpdateStatus::NotInstalled),
            LocalAppPresence::InstalledRegistry {
                version,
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
                    true,
                    Some(version_label),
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
                    true,
                    Some(version_label),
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
        is_installed,
        installed_version,
        latest_version: None,
        latest_tag: None,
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
                // Не включаем в «Обновить всё» программу с неопределённой локальной версией;
                // статус `Unchecked` оставляет кнопку «Обновить» доступной и честно отражает состояние.
                dto.installed_version = Some("неизвестно".to_string());
                dto.status = UpdateStatus::Unchecked;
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

    fn sample_app() -> AppConfig {
        serde_json::from_value(serde_json::json!({
            "id": "obs-studio",
            "name": "OBS Studio",
            "category": "Медиа",
            "description": "Запись экрана",
            "registry_patterns": ["OBS Studio*"],
            "process_name": "obs64.exe",
            "extra_process_names": [],
            "repo": "obsproject/obs-studio",
            "installer_mask": "OBS-Studio-*.exe",
            "installer_exclude": [],
            "silent_args": ["/S"]
        }))
        .expect("deserialize sample AppConfig")
    }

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
        assert_eq!(
            validate_external_https_url("https://translate.google.com/").ok(),
            Some("https://translate.google.com/".to_string())
        );
        assert_eq!(
            validate_external_https_url("https://github.com:443/ip7z/7zip").ok(),
            Some("https://github.com/ip7z/7zip".to_string())
        );

        assert!(validate_external_https_url("http://www.voidtools.com/").is_err());
        assert!(validate_external_https_url("file:///C:/Windows/win.ini").is_err());
        assert!(validate_external_https_url("javascript:alert(1)").is_err());
        assert!(validate_external_https_url("https://user:pass@github.com/a/b").is_err());
        assert!(validate_external_https_url("https://github.com/a\"b").is_err());
        assert!(validate_external_https_url("https://github.com:8443/o/r").is_err());
        assert!(validate_external_https_url("https://127.0.0.1/").is_err());
        assert!(validate_external_https_url("https://2130706433/").is_err());
        assert!(validate_external_https_url("https://localhost/").is_err());
        assert!(validate_external_https_url("https://sub.localhost/").is_err());
        assert!(validate_external_https_url("https://printer.local/").is_err());
        assert!(validate_external_https_url("https://192.168.1.1/").is_err());
        assert!(validate_external_https_url("https://10.0.0.1/").is_err());
        assert!(validate_external_https_url("https://172.16.0.1/").is_err());
        assert!(validate_external_https_url("https://169.254.169.254/").is_err());
        assert!(validate_external_https_url("https://100.64.0.1/").is_err());
        assert!(validate_external_https_url("https://[::1]/").is_err());
        assert!(validate_external_https_url("https://[::ffff:127.0.0.1]/").is_err());
        assert!(validate_external_https_url("https://[fe80::1]/").is_err());
        assert!(validate_external_https_url("https://[fc00::1]/").is_err());
        assert!(validate_external_https_url("").is_err());
    }

    #[test]
    fn missing_app_reports_is_installed_false_even_on_error() {
        let app = sample_app();
        let dto = build_checked_dto(
            &app,
            LocalAppPresence::Missing,
            Err("GitHub вернул HTTP 500".to_string()),
        );
        assert!(matches!(dto.status, UpdateStatus::Error));
        assert!(!dto.is_installed);
        assert_eq!(dto.error_message.as_deref(), Some("GitHub вернул HTTP 500"));
    }

    #[test]
    fn serializes_install_cancel_reason_snake_case() {
        let dl = InstallFailureDto {
            message: "Скачивание отменено".to_string(),
            fallback_tag: None,
            fallback_version: None,
            cancelled: true,
            cancel_reason: Some(InstallCancelReason::DownloadCancelled),
        };
        let inst = InstallFailureDto {
            message: "Установка отменена".to_string(),
            fallback_tag: None,
            fallback_version: None,
            cancelled: true,
            cancel_reason: Some(InstallCancelReason::InstallCancelled),
        };
        assert_eq!(
            serde_json::to_value(&dl).expect("serialize dl")["cancel_reason"],
            "download_cancelled"
        );
        assert_eq!(
            serde_json::to_value(&inst).expect("serialize inst")["cancel_reason"],
            "install_cancelled"
        );
    }

    #[test]
    fn tracks_pending_reboot_apps_persistently_until_restart() {
        let state = PendingRebootApps::new();
        assert!(!state.contains("7zip"));
        state.mark("7zip");
        assert!(state.contains("7zip"));
        assert!(!state.contains("vlc"));
        assert!(state.snapshot().contains("7zip"));
    }

    #[test]
    fn validates_version_key_for_translation() {
        assert_eq!(validate_version_key(" v1.2.3 ").ok(), Some("v1.2.3"));
        assert!(validate_version_key("   ").is_err());
        assert!(validate_version_key("v1\n2").is_err());
        assert!(validate_version_key(&"a".repeat(MAX_VERSION_KEY_LEN + 1)).is_err());
    }

    #[test]
    fn handles_unknown_registry_version_without_panicking_or_marking_update_available() {
        let app = sample_app();

        let presence = LocalAppPresence::InstalledRegistry {
            version: "неизвестно".to_string(),
            can_uninstall: true,
        };

        let local_dto = build_local_dto(&app, presence);
        assert!(local_dto.is_installed);
        assert_eq!(local_dto.installed_version.as_deref(), Some("неизвестно"));
        assert!(matches!(local_dto.status, UpdateStatus::Unchecked));

        let checked_presence = LocalAppPresence::InstalledRegistry {
            version: "неизвестно".to_string(),
            can_uninstall: true,
        };
        let checked_dto = build_checked_dto(
            &app,
            checked_presence,
            Ok(("31.0.3".to_string(), "31.0.3".to_string())),
        );
        assert!(checked_dto.is_installed);
        assert!(matches!(checked_dto.status, UpdateStatus::Unchecked));
        assert_eq!(checked_dto.installed_version.as_deref(), Some("неизвестно"));
        assert_eq!(checked_dto.latest_version.as_deref(), Some("31.0.3"));
        assert!(checked_dto.error_message.is_none());

        let toast_label = format_install_success_label(
            "OBS Studio",
            Some("неизвестно"),
            Some("31.0.3"),
            false,
        );
        assert_eq!(toast_label, "OBS Studio 31.0.3");
        assert!(!toast_label.contains("неизвестно"));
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
    async fn caches_release_notes_with_entry_limit_and_latest_ttl() {
        let cache = ReleaseNotesCache::new();
        let latest_notes = ReleaseNotesResult {
            app_id: "app".to_string(),
            version: "1.0.0".to_string(),
            body_markdown: "- Notes".to_string(),
            release_url: "https://github.com/o/r/releases/tag/v1.0.0".to_string(),
            is_empty: false,
        };

        let expired_time = Instant::now()
            .checked_sub(RELEASE_NOTES_LATEST_TTL + Duration::from_secs(5))
            .expect("subtract ttl");
        cache
            .insert_at("app::latest".to_string(), latest_notes.clone(), expired_time)
            .await;
        assert!(cache.get("app::latest").await.is_none());

        for idx in 0..(RELEASE_NOTES_CACHE_MAX_ENTRIES + 5) {
            cache
                .insert(format!("app-{idx}::1.0.0"), latest_notes.clone())
                .await;
        }
        let len = cache.entries.read().await.len();
        assert!(len <= RELEASE_NOTES_CACHE_MAX_ENTRIES);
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
