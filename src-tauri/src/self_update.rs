use crate::config::matches_asset_mask;
use crate::github::{
    await_cancellable, download_to_path_streaming_callback, encode_url_path_segment,
    is_official_github_url, read_text_limited, send_get_checked_raw, AssetFetchError,
    DownloadCancelRegistry, FetchHttpError, RedirectPolicy, MAX_TEXT_RESPONSE_BYTES,
    SELF_UPDATE_CANCEL_KEY,
};
use crate::logger;
use crate::sources::{parse_sha256_for_file, strip_html_comments};
use crate::tray::{self, ActiveOpGuard, TrayRuntimeState};
use crate::version::normalize_version;
use crate::ManagedAppMutex;
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};
use url::Url;

const SELF_REPO: &str = "qpwqp069-sys/Obnovshik";
const SELF_LATEST_API_URL: &str = "https://api.github.com/repos/qpwqp069-sys/Obnovshik/releases/latest";
const SELF_SETUP_MASK: &str = "*Setup*.exe";
const MIN_VALID_SETUP_EXE_BYTES: u64 = 64 * 1024;
const SELF_API_TIMEOUT: Duration = Duration::from_secs(20);
const SELF_UPDATE_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_SHA256_SIDECAR_BYTES: usize = 64 * 1024;
static SELF_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// События прогресса самообновления Обновщика.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SelfUpdateStage {
    Downloading,
    Launching,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct SelfUpdateProgressEvent {
    pub stage: SelfUpdateStage,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub percent: Option<f64>,
    pub message: Option<String>,
}

/// Результат проверки новой версии самого «Обновщика» на GitHub Releases.
#[derive(Debug, Clone, Serialize)]
pub struct SelfUpdateCheckDto {
    pub current_version: String,
    pub has_update: bool,
    pub latest_version: Option<String>,
    pub latest_tag: Option<String>,
    pub release_url: String,
    pub release_notes: String,
    pub has_installer_asset: bool,
    pub asset_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSelfRelease {
    tag_name: String,
    clean_version: String,
    html_url: String,
    notes: String,
    asset: Option<SelfUpdateAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SelfUpdateAsset {
    name: String,
    url: String,
    sha256: Option<String>,
    sha256_url: Option<String>,
}

#[derive(Debug, Clone)]
struct CachedSelfRelease {
    release: ParsedSelfRelease,
    cached_at: Instant,
}

/// Кэш последнего проверенного релиза самообновления (с TTL), чтобы `start_self_update`
/// не делал повторный запрос к `api.github.com/repos/.../releases/latest`.
pub struct SelfUpdateCache {
    latest: StdMutex<Option<CachedSelfRelease>>,
    ttl: Duration,
}

impl Default for SelfUpdateCache {
    fn default() -> Self {
        Self::with_ttl(SELF_UPDATE_CACHE_TTL)
    }
}

impl SelfUpdateCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_ttl(ttl: Duration) -> Self {
        Self {
            latest: StdMutex::new(None),
            ttl,
        }
    }

    fn store(&self, parsed: ParsedSelfRelease) {
        if parsed.asset.is_none() {
            self.invalidate();
            return;
        }
        let mut guard = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(CachedSelfRelease {
            release: parsed,
            cached_at: Instant::now(),
        });
    }

    fn get(&self) -> Option<ParsedSelfRelease> {
        let mut guard = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.as_ref() {
            if entry.cached_at.elapsed() <= self.ttl && entry.release.asset.is_some() {
                return Some(entry.release.clone());
            }
            *guard = None;
        }
        None
    }

    pub(crate) fn invalidate(&self) {
        let mut guard = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
}

pub struct SelfUpdateLock {
    running: AtomicBool,
}

impl SelfUpdateLock {
    pub fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
        }
    }

    pub fn try_acquire(&self) -> Option<SelfUpdateRunGuard<'_>> {
        self.running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| SelfUpdateRunGuard(self))
    }
}

pub struct SelfUpdateRunGuard<'a>(&'a SelfUpdateLock);

impl Drop for SelfUpdateRunGuard<'_> {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::SeqCst);
    }
}

/// Проверяет наличие новой версии «Обновщика» в `qpwqp069-sys/Obnovshik` без установки
/// и сохраняет результат в `self_cache` для повторного использования при скачивании.
pub async fn check_self_update_status(
    download_client: &Client,
    self_cache: &SelfUpdateCache,
    app_handle: &AppHandle,
) -> Result<SelfUpdateCheckDto, String> {
    let current_ver = env!("CARGO_PKG_VERSION");
    let raw_json = fetch_latest_release_api_json(download_client).await?;
    let parsed = parse_self_release_json(&raw_json, current_ver)?;

    let has_update = is_version_newer(&parsed.clean_version, current_ver)?;
    if has_update && parsed.asset.is_some() {
        self_cache.store(parsed.clone());
    } else {
        self_cache.invalidate();
    }

    if let Some(tray_state) = app_handle.try_state::<TrayRuntimeState>() {
        tray_state.set_self_update_version(has_update.then(|| parsed.clean_version.clone()));
    }

    Ok(SelfUpdateCheckDto {
        current_version: current_ver.to_string(),
        has_update,
        latest_version: Some(parsed.clean_version),
        latest_tag: Some(parsed.tag_name),
        release_url: parsed.html_url,
        release_notes: parsed.notes,
        has_installer_asset: parsed.asset.is_some(),
        asset_name: parsed.asset.map(|a| a.name),
    })
}

/// Возвращает кэшированный релиз из `self_cache` либо запрашивает `/releases/latest`, если кэш пуст.
async fn resolve_self_release_with_cache<F, Fut>(
    self_cache: &SelfUpdateCache,
    current_version: &str,
    fetch_json: F,
) -> Result<(ParsedSelfRelease, bool), String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    if let Some(cached) = self_cache.get() {
        return Ok((cached, true));
    }
    let raw_json = fetch_json().await?;
    let parsed = parse_self_release_json(&raw_json, current_version)?;
    let has_update = is_version_newer(&parsed.clean_version, current_version)?;
    if has_update && parsed.asset.is_some() {
        self_cache.store(parsed.clone());
    } else {
        self_cache.invalidate();
    }
    Ok((parsed, false))
}

/// Скачивает `*Setup*.exe` новой версии в `%TEMP%`, проверяет валидность PE-файла,
/// освобождает `ObnovshikAppMutex`, запускает установщик в интерактивном режиме и завершает текущий процесс.
/// Переиспользует результат `check_self_update_status` из `self_cache`, чтобы не тратить лишний запрос к GitHub API.
pub async fn download_and_launch_self_update(
    download_client: &Client,
    self_lock: &SelfUpdateLock,
    self_cache: &SelfUpdateCache,
    cancel_registry: &DownloadCancelRegistry,
    app_handle: &AppHandle,
) -> Result<bool, String> {
    let Some(_run_guard) = self_lock.try_acquire() else {
        return Err("Самообновление уже выполняется".to_string());
    };

    let tray_state = app_handle.state::<TrayRuntimeState>();
    let mut op_guard = ActiveOpGuard::start(app_handle, tray_state.inner());
    let mut cancel_reg = cancel_registry.register(SELF_UPDATE_CANCEL_KEY);

    emit_self_progress(
        app_handle,
        SelfUpdateProgressEvent {
            stage: SelfUpdateStage::Downloading,
            downloaded_bytes: 0,
            total_bytes: None,
            percent: Some(0.0),
            message: Some("Подготовка загрузки обновления…".to_string()),
        },
    );

    let current_ver = env!("CARGO_PKG_VERSION");
    let parsed = match await_cancellable(
        Some(&mut cancel_reg.rx),
        resolve_self_release_with_cache(self_cache, current_ver, || {
            fetch_latest_release_api_json(download_client)
        }),
    )
    .await
    {
        Ok(Ok((p, from_cache))) => {
            if from_cache {
                logger::log_line(&format!(
                    "Самообновление: использованы кэшированные данные релиза {}",
                    p.tag_name
                ));
            }
            p
        }
        Ok(Err(err)) => {
            emit_self_failed(app_handle, err.clone());
            return Err(err);
        }
        Err(()) => {
            emit_self_cancelled(app_handle);
            return Ok(false);
        }
    };

    let has_update = match is_version_newer(&parsed.clean_version, current_ver) {
        Ok(v) => v,
        Err(err) => {
            emit_self_failed(app_handle, err.clone());
            return Err(err);
        }
    };

    if !has_update {
        self_cache.invalidate();
        let msg = format!("У вас уже актуальная версия (v{current_ver})");
        emit_self_failed(app_handle, msg.clone());
        return Err(msg);
    }

    let Some(asset) = parsed.asset else {
        self_cache.invalidate();
        let msg = format!(
            "В релизе {} отсутствует файл установщика по маске \"{SELF_SETUP_MASK}\". Откройте страницу релиза вручную.",
            parsed.tag_name
        );
        emit_self_failed(app_handle, msg.clone());
        return Err(msg);
    };

    let expected_sha256 = match asset.sha256 {
        Some(hash) => Some(hash),
        None => match asset.sha256_url.as_deref() {
            Some(sha_url) => {
                match await_cancellable(
                    Some(&mut cancel_reg.rx),
                    fetch_sidecar_sha256(download_client, sha_url, &asset.name),
                )
                .await
                {
                    Ok(Ok(hash)) => Some(hash),
                    Ok(Err(err)) => {
                        self_cache.invalidate();
                        emit_self_failed(app_handle, err.clone());
                        return Err(err);
                    }
                    Err(()) => {
                        emit_self_cancelled(app_handle);
                        return Ok(false);
                    }
                }
            }
            None => None,
        },
    };

    let temp_path = build_self_update_temp_path(&asset.name);
    let target_ver = parsed.clean_version.clone();
    let app_handle_for_progress = app_handle.clone();
    let last_downloaded = Arc::new(AtomicU64::new(0));
    let last_total = Arc::new(AtomicU64::new(0));
    let last_downloaded_cb = Arc::clone(&last_downloaded);
    let last_total_cb = Arc::clone(&last_total);

    let mut temp_guard = match download_to_path_streaming_callback(
        download_client,
        &asset.url,
        &RedirectPolicy::GithubOnly,
        temp_path,
        expected_sha256.as_deref(),
        false,
        Some(&mut cancel_reg.rx),
        move |downloaded_bytes, total_bytes, percent| {
            last_downloaded_cb.store(downloaded_bytes, Ordering::Relaxed);
            last_total_cb.store(total_bytes.unwrap_or(0), Ordering::Relaxed);
            let pct_label = percent
                .map(|p| format!(" ({}%)", p.round() as u64))
                .unwrap_or_default();
            tray::update_tray_activity_tooltip(
                &app_handle_for_progress,
                Some(format!("загрузка Обновщика v{target_ver}{pct_label}")),
            );
            emit_self_progress(
                &app_handle_for_progress,
                SelfUpdateProgressEvent {
                    stage: SelfUpdateStage::Downloading,
                    downloaded_bytes,
                    total_bytes,
                    percent,
                    message: None,
                },
            );
        },
    )
    .await
    {
        Ok(guard) => guard,
        Err(AssetFetchError::Cancelled) => {
            emit_self_cancelled(app_handle);
            return Ok(false);
        }
        Err(err) => {
            self_cache.invalidate();
            let msg = err.into_message();
            emit_self_failed(app_handle, msg.clone());
            return Err(msg);
        }
    };

    drop(cancel_reg);

    let validate_path = temp_guard.path.clone();
    let validate_res = tokio::task::spawn_blocking(move || validate_setup_executable(&validate_path))
        .await
        .map_err(|err| format!("Сбой проверки файла установщика: {err}"))
        .and_then(|res| res);
    if let Err(err) = validate_res {
        self_cache.invalidate();
        emit_self_failed(app_handle, err.clone());
        return Err(err);
    }

    let final_downloaded = last_downloaded.load(Ordering::Relaxed);
    let final_total = match last_total.load(Ordering::Relaxed) {
        0 => Some(final_downloaded).filter(|&v| v > 0),
        v => Some(v),
    };
    emit_self_progress(
        app_handle,
        SelfUpdateProgressEvent {
            stage: SelfUpdateStage::Launching,
            downloaded_bytes: final_downloaded,
            total_bytes: final_total,
            percent: Some(100.0),
            message: Some(format!("Запуск установщика v{}…", parsed.clean_version)),
        },
    );

    // Освобождаем ObnovshikAppMutex ДО старта Inno Setup, чтобы установщик не ждал закрытия экземпляра.
    let app_mutex = app_handle.try_state::<ManagedAppMutex>();
    if let Some(ref mutex_state) = app_mutex {
        mutex_state.release();
    }

    let spawn_path = temp_guard.path.clone();
    let spawn_res = tokio::task::spawn_blocking(move || spawn_interactive_setup(&spawn_path))
        .await
        .map_err(|err| format!("Сбой запуска установщика обновления: {err}"))
        .and_then(|res| res);

    match spawn_res {
        Ok(()) => {
            temp_guard.disarm();
            op_guard.suppress_completion_check();
            logger::log_line(&format!(
                "Запущен установщик самообновления {}; завершение текущего процесса",
                temp_guard.path.display()
            ));
            tray::prepare_and_exit_app(app_handle);
            Ok(true)
        }
        Err(err) => {
            if let Some(ref mutex_state) = app_mutex {
                if !mutex_state.reacquire() {
                    logger::log_line(
                        "Не удалось повторно захватить ObnovshikAppMutex после ошибки запуска установщика (возможно, запущен другой экземпляр)",
                    );
                }
            }
            emit_self_failed(app_handle, err.clone());
            Err(err)
        }
    }
}

async fn fetch_sidecar_sha256(
    client: &Client,
    sha_url: &str,
    asset_name: &str,
) -> Result<String, String> {
    let ctx = format!("при получении контрольной суммы SHA-256 для {asset_name}");
    let response = send_get_checked_raw(
        client,
        sha_url,
        &RedirectPolicy::GithubOnly,
        &ctx,
        false,
        Some(SELF_API_TIMEOUT),
        &[],
        true,
    )
    .await
    .map_err(|err| match err {
        FetchHttpError::HttpStatus { status, .. } => {
            format!("GitHub вернул ошибку HTTP {status} {ctx}")
        }
        FetchHttpError::Other(msg) => msg,
    })?;

    let body = read_text_limited(
        response,
        MAX_SHA256_SIDECAR_BYTES,
        SELF_API_TIMEOUT,
        &ctx,
        false,
    )
    .await?;

    parse_sha256_for_file(&body, None, Some(asset_name), "Обновщик")
}

async fn fetch_latest_release_api_json(client: &Client) -> Result<String, String> {
    let api_headers = [
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];

    let response = send_get_checked_raw(
        client,
        SELF_LATEST_API_URL,
        &RedirectPolicy::GithubOnly,
        "при проверке обновления Обновщика",
        false,
        Some(SELF_API_TIMEOUT),
        &api_headers,
        false,
    )
    .await
    .map_err(|err| match err {
        FetchHttpError::HttpStatus { status: 403 | 429, .. } => {
            "Превышен лимит запросов GitHub API. Попробуйте проверить обновление позже."
                .to_string()
        }
        FetchHttpError::HttpStatus { status: 404, .. } => {
            format!("На GitHub для {SELF_REPO} не найден опубликованный релиз.")
        }
        FetchHttpError::HttpStatus { status, .. } => {
            format!("GitHub вернул ошибку HTTP {status} при проверке обновления Обновщика")
        }
        FetchHttpError::Other(msg) => msg,
    })?;

    read_text_limited(
        response,
        MAX_TEXT_RESPONSE_BYTES,
        SELF_API_TIMEOUT,
        "при проверке обновления Обновщика",
        false,
    )
    .await
}

fn parse_self_release_json(raw_json: &str, current_version: &str) -> Result<ParsedSelfRelease, String> {
    let value: Value = serde_json::from_str(raw_json)
        .map_err(|err| format!("Не удалось разобрать ответ GitHub о релизе Обновщика: {err}"))?;

    if value.get("draft").and_then(|v| v.as_bool()).unwrap_or(false)
        || value
            .get("prerelease")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    {
        return Err("Последний релиз Обновщика помечен как черновик или пререлиз".to_string());
    }

    let tag_name = value
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "В ответе GitHub отсутствует tag_name релиза".to_string())?
        .to_string();

    let clean_version = normalize_version(&tag_name)
        .map(|v| v.clean)
        .map_err(|err| format!("Некорректный формат версии в теге \"{tag_name}\": {err}"))?;

    let html_url = value
        .get("html_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .and_then(|u| {
            Url::parse(u)
                .ok()
                .filter(|parsed| is_official_github_url(parsed, false))
                .map(|parsed| parsed.to_string())
        })
        .unwrap_or_else(|| {
            format!(
                "https://github.com/{SELF_REPO}/releases/tag/{}",
                encode_url_path_segment(&tag_name)
            )
        });

    let raw_body = value
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let notes = clean_self_update_notes(raw_body, &clean_version, current_version);

    let asset = pick_setup_asset_from_release(&value);

    Ok(ParsedSelfRelease {
        tag_name,
        clean_version,
        html_url,
        notes,
        asset,
    })
}

fn is_version_newer(candidate: &str, current: &str) -> Result<bool, String> {
    let cand = normalize_version(candidate)?;
    let cur = normalize_version(current)?;
    Ok(cand > cur)
}

fn pick_setup_asset_from_release(release_json: &Value) -> Option<SelfUpdateAsset> {
    let assets = release_json.get("assets").and_then(|v| v.as_array())?;

    let excludes = [
        "*.blockmap".to_string(),
        "*.sha256".to_string(),
        "*.sig".to_string(),
    ];
    for asset in assets {
        let dl_url = asset
            .get("browser_download_url")
            .and_then(|v| v.as_str())
            .map(str::trim)?;

        let Ok(parsed_url) = Url::parse(dl_url) else {
            continue;
        };
        if !is_official_github_url(&parsed_url, false) {
            continue;
        }

        let name = asset
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                parsed_url
                    .path_segments()
                    .and_then(|mut s| s.next_back())
                    .filter(|s| !s.is_empty())
            })?;

        if !matches_asset_mask(SELF_SETUP_MASK, &excludes, name) {
            continue;
        }

        let sha256 = asset
            .get("digest")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .and_then(|raw| raw.strip_prefix("sha256:").or_else(|| raw.strip_prefix("SHA256:")))
            .map(str::trim)
            .filter(|hex| hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()))
            .map(ToString::to_string);

        let sha256_url = if sha256.is_none() {
            let expected_sidecar = format!("{name}.sha256");
            assets.iter().find_map(|candidate| {
                let c_name = candidate.get("name").and_then(|v| v.as_str()).map(str::trim)?;
                if !c_name.eq_ignore_ascii_case(&expected_sidecar) {
                    return None;
                }
                let c_url = candidate
                    .get("browser_download_url")
                    .and_then(|v| v.as_str())
                    .map(str::trim)?;
                let parsed = Url::parse(c_url).ok()?;
                is_official_github_url(&parsed, false).then(|| parsed.to_string())
            })
        } else {
            None
        };

        return Some(SelfUpdateAsset {
            name: name.to_string(),
            url: parsed_url.to_string(),
            sha256,
            sha256_url,
        });
    }

    None
}

fn parse_markdown_heading_text(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let hash_count = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hash_count == 0 || hash_count > 6 {
        return None;
    }
    let after_hashes = &trimmed[hash_count..];
    if !after_hashes.starts_with(|c: char| c.is_whitespace()) {
        return None;
    }
    let content = after_hashes.trim();
    let stripped = content.trim_end_matches('#');
    if stripped.len() < content.len()
        && (stripped.is_empty() || stripped.ends_with(|c: char| c.is_whitespace()))
    {
        Some(stripped.trim_end())
    } else {
        Some(content)
    }
}

fn detect_note_fence_marker(trimmed_start: &str) -> Option<(char, usize)> {
    let first = trimmed_start.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed_start.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    if first == '`' && trimmed_start[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_install_footer_heading(heading_text: &str) -> bool {
    let normalized = heading_text
        .trim()
        .trim_end_matches(':')
        .to_lowercase();
    matches!(
        normalized.as_str(),
        "установка" | "installation" | "install" | "скачивание и установка"
    )
}

fn is_numeric_version_label(raw: &str) -> bool {
    !raw.is_empty()
        && !raw.starts_with('.')
        && !raw.ends_with('.')
        && !raw.contains("..")
        && raw.chars().any(|c| c.is_ascii_digit())
        && raw.chars().all(|c| c.is_ascii_digit() || c == '.')
}

fn is_redundant_release_title_heading(heading_text: &str, target_version: &str) -> bool {
    let lower = heading_text
        .trim()
        .trim_end_matches(':')
        .to_lowercase();
    if matches!(
        lower.as_str(),
        "что нового" | "what's new" | "whats new" | "changes" | "изменения"
    ) {
        return true;
    }

    let target_lower = target_version.trim().to_lowercase();
    for brand in ["обновщик", "obnovshik"] {
        if lower == brand {
            return true;
        }
        if let Some(rest) = lower.strip_prefix(brand) {
            let has_separator = rest
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace() || matches!(c, '—' | '-' | '–' | ':'));
            if !has_separator {
                continue;
            }
            let trimmed_rest = rest
                .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '—' | '-' | '–' | ':'));
            let without_v = trimmed_rest.strip_prefix('v').unwrap_or(trimmed_rest);
            if without_v.is_empty()
                || (!target_lower.is_empty() && without_v == target_lower)
                || is_numeric_version_label(without_v)
            {
                return true;
            }
        }
    }

    if !target_lower.is_empty() {
        let without_v = lower.strip_prefix('v').unwrap_or(&lower);
        if without_v == target_lower {
            return true;
        }
    }

    false
}

/// Убирает HTML-комментарии, повторяющуюся шапку с названием/версией и служебную секцию «Установка»
/// в самом конце релиза, игнорируя заголовки внутри fenced-блоков кода (` ``` ` / `~~~`).
pub fn clean_self_update_notes(raw_body: &str, target_version: &str, _current_version: &str) -> String {
    let normalized = raw_body.replace("\r\n", "\n").replace('\r', "\n");
    let stripped = strip_html_comments(&normalized);
    let mut lines: Vec<&str> = stripped.lines().collect();

    // Помечаем строки-заголовки только вне fenced-блоков кода.
    let mut headings: Vec<Option<&str>> = Vec::with_capacity(lines.len());
    let mut in_fence: Option<(char, usize)> = None;
    for line in &lines {
        let trimmed_start = line.trim_start();
        if let Some((f_char, f_len)) = in_fence {
            headings.push(None);
            let count = trimmed_start.chars().take_while(|&c| c == f_char).count();
            if count >= f_len
                && trimmed_start
                    .trim_start_matches(f_char)
                    .trim()
                    .is_empty()
            {
                in_fence = None;
            }
            continue;
        }
        if let Some((f_char, f_len)) = detect_note_fence_marker(trimmed_start) {
            in_fence = Some((f_char, f_len));
            headings.push(None);
            continue;
        }
        headings.push(parse_markdown_heading_text(line));
    }

    // Обрезаем только последнюю секцию установки, если после неё нет других заголовков.
    if let Some((last_heading_idx, heading_text)) = headings
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, h)| h.map(|text| (idx, text)))
    {
        if is_install_footer_heading(heading_text) {
            lines.truncate(last_heading_idx);
            headings.truncate(last_heading_idx);
        }
    }

    // Пропускаем пустые строки и явно служебную шапку вида `## Обновщик v1.4.2` + `### Что нового`.
    let mut start_idx = 0usize;
    while start_idx < lines.len() {
        let trimmed = lines[start_idx].trim();
        if trimmed.is_empty() {
            start_idx += 1;
            continue;
        }
        if let Some(heading_text) = headings.get(start_idx).copied().flatten() {
            if is_redundant_release_title_heading(heading_text, target_version) {
                start_idx += 1;
                continue;
            }
        }
        break;
    }

    let mut trimmed_lines = &lines[start_idx..];
    while trimmed_lines
        .last()
        .is_some_and(|line| line.trim().is_empty())
    {
        trimmed_lines = &trimmed_lines[..trimmed_lines.len() - 1];
    }

    trimmed_lines.join("\n")
}

fn build_self_update_temp_path(filename: &str) -> PathBuf {
    let clean_name: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = SELF_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "obnovshik-self-update-{}-{nonce}-{seq}-{clean_name}",
        std::process::id()
    ))
}

fn validate_setup_executable(path: &std::path::Path) -> Result<(), String> {
    let meta = std::fs::metadata(path)
        .map_err(|err| format!("Не удалось проверить скачанный установщик: {err}"))?;
    if meta.len() < MIN_VALID_SETUP_EXE_BYTES {
        return Err(format!(
            "Скачанный файл установщика слишком мал ({} байт) и может быть повреждён",
            meta.len()
        ));
    }

    let mut file = std::fs::File::open(path)
        .map_err(|err| format!("Не удалось открыть скачанный установщик: {err}"))?;
    let mut dos_header = [0u8; 0x40];
    file.read_exact(&mut dos_header)
        .map_err(|err| format!("Не удалось проверить DOS-заголовок установщика: {err}"))?;

    if &dos_header[0..2] != b"MZ" {
        return Err("Скачанный файл не является корректным исполняемым файлом Windows (.exe)".to_string());
    }

    let e_lfanew = u32::from_le_bytes([
        dos_header[0x3C],
        dos_header[0x3D],
        dos_header[0x3E],
        dos_header[0x3F],
    ]) as u64;

    if e_lfanew < 0x40 || e_lfanew.checked_add(4).is_none_or(|end| end > meta.len()) {
        return Err(
            "Скачанный файл установщика имеет повреждённый заголовок PE (некорректное смещение e_lfanew)"
                .to_string(),
        );
    }

    file.seek(SeekFrom::Start(e_lfanew))
        .map_err(|err| format!("Не удалось перейти к PE-заголовку установщика: {err}"))?;
    let mut pe_sig = [0u8; 4];
    file.read_exact(&mut pe_sig)
        .map_err(|err| format!("Не удалось прочитать PE-сигнатуру установщика: {err}"))?;

    if &pe_sig != b"PE\0\0" {
        return Err(
            "Скачанный файл не является корректным PE-приложением Windows (.exe)".to_string(),
        );
    }

    Ok(())
}

fn spawn_interactive_setup(setup_path: &std::path::Path) -> Result<(), String> {
    match std::process::Command::new(setup_path).spawn() {
        Ok(_) => Ok(()),
        Err(err) if err.raw_os_error() == Some(740) => spawn_setup_elevated(setup_path),
        Err(err) => Err(format!("Не удалось запустить установщик обновления: {err}")),
    }
}

#[cfg(windows)]
fn spawn_setup_elevated(setup_path: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let wide_path: Vec<u16> = setup_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    if wide_path
        .iter()
        .take(wide_path.len().saturating_sub(1))
        .any(|&ch| ch == 0)
    {
        return Err("Путь к установщику обновления содержит недопустимый нулевой символ".to_string());
    }
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();

    // SAFETY: `verb` и `wide_path` — валидные null-terminated UTF-16 строки;
    // аргументы передаются напрямую без shell/cmd.exe, результат <= 32 трактуется как ошибка ShellExecuteW.
    let res = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb.as_ptr(),
            wide_path.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };

    if (res as isize) <= 32 {
        return Err(format!(
            "Не удалось запросить права администратора для запуска установщика обновления (код {})",
            res as isize
        ));
    }

    Ok(())
}

#[cfg(not(windows))]
fn spawn_setup_elevated(_setup_path: &std::path::Path) -> Result<(), String> {
    Err("Недостаточно прав для запуска установщика обновления (ошибка 740).".to_string())
}

fn emit_self_progress(app_handle: &AppHandle, event: SelfUpdateProgressEvent) {
    let _ = app_handle.emit("self-update-progress", event);
}

fn emit_self_cancelled(app_handle: &AppHandle) {
    if let Some(tray_state) = app_handle.try_state::<TrayRuntimeState>() {
        tray_state.record_task_outcome(
            "«Обновщик»",
            tray::TaskOutcomeKind::SelfUpdate,
            false,
            true,
            None,
        );
    }
    emit_self_progress(
        app_handle,
        SelfUpdateProgressEvent {
            stage: SelfUpdateStage::Cancelled,
            downloaded_bytes: 0,
            total_bytes: None,
            percent: None,
            message: Some("Скачивание обновления отменено".to_string()),
        },
    );
}

fn emit_self_failed(app_handle: &AppHandle, message: String) {
    if let Some(tray_state) = app_handle.try_state::<TrayRuntimeState>() {
        tray_state.record_task_outcome(
            "«Обновщик»",
            tray::TaskOutcomeKind::SelfUpdate,
            false,
            false,
            None,
        );
    }
    emit_self_progress(
        app_handle,
        SelfUpdateProgressEvent {
            stage: SelfUpdateStage::Failed,
            downloaded_bytes: 0,
            total_bytes: None,
            percent: None,
            message: Some(message),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_setup_exe_and_parses_sha256_or_fallback_without_asset() -> Result<(), String> {
        let with_asset = r###"{
          "tag_name": "v1.4.0",
          "draft": false,
          "prerelease": false,
          "html_url": "https://github.com/qpwqp069-sys/Obnovshik/releases/tag/v1.4.0",
          "body": "## Обновщик v1.4.0\n\n### Что нового\n- Самообновление с GitHub\n- Трей и отмена скачивания\n\n### Установка\nСкачайте Obnovshik-Setup-1.4.0.exe",
          "assets": [
            {
              "name": "Obnovshik-Setup-1.4.0.exe.sha256",
              "browser_download_url": "https://github.com/qpwqp069-sys/Obnovshik/releases/download/v1.4.0/Obnovshik-Setup-1.4.0.exe.sha256"
            },
            {
              "name": "Obnovshik-Setup-1.4.0.exe",
              "digest": "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
              "browser_download_url": "https://github.com/qpwqp069-sys/Obnovshik/releases/download/v1.4.0/Obnovshik-Setup-1.4.0.exe"
            }
          ]
        }"###;

        let parsed = parse_self_release_json(with_asset, "1.3.1")?;
        assert_eq!(parsed.tag_name, "v1.4.0");
        assert_eq!(parsed.clean_version, "1.4.0");
        assert!(is_version_newer(&parsed.clean_version, "1.3.1")?);
        assert!(!is_version_newer("1.4.0", "1.4.0")?);
        assert!(!is_version_newer("1.3.0", "1.4.0")?);

        let asset = parsed.asset.expect("setup exe should be matched");
        assert_eq!(asset.name, "Obnovshik-Setup-1.4.0.exe");
        assert_eq!(
            asset.sha256.as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );

        assert!(!parsed.notes.contains("## Обновщик"));
        assert!(!parsed.notes.contains("### Что нового"));
        assert!(!parsed.notes.contains("### Установка"));
        assert!(parsed.notes.contains("- Самообновление с GitHub"));

        let without_setup = r###"{
          "tag_name": "v1.5.0",
          "draft": false,
          "prerelease": false,
          "html_url": "https://github.com/qpwqp069-sys/Obnovshik/releases/tag/v1.5.0",
          "body": "- Новая версия без прикреплённого Setup",
          "assets": [
            {
              "name": "source-code.zip",
              "browser_download_url": "https://github.com/qpwqp069-sys/Obnovshik/releases/download/v1.5.0/source-code.zip"
            }
          ]
        }"###;

        let parsed_no_setup = parse_self_release_json(without_setup, "1.4.0")?;
        assert!(parsed_no_setup.asset.is_none());
        assert_eq!(
            parsed_no_setup.html_url,
            "https://github.com/qpwqp069-sys/Obnovshik/releases/tag/v1.5.0"
        );
        assert_eq!(
            parsed_no_setup.notes,
            "- Новая версия без прикреплённого Setup"
        );

        Ok(())
    }

    #[test]
    fn validates_pe_mz_header_and_min_size() {
        let base = std::env::temp_dir().join(format!("obnovshik-pe-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("create temp dir");

        let tiny = base.join("tiny.exe");
        std::fs::write(&tiny, b"MZshort").expect("write tiny exe");
        assert!(validate_setup_executable(&tiny).is_err());

        let not_pe = base.join("html.exe");
        let mut html_bytes = vec![b'<'; 70 * 1024];
        html_bytes[1] = b'!';
        std::fs::write(&not_pe, html_bytes).expect("write non-mz file");
        assert!(validate_setup_executable(&not_pe).is_err());

        let valid = base.join("valid.exe");
        let mut pe_bytes = vec![0u8; 70 * 1024];
        pe_bytes[0] = b'M';
        pe_bytes[1] = b'Z';
        pe_bytes[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        pe_bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        std::fs::write(&valid, pe_bytes).expect("write valid pe mock");
        assert!(validate_setup_executable(&valid).is_ok());

        let bad_lfanew = base.join("bad-lfanew.exe");
        let mut bad_offset = vec![0u8; 70 * 1024];
        bad_offset[0] = b'M';
        bad_offset[1] = b'Z';
        bad_offset[0x3C..0x40].copy_from_slice(&0xFFFF_0000u32.to_le_bytes());
        std::fs::write(&bad_lfanew, bad_offset).expect("write bad lfanew mock");
        assert!(validate_setup_executable(&bad_lfanew).is_err());

        let bad_pe_sig = base.join("bad-pe.exe");
        let mut bad_sig = vec![0u8; 70 * 1024];
        bad_sig[0] = b'M';
        bad_sig[1] = b'Z';
        bad_sig[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        bad_sig[0x80..0x84].copy_from_slice(b"NOPE");
        std::fs::write(&bad_pe_sig, bad_sig).expect("write bad pe sig mock");
        assert!(validate_setup_executable(&bad_pe_sig).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn clean_notes_preserves_mid_changelog_and_descriptive_version_headings() {
        let body = "## Обновщик v1.5.0\n\n### Исправлено в 1.5.0\n- Исправлен баг с треем\n\n### Установка портативных программ\n- Улучшена проверка пути\n\n### Установка\nСкачайте Obnovshik-Setup-1.5.0.exe";
        let cleaned = clean_self_update_notes(body, "1.5.0", "1.4.2");
        assert!(cleaned.starts_with("### Исправлено в 1.5.0"));
        assert!(cleaned.contains("### Установка портативных программ"));
        assert!(cleaned.contains("- Улучшена проверка пути"));
        assert!(!cleaned.contains("Obnovshik-Setup-1.5.0.exe"));

        let mid_install = "### Установка\n- Фикс прав\n\n### Безопасность\n- Проверка SHA-256";
        let cleaned_mid = clean_self_update_notes(mid_install, "1.5.0", "1.4.2");
        assert_eq!(cleaned_mid, mid_install);

        let tricky = "<!-- comment -->\r## Обновщик...\r\n### Поддержка C#\r\n```md\r\n### Установка\r\n```\r\n####### Не заголовок";
        let cleaned_tricky = clean_self_update_notes(tricky, "1.5.0", "1.4.2");
        assert!(!cleaned_tricky.contains("<!-- comment -->"));
        assert!(cleaned_tricky.contains("## Обновщик..."));
        assert!(cleaned_tricky.contains("### Поддержка C#"));
        assert!(cleaned_tricky.contains("```md\n### Установка\n```"));
        assert!(cleaned_tricky.contains("####### Не заголовок"));
    }

    #[test]
    fn picks_sidecar_sha256_url_when_digest_missing_and_encodes_fallback_html_url() -> Result<(), String> {
        let json = r###"{
          "tag_name": "v1.5.1+build 1",
          "draft": false,
          "prerelease": false,
          "html_url": "https://evil.example.com/spoof",
          "body": "- Фикс",
          "assets": [
            {
              "name": "Obnovshik-Setup-1.5.1.exe",
              "browser_download_url": "https://github.com/qpwqp069-sys/Obnovshik/releases/download/v1.5.1/Obnovshik-Setup-1.5.1.exe"
            },
            {
              "name": "Obnovshik-Setup-1.5.1.exe.sha256",
              "browser_download_url": "https://github.com/qpwqp069-sys/Obnovshik/releases/download/v1.5.1/Obnovshik-Setup-1.5.1.exe.sha256"
            }
          ]
        }"###;
        let parsed = parse_self_release_json(json, "1.5.0")?;
        assert_eq!(
            parsed.html_url,
            "https://github.com/qpwqp069-sys/Obnovshik/releases/tag/v1.5.1%2Bbuild%201"
        );
        let asset = parsed.asset.expect("setup asset should exist");
        assert!(asset.sha256.is_none());
        assert_eq!(
            asset.sha256_url.as_deref(),
            Some("https://github.com/qpwqp069-sys/Obnovshik/releases/download/v1.5.1/Obnovshik-Setup-1.5.1.exe.sha256")
        );
        Ok(())
    }

    #[tokio::test]
    async fn reuses_cached_self_release_without_second_fetch() -> Result<(), String> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = SelfUpdateCache::new();
        let calls = AtomicUsize::new(0);
        let sample = r#"{
            "tag_name": "v1.5.0",
            "draft": false,
            "prerelease": false,
            "html_url": "https://github.com/qpwqp069-sys/Obnovshik/releases/tag/v1.5.0",
            "body": "- Новая версия",
            "assets": [
                {
                    "name": "Obnovshik-Setup-1.5.0.exe",
                    "browser_download_url": "https://github.com/qpwqp069-sys/Obnovshik/releases/download/v1.5.0/Obnovshik-Setup-1.5.0.exe"
                }
            ]
        }"#;

        let (first, cached1) = resolve_self_release_with_cache(&cache, "1.4.2", || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(sample.to_string())
        })
        .await?;
        assert!(!cached1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let (second, cached2) = resolve_self_release_with_cache(&cache, "1.4.2", || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err("second fetch must not be called".to_string())
        })
        .await?;
        assert!(cached2);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(first, second);

        // Истёкший TTL сбрасывает кэш.
        let expiring = SelfUpdateCache::with_ttl(Duration::from_millis(25));
        expiring.store(first.clone());
        assert!(expiring.get().is_some());
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(expiring.get().is_none());

        // Релиз без asset не кэшируется.
        let no_asset = ParsedSelfRelease {
            asset: None,
            ..first
        };
        cache.store(no_asset);
        assert!(cache.get().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn follows_redirect_when_streaming_self_update_check() -> Result<(), String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let initial = Url::parse(SELF_LATEST_API_URL).map_err(|e| e.to_string())?;
        let cdn = Url::parse("https://objects.githubusercontent.com/release-asset/123")
            .map_err(|e| e.to_string())?;
        let evil = Url::parse("https://evil.example.com/setup.exe").map_err(|e| e.to_string())?;
        assert!(crate::github::validate_url_for_hop(&initial, &RedirectPolicy::GithubOnly, true).is_ok());
        assert!(crate::github::validate_url_for_hop(&cdn, &RedirectPolicy::GithubOnly, false).is_ok());
        assert!(crate::github::validate_url_for_hop(&evil, &RedirectPolicy::GithubOnly, false).is_err());

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;

        let server = tokio::spawn(async move {
            if let Ok((mut s1, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s1.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/target\r\nContent-Length: 0\r\n\r\n"
                );
                let _ = s1.write_all(resp.as_bytes()).await;
            }
            if let Ok((mut s2, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s2.read(&mut buf).await;
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                let _ = s2.write_all(resp.as_bytes()).await;
            }
        });

        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|e| e.to_string())?;

        // 1) Не-HTTPS адрес по-прежнему отклоняется политикой GithubOnly до сети.
        let blocked = send_get_checked_raw(
            &client,
            &format!("http://{addr}/start"),
            &RedirectPolicy::GithubOnly,
            "test",
            false,
            Some(Duration::from_secs(5)),
            &[],
            true,
        )
        .await;
        assert!(blocked.is_err());

        // 2) Сам механизм обработки 302-редиректа проходит переход 302 -> 200 и возвращает тело "ok".
        let resp = crate::github::send_get_checked_with_validator(
            &client,
            &format!("http://{addr}/start"),
            "test",
            false,
            Some(Duration::from_secs(5)),
            &[],
            |url, _| {
                if url.host_str() == Some("127.0.0.1") {
                    Ok(())
                } else {
                    Err("unexpected host".to_string())
                }
            },
        )
        .await
        .map_err(|err| match err {
            FetchHttpError::HttpStatus { message, .. } | FetchHttpError::Other(message) => message,
        })?;
        let body = read_text_limited(resp, 64, Duration::from_secs(5), "test", false).await?;
        assert_eq!(body, "ok");

        server.abort();
        Ok(())
    }
}
