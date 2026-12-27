use crate::config::{is_allowed_https_url, matches_asset_mask};
use crate::version::normalize_version;
use reqwest::header::LOCATION;
use reqwest::redirect::Policy;
use reqwest::{Client, Response};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::future::Future;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering as AtomicOrdering},
    Arc, Mutex as StdMutex,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use url::{Host, Url};

const MAX_REPO_REDIRECTS: usize = 2;
const MAX_DOWNLOAD_REDIRECTS: usize = 6;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const METADATA_TIMEOUT: Duration = Duration::from_secs(20);
const CHUNK_READ_TIMEOUT: Duration = Duration::from_secs(20);
const PROGRESS_THROTTLE: Duration = Duration::from_millis(100);
pub(crate) const MAX_TEXT_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Этап установки/обновления/скачивания для событий прогресса на фронтенд.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallStage {
    Downloading,
    Installing,
    Uninstalling,
    Completed,
    Cancelled,
    Failed,
}

/// Событие прогресса скачивания/установки, отправляемое через Tauri events.
#[derive(Debug, Clone, serde::Serialize)]
pub struct InstallProgressEvent {
    pub app_id: String,
    pub stage: InstallStage,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub percent: Option<f64>,
    pub message: Option<String>,
    pub fallback_tag: Option<String>,
    pub fallback_version: Option<String>,
}

/// Ошибка загрузки ассета или метаданных с различением отсутствия файла, отмены и прочих сбоев.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetFetchError {
    NotFound(String),
    Cancelled,
    Other(String),
}

impl AssetFetchError {
    pub fn into_message(self) -> String {
        match self {
            Self::NotFound(msg) | Self::Other(msg) => msg,
            Self::Cancelled => "Скачивание отменено пользователем".to_string(),
        }
    }
}

pub const SELF_UPDATE_CANCEL_KEY: &str = "__self_update__";

struct CancelEntry {
    cancel_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
    generation: u64,
}

#[derive(Default)]
struct CancelRegistryState {
    shutting_down: bool,
    next_generation: u64,
    entries: HashMap<String, CancelEntry>,
}

/// Реестр токенов отмены для активных загрузок (обычных программ и самообновления).
#[derive(Default)]
pub struct DownloadCancelRegistry {
    state: Arc<StdMutex<CancelRegistryState>>,
}

impl DownloadCancelRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Регистрирует активное скачивание под ключом `key` и возвращает RAII-регистрацию с каналом отмены.
    pub fn register(&self, key: &str) -> DownloadCancelRegistration {
        let (rx, done_tx, generation, previous_tx) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let initial = guard.shutting_down;
            let (cancel_tx, rx) = watch::channel(initial);
            let (done_tx, done_rx) = watch::channel(false);
            guard.next_generation = guard.next_generation.wrapping_add(1);
            let generation = guard.next_generation;
            let prev = guard
                .entries
                .insert(
                    key.to_string(),
                    CancelEntry {
                        cancel_tx,
                        done_rx,
                        generation,
                    },
                )
                .map(|entry| entry.cancel_tx);
            (rx, done_tx, generation, prev)
        };

        if let Some(old_tx) = previous_tx {
            let _ = old_tx.send(true);
        }

        DownloadCancelRegistration {
            state: Arc::clone(&self.state),
            key: key.to_string(),
            rx,
            done_tx,
            generation,
        }
    }

    /// Переводит реестр в режим завершения работы, отменяет все активные загрузки и ждёт очистки временных файлов.
    pub async fn shutdown_and_cancel_all(&self, timeout: Duration) {
        let items = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutting_down = true;
            guard
                .entries
                .values()
                .map(|entry| (entry.cancel_tx.clone(), entry.done_rx.clone()))
                .collect::<Vec<_>>()
        };
        Self::cancel_items_and_wait(items, timeout).await;
    }

    /// Инициирует отмену скачивания для указанного `key`; возвращает `true`, если активная загрузка найдена.
    pub fn cancel(&self, key: &str) -> bool {
        let tx = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.entries.get(key).map(|entry| entry.cancel_tx.clone())
        };
        if let Some(sender) = tx {
            let _ = sender.send(true);
            true
        } else {
            false
        }
    }

    /// Инициирует отмену всех активных загрузок и ожидает закрытия дескрипторов и удаления `.part`/временных файлов.
    pub async fn cancel_all_and_wait(&self, timeout: Duration) {
        let items = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .entries
                .values()
                .map(|entry| (entry.cancel_tx.clone(), entry.done_rx.clone()))
                .collect::<Vec<_>>()
        };
        Self::cancel_items_and_wait(items, timeout).await;
    }

    async fn cancel_items_and_wait(
        items: Vec<(watch::Sender<bool>, watch::Receiver<bool>)>,
        timeout: Duration,
    ) {
        for (cancel_tx, _) in &items {
            let _ = cancel_tx.send(true);
        }

        let deadline = Instant::now() + timeout;
        for (_, mut done_rx) in items {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let _ = tokio::time::timeout(remaining, wait_watch_true(&mut done_rx)).await;
        }
    }
}

/// RAII-обёртка активной регистрации скачивания; при Drop освобождает запись и уведомляет ожидающих завершения.
pub struct DownloadCancelRegistration {
    state: Arc<StdMutex<CancelRegistryState>>,
    key: String,
    pub rx: watch::Receiver<bool>,
    done_tx: watch::Sender<bool>,
    generation: u64,
}

impl Drop for DownloadCancelRegistration {
    fn drop(&mut self) {
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .entries
                .get(&self.key)
                .is_some_and(|entry| entry.generation == self.generation)
            {
                guard.entries.remove(&self.key);
            }
        }
        let _ = self.done_tx.send(true);
    }
}

async fn wait_watch_true(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

pub fn is_cancelled_now(cancel_rx: &Option<&mut watch::Receiver<bool>>) -> bool {
    cancel_rx
        .as_deref()
        .is_some_and(|rx| *rx.borrow())
}

/// Выполняет `fut` с возможностью мгновенного прерывания через `cancel_rx`.
pub async fn await_cancellable<T>(
    cancel_rx: Option<&mut watch::Receiver<bool>>,
    fut: impl Future<Output = T>,
) -> Result<T, ()> {
    let Some(rx) = cancel_rx else {
        return Ok(fut.await);
    };
    if *rx.borrow() {
        return Err(());
    }
    tokio::select! {
        biased;
        _ = wait_watch_true(rx) => Err(()),
        output = fut => Ok(output),
    }
}

/// Найденный предыдущий стабильный GitHub-релиз с подходящим установщиком.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubFallbackCandidate {
    pub tag: String,
    pub clean_version: String,
}

/// Результат проверки применимости fallback-версии относительно установленной версии.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackDecision {
    Offer {
        tag: String,
        version: String,
        message: String,
    },
    NotNewer(String),
    NoneFound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FetchHttpError {
    HttpStatus { status: u16, message: String },
    Other(String),
}

impl FetchHttpError {
    fn into_message(self) -> String {
        match self {
            Self::HttpStatus { message, .. } | Self::Other(message) => message,
        }
    }

    fn into_asset_fetch_error(self) -> AssetFetchError {
        match self {
            Self::HttpStatus { status: 404, message } => AssetFetchError::NotFound(message),
            Self::HttpStatus { message, .. } | Self::Other(message) => {
                AssetFetchError::Other(message)
            }
        }
    }
}

/// Политика проверки HTTPS-адресов и редиректов для источника загрузки.
#[derive(Debug, Clone)]
pub enum RedirectPolicy {
    GithubOnly,
    AllowedHosts(Vec<String>),
    MirrorWithVerifiedHash(Vec<String>),
}

/// Временный файл (установщик в TEMP или `.part` в Загрузках) с автоудалением при drop.
pub struct TempFileGuard {
    pub path: PathBuf,
    cleanup_on_drop: bool,
}

impl TempFileGuard {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            cleanup_on_drop: true,
        }
    }

    /// Отключает автоудаление после успешного переноса/сохранения файла.
    pub fn disarm(&mut self) {
        self.cleanup_on_drop = false;
    }

    /// Немедленно удаляет временный файл и снимает отложенное удаление в `Drop`.
    pub fn cleanup_now(mut self) {
        if self.cleanup_on_drop {
            let _ = std::fs::remove_file(&self.path);
            self.cleanup_on_drop = false;
        }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.cleanup_on_drop {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Создает HTTP-клиент без автоматических редиректов для `HEAD` и проверки заголовка `Location`.
pub fn create_http_client() -> Result<Client, String> {
    Client::builder()
        .redirect(Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(Duration::from_secs(15))
        .user_agent(concat!("Obnovshik/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| format!("Не удалось инициализировать HTTP-клиент: {err}"))
}

/// Создает HTTP-клиент для загрузки страниц и потокового скачивания файлов.
/// Перенаправления обрабатываются вручную в `send_get_checked` с учётом `RedirectPolicy`
/// каждого источника, с таймаутом подключения 15 с и по-чанковым таймаутом 20 с.
pub fn create_download_client() -> Result<Client, String> {
    Client::builder()
        .redirect(Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(Duration::from_secs(1800))
        .user_agent(concat!("Obnovshik/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| format!("Не удалось инициализировать клиент скачивания: {err}"))
}

/// Проверяет, что URL использует HTTPS на стандартном порту без userinfo и ведет на официальный домен GitHub.
pub fn is_official_github_url(parsed: &Url, allow_cdn: bool) -> bool {
    if parsed.scheme() != "https" {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    if parsed.port().is_some_and(|port| port != 443) {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    if host_lower == "github.com" || host_lower.ends_with(".github.com") {
        return true;
    }
    if allow_cdn
        && matches!(
            host_lower.as_str(),
            "objects.githubusercontent.com"
                | "release-assets.githubusercontent.com"
                | "github-releases.githubusercontent.com"
        )
    {
        return true;
    }
    false
}

/// Возвращает `true`, если IP-адрес относится к loopback, link-local, unspecified,
/// broadcast или приватной сети (включая IPv4-mapped IPv6).
pub fn is_disallowed_redirect_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_private()
                || v4.is_broadcast()
                || v4.octets()[0] == 0
        }
        IpAddr::V6(v6) => {
            if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                return is_disallowed_redirect_ip(IpAddr::V4(mapped_v4));
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 link-local
                || (seg0 & 0xfe00) == 0xfc00 // fc00::/7 unique local (private)
        }
    }
}

/// Возвращает `true`, если хост URL запрещён для редиректа (локальный, приватный IP или `.local`/`.localhost`).
pub fn is_disallowed_redirect_host(url: &Url) -> bool {
    match url.host() {
        None => true,
        Some(Host::Ipv4(v4)) => is_disallowed_redirect_ip(IpAddr::V4(v4)),
        Some(Host::Ipv6(v6)) => is_disallowed_redirect_ip(IpAddr::V6(v6)),
        Some(Host::Domain(domain)) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower.is_empty()
                || lower == "localhost"
                || lower.ends_with(".localhost")
                || lower.ends_with(".local")
            {
                return true;
            }
            lower.parse::<IpAddr>().is_ok_and(is_disallowed_redirect_ip)
        }
    }
}

/// Читает тело текстового HTTP-ответа потоково с ограничением размера `max_bytes` и таймаутом.
pub(crate) async fn read_text_limited(
    mut response: Response,
    max_bytes: usize,
    read_timeout: Duration,
    context: &str,
    suggest_vpn_on_timeout: bool,
) -> Result<String, String> {
    if let Some(len) = response.content_length() {
        if len > max_bytes as u64 {
            return Err(format!(
                "Ответ сервера {context} превышает допустимый размер ({len} байт, лимит {max_bytes} байт)"
            ));
        }
    }

    let read_fut = async {
        let initial_cap = response
            .content_length()
            .and_then(|l| usize::try_from(l).ok())
            .unwrap_or(0)
            .min(max_bytes)
            .min(64 * 1024);
        let mut buf = Vec::with_capacity(initial_cap);

        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| format_reqwest_error(context, &err, suggest_vpn_on_timeout))?
        {
            if chunk.len() > max_bytes.saturating_sub(buf.len()) {
                return Err(format!(
                    "Ответ сервера {context} превышает допустимый размер (лимит {max_bytes} байт)"
                ));
            }
            buf.extend_from_slice(&chunk);
        }

        Ok(String::from_utf8_lossy(&buf).into_owned())
    };

    tokio::time::timeout(read_timeout, read_fut)
        .await
        .map_err(|_| timeout_error_message(context, suggest_vpn_on_timeout))?
}

/// Получает тег последнего релиза на GitHub через HEAD-запрос к `/releases/latest`
/// без использования GitHub REST API.
pub async fn fetch_latest_tag(client: &Client, repo: &str) -> Result<String, String> {
    let mut url = format!("https://github.com/{repo}/releases/latest");

    for _ in 0..=MAX_REPO_REDIRECTS {
        let response = client
            .head(&url)
            .send()
            .await
            .map_err(|err| format!("Ошибка подключения к GitHub ({repo}): {err}"))?;

        let status = response.status();
        if !status.is_redirection() {
            return Err(format!(
                "GitHub не вернул перенаправление на релиз для {repo} (HTTP {})",
                status.as_u16()
            ));
        }

        let location = response
            .headers()
            .get(LOCATION)
            .ok_or_else(|| format!("В ответе GitHub для {repo} отсутствует заголовок Location"))?
            .to_str()
            .map_err(|_| format!("Некорректная кодировка заголовка Location для {repo}"))?
            .trim();

        let base = Url::parse(&url)
            .map_err(|err| format!("Некорректный адрес запроса релиза для {repo}: {err}"))?;
        let parsed = base.join(location).map_err(|err| {
            format!("Некорректный URL перенаправления для {repo}: {err}")
        })?;
        if !is_official_github_url(&parsed, false) {
            return Err(format!(
                "Перенаправление для {repo} ведет на сторонний домен: {parsed}"
            ));
        }

        if parsed.path().contains("/releases/tag/") {
            return extract_tag_from_location(parsed.as_str(), repo);
        }

        if parsed.path().trim_end_matches('/').ends_with("/releases/latest") {
            url = parsed.to_string();
            continue;
        }

        return Err(format!(
            "Для {repo} не найден опубликованный релиз в заголовке Location ({location})"
        ));
    }

    Err(format!(
        "Превышено число перенаправлений при проверке релиза для {repo}"
    ))
}

/// Извлекает тег релиза из URL вида `https://github.com/{owner}/{repo}/releases/tag/{tag}`
/// и декодирует percent-encoding (например, `%2B` → `+`, `%20` → пробел).
pub fn extract_tag_from_location(location: &str, repo: &str) -> Result<String, String> {
    let (_, raw_tail) = location.split_once("/releases/tag/").ok_or_else(|| {
        format!("Не удалось извлечь тег релиза из Location для {repo}: {location}")
    })?;

    let raw_segment = raw_tail
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
        .trim();

    let decoded = percent_decode_str(raw_segment);
    let clean_tag = decoded.trim();
    if clean_tag.is_empty() {
        return Err(format!("Пустой тег релиза в заголовке Location для {repo}"));
    }

    Ok(clean_tag.to_string())
}

/// Загружает `releases/expanded_assets/{tag}`, находит файл по `installer_mask` и `installer_exclude`
/// и проверяет, что URL ведет на `https://github.com`.
pub async fn fetch_installer_url_checked(
    client: &Client,
    repo: &str,
    tag: &str,
    installer_mask: &str,
    installer_exclude: &[String],
    app_name: &str,
) -> Result<(String, String), AssetFetchError> {
    let encoded_tag = encode_url_path_segment(tag);
    let assets_url = format!("https://github.com/{repo}/releases/expanded_assets/{encoded_tag}");
    let ctx = format!("при получении списка файлов релиза {tag} для «{app_name}»");
    let response = send_get_checked_raw(
        client,
        &assets_url,
        &RedirectPolicy::GithubOnly,
        &ctx,
        false,
        Some(METADATA_TIMEOUT),
        &[],
        false,
    )
    .await
    .map_err(FetchHttpError::into_asset_fetch_error)?;

    let html = read_text_limited(
        response,
        MAX_TEXT_RESPONSE_BYTES,
        METADATA_TIMEOUT,
        &ctx,
        false,
    )
    .await
    .map_err(AssetFetchError::Other)?;

    extract_installer_url_from_html(&html, installer_mask, installer_exclude, app_name, tag)
        .map_err(AssetFetchError::NotFound)
}

/// Извлекает из HTML `expanded_assets` ссылку на ассет по маске и проверяет домен GitHub.
pub fn extract_installer_url_from_html(
    html: &str,
    installer_mask: &str,
    installer_exclude: &[String],
    app_name: &str,
    tag: &str,
) -> Result<(String, String), String> {
    let mut cursor = html;
    while let Some(pos) = cursor.find("href=\"") {
        let after_quote = &cursor[pos + "href=\"".len()..];
        let Some(end_quote) = after_quote.find('"') else {
            break;
        };
        let raw_href = &after_quote[..end_quote];
        cursor = &after_quote[end_quote + 1..];

        if !raw_href.contains("/releases/download/") {
            continue;
        }

        let clean_href = raw_href.replace("&amp;", "&");
        let full_url = if clean_href.starts_with('/') {
            format!("https://github.com{clean_href}")
        } else {
            clean_href
        };

        let Ok(parsed) = Url::parse(&full_url) else {
            continue;
        };

        if !is_official_github_url(&parsed, false) {
            continue;
        }

        let Some(raw_filename) = parsed
            .path_segments()
            .and_then(|mut segments| segments.next_back())
            .filter(|name| !name.is_empty())
        else {
            continue;
        };

        let filename = percent_decode_str(raw_filename);
        if matches_asset_mask(installer_mask, installer_exclude, &filename) {
            return Ok((parsed.to_string(), filename));
        }
    }

    Err(format!(
        "В релизе {tag} для «{app_name}» не найден файл по маске \"{installer_mask}\""
    ))
}

/// Декодирует percent-encoded сегмент URL (например, `%20` → пробел, `%2B` → `+`) с сохранением валидного UTF-8.
pub fn percent_decode_str(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Загружает описание релиза (Markdown `body` и `html_url`) через GitHub REST API
/// лениво по запросу для указанного тега (или `/releases/latest`, если тег не задан).
/// Четвёртый элемент кортежа равен `false`, если запрошенный тег вернул 404 и пришлось
/// подставить `/releases/latest` (чтобы вызывающий код не кэшировал чужие заметки под старым ключом).
pub async fn fetch_github_release_notes(
    client: &Client,
    repo: &str,
    known_tag: Option<&str>,
    app_name: &str,
) -> Result<(String, String, String, bool), String> {
    let clean_tag = known_tag.map(str::trim).filter(|t| !t.is_empty());
    let api_headers = [
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];

    let (response, used_tag, requested_tag_opt) = if let Some(tag) = clean_tag {
        let encoded_tag = encode_url_path_segment(tag);
        let tag_url = format!("https://api.github.com/repos/{repo}/releases/tags/{encoded_tag}");
        let ctx = format!("при загрузке описания релиза {tag} для «{app_name}»");
        match send_get_checked_raw(
            client,
            &tag_url,
            &RedirectPolicy::GithubOnly,
            &ctx,
            false,
            Some(METADATA_TIMEOUT),
            &api_headers,
            false,
        )
        .await
        {
            Ok(resp) => (resp, tag.to_string(), Some(tag)),
            Err(FetchHttpError::HttpStatus { status: 404, .. }) => {
                let latest_url = format!("https://api.github.com/repos/{repo}/releases/latest");
                let resp = send_get_checked_raw(
                    client,
                    &latest_url,
                    &RedirectPolicy::GithubOnly,
                    &format!("при загрузке описания последнего релиза «{app_name}»"),
                    false,
                    Some(METADATA_TIMEOUT),
                    &api_headers,
                    false,
                )
                .await
                .map_err(|e| map_github_http_error(e, app_name))?;
                (resp, String::new(), Some(tag))
            }
            Err(err) => return Err(map_github_http_error(err, app_name)),
        }
    } else {
        let latest_url = format!("https://api.github.com/repos/{repo}/releases/latest");
        let resp = send_get_checked_raw(
            client,
            &latest_url,
            &RedirectPolicy::GithubOnly,
            &format!("при загрузке описания последнего релиза «{app_name}»"),
            false,
            Some(METADATA_TIMEOUT),
            &api_headers,
            false,
        )
        .await
        .map_err(|e| map_github_http_error(e, app_name))?;
        (resp, String::new(), None)
    };

    let raw_json = read_text_limited(
        response,
        MAX_TEXT_RESPONSE_BYTES,
        METADATA_TIMEOUT,
        &format!("при чтении описания релиза для «{app_name}»"),
        false,
    )
    .await?;

    let (resolved_tag, body, html_url) =
        parse_github_release_notes_json(&raw_json, repo, &used_tag, app_name)?;
    let matches_requested = requested_tag_opt
        .is_none_or(|req| is_same_release_tag(&resolved_tag, req));
    Ok((resolved_tag, body, html_url, matches_requested))
}

fn map_github_http_error(err: FetchHttpError, app_name: &str) -> String {
    match err {
        FetchHttpError::HttpStatus { status: 403 | 429, .. } => format!(
            "Превышен лимит запросов GitHub API для «{app_name}». Вы можете открыть описание релиза в браузере."
        ),
        other => other.into_message(),
    }
}

pub fn encode_url_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | '_' | '~') {
            out.push(ch);
        } else {
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

pub fn parse_github_release_notes_json(
    raw_json: &str,
    repo: &str,
    fallback_tag: &str,
    app_name: &str,
) -> Result<(String, String, String), String> {
    let val: serde_json::Value = serde_json::from_str(raw_json).map_err(|err| {
        format!("Некорректный JSON описания релиза от GitHub для «{app_name}»: {err}")
    })?;

    let resolved_tag = val
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_tag)
        .to_string();

    let body = val
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let fallback_url = if resolved_tag.is_empty() {
        format!("https://github.com/{repo}/releases")
    } else {
        format!(
            "https://github.com/{repo}/releases/tag/{}",
            encode_url_path_segment(&resolved_tag)
        )
    };

    let html_url = val
        .get("html_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|raw| {
            Url::parse(raw)
                .ok()
                .is_some_and(|parsed| is_official_github_url(&parsed, false))
        })
        .map(str::to_string)
        .unwrap_or(fallback_url);

    Ok((resolved_tag, body, html_url))
}

/// Запрашивает последние 30 релизов через GitHub API и ищет первый предыдущий стабильный релиз
/// (без `draft`/`prerelease`), содержащий файл по `installer_mask`/`installer_exclude`.
pub async fn resolve_github_fallback_release(
    client: &Client,
    repo: &str,
    installer_mask: &str,
    installer_exclude: &[String],
    failed_tag: &str,
    app_name: &str,
    installed_version: Option<&str>,
) -> Result<FallbackDecision, String> {
    let api_url = format!("https://api.github.com/repos/{repo}/releases?per_page=30");
    let api_headers = [
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];

    let response = send_get_checked_raw(
        client,
        &api_url,
        &RedirectPolicy::GithubOnly,
        &format!("при поиске предыдущей стабильной версии для «{app_name}»"),
        false,
        Some(METADATA_TIMEOUT),
        &api_headers,
        false,
    )
    .await
    .map_err(|err| map_github_http_error(err, app_name))?;

    let raw_json = read_text_limited(
        response,
        MAX_TEXT_RESPONSE_BYTES,
        METADATA_TIMEOUT,
        &format!("при чтении списка релизов GitHub API для «{app_name}»"),
        false,
    )
    .await?;

    let Some(candidate) = find_fallback_release_from_json(
        &raw_json,
        failed_tag,
        installer_mask,
        installer_exclude,
    )?
    else {
        return Ok(FallbackDecision::NoneFound);
    };

    Ok(evaluate_fallback_candidate(
        &candidate,
        failed_tag,
        installer_mask,
        app_name,
        installed_version,
    ))
}

/// Выбирает стабильный релиз с максимальной версией из JSON-массива GitHub API
/// (исключая `draft`, `prerelease` и провалившийся тег), содержащий файл установщика под заданную маску.
pub fn find_fallback_release_from_json(
    raw_json: &str,
    failed_tag: &str,
    installer_mask: &str,
    installer_exclude: &[String],
) -> Result<Option<GithubFallbackCandidate>, String> {
    let releases: serde_json::Value = serde_json::from_str(raw_json)
        .map_err(|err| format!("Некорректный JSON списка релизов GitHub API: {err}"))?;

    let Some(list) = releases.as_array() else {
        return Err("Ответ GitHub API /releases не является массивом".to_string());
    };

    let mut best: Option<(GithubFallbackCandidate, Option<crate::version::NormalizedVersion>)> =
        None;

    for entry in list {
        if entry.get("draft").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        if entry
            .get("prerelease")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            continue;
        }

        let Some(tag_name) = entry
            .get("tag_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        if is_same_release_tag(tag_name, failed_tag) {
            continue;
        }

        let Some(assets) = entry.get("assets").and_then(|v| v.as_array()) else {
            continue;
        };

        let has_matching_asset = assets.iter().any(|asset| {
            let Some(dl_url) = asset
                .get("browser_download_url")
                .and_then(|v| v.as_str())
                .map(str::trim)
            else {
                return false;
            };
            let Ok(parsed_url) = Url::parse(dl_url) else {
                return false;
            };
            if !is_official_github_url(&parsed_url, false) {
                return false;
            }

            let asset_name = asset
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    parsed_url
                        .path_segments()
                        .and_then(|mut s| s.next_back())
                        .filter(|s| !s.is_empty())
                        .map(percent_decode_str)
                });

            asset_name
                .is_some_and(|name| matches_asset_mask(installer_mask, installer_exclude, &name))
        });

        if has_matching_asset {
            let parsed_ver = normalize_version(tag_name).ok();
            let clean_version = parsed_ver
                .as_ref()
                .map(|v| v.clean.clone())
                .unwrap_or_else(|| tag_name.to_string());
            let candidate = GithubFallbackCandidate {
                tag: tag_name.to_string(),
                clean_version,
            };

            let should_replace = match (&best, &parsed_ver) {
                (None, _) => true,
                (Some((_, Some(best_ver))), Some(cand_ver)) => cand_ver > best_ver,
                (Some((_, None)), Some(_)) => true,
                (Some(_), None) => false,
            };
            if should_replace {
                best = Some((candidate, parsed_ver));
            }
        }
    }

    Ok(best.map(|(candidate, _)| candidate))
}

pub fn is_same_release_tag(a: &str, b: &str) -> bool {
    let decoded_a = percent_decode_str(a.trim());
    let decoded_b = percent_decode_str(b.trim());
    let ca = decoded_a.trim();
    let cb = decoded_b.trim();
    if ca.is_empty() || cb.is_empty() {
        return false;
    }
    if ca.eq_ignore_ascii_case(cb) {
        return true;
    }
    let meta_a = ca.split_once('+').map(|(_, meta)| meta.trim());
    let meta_b = cb.split_once('+').map(|(_, meta)| meta.trim());
    if meta_a.is_some() || meta_b.is_some() {
        if !meta_a.unwrap_or("").eq_ignore_ascii_case(meta_b.unwrap_or("")) {
            return false;
        }
    }
    match (normalize_version(ca), normalize_version(cb)) {
        (Ok(va), Ok(vb)) => va == vb,
        _ => false,
    }
}

/// Проверяет, новее ли найденная предыдущая версия уже установленной в системе.
pub fn evaluate_fallback_candidate(
    candidate: &GithubFallbackCandidate,
    failed_tag: &str,
    installer_mask: &str,
    app_name: &str,
    installed_version: Option<&str>,
) -> FallbackDecision {
    let clean_installed = installed_version
        .map(str::trim)
        .filter(|v| !v.is_empty());

    let Some(installed_raw) = clean_installed else {
        return FallbackDecision::Offer {
            tag: candidate.tag.clone(),
            version: candidate.clean_version.clone(),
            message: format!(
                "В релизе {failed_tag} для «{app_name}» пока нет файла по маске \"{installer_mask}\"."
            ),
        };
    };

    let Ok(installed_norm) = normalize_version(installed_raw) else {
        return FallbackDecision::NotNewer(format!(
            "В релизе {failed_tag} для «{app_name}» файл по маске \"{installer_mask}\" не найден, а установленную версию ({installed_raw}) не удалось сравнить с предыдущим релизом ({}).",
            candidate.clean_version
        ));
    };

    let Ok(candidate_norm) = normalize_version(&candidate.tag) else {
        return FallbackDecision::NoneFound;
    };

    match candidate_norm.cmp(&installed_norm) {
        Ordering::Greater => FallbackDecision::Offer {
            tag: candidate.tag.clone(),
            version: candidate_norm.clean,
            message: format!(
                "В релизе {failed_tag} для «{app_name}» пока нет файла по маске \"{installer_mask}\"."
            ),
        },
        Ordering::Equal => FallbackDecision::NotNewer(format!(
            "В релизе {failed_tag} файл для Windows ещё не опубликован, а предыдущая доступная версия ({}) уже установлена.",
            candidate_norm.clean
        )),
        Ordering::Less => FallbackDecision::NotNewer(format!(
            "В релизе {failed_tag} файл для Windows ещё не опубликован, а предыдущая доступная версия ({}) старее установленной ({}).",
            candidate_norm.clean, installed_norm.clean
        )),
    }
}

/// Загружает текстовый ответ по HTTPS с проверкой редиректов и таймаутом.
pub async fn fetch_text_checked(
    client: &Client,
    url: &str,
    policy: &RedirectPolicy,
    context: &str,
    suggest_vpn_on_timeout: bool,
) -> Result<String, String> {
    let response = send_get_checked(
        client,
        url,
        policy,
        context,
        suggest_vpn_on_timeout,
        Some(METADATA_TIMEOUT),
    )
    .await?;

    read_text_limited(
        response,
        MAX_TEXT_RESPONSE_BYTES,
        METADATA_TIMEOUT,
        context,
        suggest_vpn_on_timeout,
    )
    .await
}

/// Универсальная потоковая загрузка файла в `target_path` с произвольным callback прогресса и отменой.
#[allow(clippy::too_many_arguments)]
pub async fn download_to_path_streaming_callback<F>(
    client: &Client,
    url: &str,
    policy: &RedirectPolicy,
    target_path: PathBuf,
    expected_sha256: Option<&str>,
    suggest_vpn_on_timeout: bool,
    mut cancel_rx: Option<&mut watch::Receiver<bool>>,
    on_progress: F,
) -> Result<TempFileGuard, AssetFetchError>
where
    F: FnMut(u64, Option<u64>, Option<f64>),
{
    if is_cancelled_now(&cancel_rx) {
        return Err(AssetFetchError::Cancelled);
    }

    let guard = TempFileGuard::new(target_path);

    let response = await_cancellable(
        cancel_rx.as_deref_mut(),
        send_get_checked_raw(
            client,
            url,
            policy,
            "при скачивании файла",
            suggest_vpn_on_timeout,
            None,
            &[],
            true,
        ),
    )
    .await
    .map_err(|()| AssetFetchError::Cancelled)?
    .map_err(FetchHttpError::into_asset_fetch_error)?;

    stream_response_to_file_checked(
        response,
        guard,
        expected_sha256,
        suggest_vpn_on_timeout,
        cancel_rx,
        on_progress,
    )
    .await
}

async fn stream_response_to_file_checked<F>(
    mut response: Response,
    guard: TempFileGuard,
    expected_sha256: Option<&str>,
    suggest_vpn_on_timeout: bool,
    mut cancel_rx: Option<&mut watch::Receiver<bool>>,
    mut on_progress: F,
) -> Result<TempFileGuard, AssetFetchError>
where
    F: FnMut(u64, Option<u64>, Option<f64>),
{
    let total_bytes = response.content_length();
    let mut file = tokio::fs::File::create(&guard.path)
        .await
        .map_err(|err| {
            AssetFetchError::Other(format!("Не удалось создать временный файл загрузки: {err}"))
        })?;

    let mut hasher = expected_sha256.map(|_| Sha256::new());
    let mut downloaded_bytes: u64 = 0;
    let mut last_emit = Instant::now();

    let stream_res: Result<(), AssetFetchError> = async {
        loop {
            if is_cancelled_now(&cancel_rx) {
                return Err(AssetFetchError::Cancelled);
            }

            let chunk_step = await_cancellable(
                cancel_rx.as_deref_mut(),
                tokio::time::timeout(CHUNK_READ_TIMEOUT, response.chunk()),
            )
            .await
            .map_err(|()| AssetFetchError::Cancelled)?;

            let chunk_res = chunk_step.map_err(|_| {
                AssetFetchError::Other(timeout_error_message(
                    "во время скачивания файла",
                    suggest_vpn_on_timeout,
                ))
            })?;

            let Some(chunk) = chunk_res.map_err(|err| {
                AssetFetchError::Other(format_reqwest_error(
                    "во время скачивания файла",
                    &err,
                    suggest_vpn_on_timeout,
                ))
            })?
            else {
                break;
            };

            if is_cancelled_now(&cancel_rx) {
                return Err(AssetFetchError::Cancelled);
            }

            if let Some(ref mut digest) = hasher {
                digest.update(&chunk);
            }

            file.write_all(&chunk)
                .await
                .map_err(|err| AssetFetchError::Other(format!("Ошибка записи скачанного файла: {err}")))?;
            downloaded_bytes = downloaded_bytes.saturating_add(chunk.len() as u64);

            if last_emit.elapsed() >= PROGRESS_THROTTLE {
                on_progress(
                    downloaded_bytes,
                    total_bytes,
                    compute_percent(downloaded_bytes, total_bytes),
                );
                last_emit = Instant::now();
            }
        }

        file.flush().await.map_err(|err| {
            AssetFetchError::Other(format!("Не удалось завершить запись скачанного файла: {err}"))
        })?;

        if downloaded_bytes == 0 {
            return Err(AssetFetchError::Other(
                "Сервер вернул пустой файл (0 байт)".to_string(),
            ));
        }

        if let (Some(expected), Some(digest)) = (expected_sha256, hasher) {
            let actual = encode_lower_hex(&digest.finalize());
            if !actual.eq_ignore_ascii_case(expected.trim()) {
                return Err(AssetFetchError::Other(format!(
                    "Контрольная сумма SHA-256 скачанного файла не совпадает с официальной (ожидалось {}, получено {})",
                    expected.trim(),
                    actual
                )));
            }
        }

        Ok(())
    }
    .await;

    if let Err(err) = stream_res {
        // Явно закрываем Win32/OS-дескриптор файла до удаления `.part` / `%TEMP%`.
        let std_file = file.into_std().await;
        drop(std_file);
        guard.cleanup_now();
        return Err(err);
    }

    drop(file.into_std().await);

    on_progress(
        downloaded_bytes,
        total_bytes.or(Some(downloaded_bytes)),
        Some(100.0),
    );

    Ok(guard)
}

/// Строит уникальный путь во временной папке `%TEMP%` для скачивания установщика.
pub fn build_unique_temp_path(app_id: &str, filename: &str) -> PathBuf {
    let safe_id: String = app_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| e == "exe" || e == "msi")
        .unwrap_or_else(|| "exe".to_string());
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = TEMP_FILE_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
    let pid = std::process::id();

    std::env::temp_dir().join(format!("obnovshik-{safe_id}-{pid}-{nonce}-{seq}.{ext}"))
}

pub fn emit_progress(app_handle: &AppHandle, event: InstallProgressEvent) {
    let _ = app_handle.emit("install-progress", event);
}

async fn send_get_checked(
    client: &Client,
    url: &str,
    policy: &RedirectPolicy,
    context: &str,
    suggest_vpn_on_timeout: bool,
    request_timeout: Option<Duration>,
) -> Result<Response, String> {
    send_get_checked_raw(
        client,
        url,
        policy,
        context,
        suggest_vpn_on_timeout,
        request_timeout,
        &[],
        false,
    )
    .await
    .map_err(FetchHttpError::into_message)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_get_checked_raw(
    client: &Client,
    url: &str,
    policy: &RedirectPolicy,
    context: &str,
    suggest_vpn_on_timeout: bool,
    request_timeout: Option<Duration>,
    extra_headers: &[(&str, &str)],
    allow_cdn_redirects: bool,
) -> Result<Response, FetchHttpError> {
    send_get_checked_with_validator(
        client,
        url,
        context,
        suggest_vpn_on_timeout,
        request_timeout,
        extra_headers,
        |parsed, is_initial| {
            validate_url_for_hop_with_cdn(parsed, policy, is_initial, allow_cdn_redirects)
        },
    )
    .await
}

pub(crate) async fn send_get_checked_with_validator<V>(
    client: &Client,
    url: &str,
    context: &str,
    suggest_vpn_on_timeout: bool,
    request_timeout: Option<Duration>,
    extra_headers: &[(&str, &str)],
    mut validate_hop: V,
) -> Result<Response, FetchHttpError>
where
    V: FnMut(&Url, bool) -> Result<(), String>,
{
    let mut current = Url::parse(url)
        .map_err(|err| FetchHttpError::Other(format!("Некорректный URL {context}: {err}")))?;
    validate_hop(&current, true).map_err(FetchHttpError::Other)?;
    let initial_origin = current.origin();
    let mut send_extra_headers = true;

    for _ in 0..=MAX_DOWNLOAD_REDIRECTS {
        let mut builder = client.get(current.clone());
        if send_extra_headers {
            for (name, value) in extra_headers {
                builder = builder.header(*name, *value);
            }
        }
        if let Some(timeout) = request_timeout {
            builder = builder.timeout(timeout);
        }

        let response = builder.send().await.map_err(|err| {
            FetchHttpError::Other(format_reqwest_error(context, &err, suggest_vpn_on_timeout))
        })?;

        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .ok_or_else(|| {
                    FetchHttpError::Other(format!("Сервер не передал заголовок Location {context}"))
                })?
                .to_str()
                .map_err(|_| {
                    FetchHttpError::Other(format!(
                        "Некорректная кодировка заголовка Location {context}"
                    ))
                })?;

            let next = current.join(location.trim()).map_err(|err| {
                FetchHttpError::Other(format!("Некорректный URL перенаправления {context}: {err}"))
            })?;
            validate_hop(&next, false).map_err(FetchHttpError::Other)?;
            if next.origin() != initial_origin {
                send_extra_headers = false;
            }
            current = next;
            continue;
        }

        if !status.is_success() {
            return Err(FetchHttpError::HttpStatus {
                status: status.as_u16(),
                message: format!("Сервер вернул ошибку HTTP {} {context}", status.as_u16()),
            });
        }

        return Ok(response);
    }

    Err(FetchHttpError::Other(format!(
        "Превышено число перенаправлений {context}"
    )))
}

pub fn validate_url_for_hop(
    parsed: &Url,
    policy: &RedirectPolicy,
    is_initial: bool,
) -> Result<(), String> {
    validate_url_for_hop_with_cdn(parsed, policy, is_initial, !is_initial)
}

pub(crate) fn validate_url_for_hop_with_cdn(
    parsed: &Url,
    policy: &RedirectPolicy,
    is_initial: bool,
    allow_github_cdn: bool,
) -> Result<(), String> {
    if parsed.scheme() != "https" {
        return Err(format!("Отклонён незащищённый (не HTTPS) URL: {parsed}"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "Отклонён URL с учётными данными: {parsed}"
        ));
    }
    match policy {
        RedirectPolicy::GithubOnly => {
            if !is_official_github_url(parsed, allow_github_cdn) {
                return Err(format!(
                    "Заблокирован переход не на официальный домен GitHub: {parsed}"
                ));
            }
        }
        RedirectPolicy::AllowedHosts(hosts) => {
            if !is_allowed_https_url(parsed, hosts) {
                return Err(format!(
                    "Заблокирован переход на неразрешённый домен: {parsed}"
                ));
            }
            if is_disallowed_redirect_host(parsed) {
                return Err(format!(
                    "Заблокирован переход на локальный или приватный адрес: {parsed}"
                ));
            }
        }
        RedirectPolicy::MirrorWithVerifiedHash(initial_hosts) => {
            if is_initial && !is_allowed_https_url(parsed, initial_hosts) {
                return Err(format!(
                    "Начальный адрес не входит в allowed_hosts: {parsed}"
                ));
            }
            if is_disallowed_redirect_host(parsed) {
                return Err(format!(
                    "Заблокирован переход на локальный или приватный адрес: {parsed}"
                ));
            }
        }
    }
    Ok(())
}

fn format_reqwest_error(
    context: &str,
    err: &reqwest::Error,
    suggest_vpn_on_timeout: bool,
) -> String {
    if err.is_timeout() {
        return timeout_error_message(context, suggest_vpn_on_timeout);
    }
    if suggest_vpn_on_timeout && err.is_connect() {
        return format!(
            "Не удалось подключиться к серверу {context}: {err}. Возможно, для доступа к этому сайту и скачивания файла требуется VPN."
        );
    }
    format!("Сетевая ошибка {context}: {err}")
}

fn timeout_error_message(context: &str, suggest_vpn_on_timeout: bool) -> String {
    if suggest_vpn_on_timeout {
        format!(
            "Превышено время ожидания ответа от сервера {context}. Возможно, для скачивания с этого сайта требуется VPN."
        )
    } else {
        format!("Превышено время ожидания ответа от сервера {context}.")
    }
}

fn encode_lower_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn compute_percent(downloaded: u64, total: Option<u64>) -> Option<f64> {
    let total = total?;
    if total == 0 {
        return None;
    }
    let pct = (downloaded as f64 / total as f64) * 100.0;
    Some(pct.clamp(0.0, 100.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_tags_from_github_location() -> Result<(), String> {
        let npp = extract_tag_from_location(
            "https://github.com/notepad-plus-plus/notepad-plus-plus/releases/tag/v8.9.9.1",
            "notepad-plus-plus/notepad-plus-plus",
        )?;
        assert_eq!(npp, "v8.9.9.1");

        let obs = extract_tag_from_location(
            "/obsproject/obs-studio/releases/tag/33.0.3/?source=latest",
            "obsproject/obs-studio",
        )?;
        assert_eq!(obs, "33.0.3");
        Ok(())
    }

    #[test]
    fn errors_when_tag_missing() {
        assert!(extract_tag_from_location(
            "https://github.com/owner/repo/releases",
            "owner/repo"
        )
        .is_err());
    }

    #[test]
    fn extracts_installer_url_and_respects_exclusions() -> Result<(), String> {
        let sample_html = r#"
          <a href="/qbittorrent/qBittorrent/releases/download/release-5.3.1/qbittorrent_5.3.1_lt12_x64_setup.exe">lt12</a>
          <a href="https://evil.example.com/qbittorrent/qBittorrent/releases/download/release-5.3.1/qbittorrent_5.3.1_x64_setup.exe">fake</a>
          <a href="/qbittorrent/qBittorrent/releases/download/release-5.3.1/qbittorrent_5.3.1_x64_setup.exe">real</a>
        "#;

        let excludes = vec!["*_lt12*".to_string(), "*.asc".to_string()];
        let (url, file) = extract_installer_url_from_html(
            sample_html,
            "qbittorrent_*_x64_setup.exe",
            &excludes,
            "qBittorrent",
            "release-5.3.1",
        )?;
        assert_eq!(
            url,
            "https://github.com/qbittorrent/qBittorrent/releases/download/release-5.3.1/qbittorrent_5.3.1_x64_setup.exe"
        );
        assert_eq!(file, "qbittorrent_5.3.1_x64_setup.exe");

        let cdn = Url::parse("https://objects.githubusercontent.com/github-production-release-asset/123")
            .map_err(|e| e.to_string())?;
        assert!(is_official_github_url(&cdn, true));
        assert!(!is_official_github_url(&cdn, false));

        let http_gh = Url::parse("http://github.com/a/b").map_err(|e| e.to_string())?;
        assert!(!is_official_github_url(&http_gh, true));

        Ok(())
    }

    #[test]
    fn validates_redirect_policies_and_vpn_timeout_hint() -> Result<(), String> {
        let allowed = vec!["diskanalyzer.com".to_string(), "antibodysoftware-17031.kxcdn.com".to_string()];
        let initial = Url::parse("https://diskanalyzer.com/files/wiztree_4_34_setup.exe")
            .map_err(|e| e.to_string())?;
        let cdn = Url::parse("https://antibodysoftware-17031.kxcdn.com/files/wiztree_4_34_setup.exe")
            .map_err(|e| e.to_string())?;
        let evil = Url::parse("https://evil.example.net/wiztree.exe").map_err(|e| e.to_string())?;

        let policy = RedirectPolicy::AllowedHosts(allowed.clone());
        assert!(validate_url_for_hop(&initial, &policy, true).is_ok());
        assert!(validate_url_for_hop(&cdn, &policy, false).is_ok());
        assert!(validate_url_for_hop(&evil, &policy, false).is_err());

        let msg = timeout_error_message("во время скачивания файла", true);
        assert!(msg.contains("VPN"));
        Ok(())
    }

    #[test]
    fn parses_github_release_notes_json_and_encodes_tags() -> Result<(), String> {
        assert_eq!(encode_url_path_segment("v1.0+build 2"), "v1.0%2Bbuild%202");

        let json = r###"{
            "tag_name": "v2.5.0",
            "html_url": "https://github.com/owner/repo/releases/tag/v2.5.0",
            "body": "## Changes\r\n- Added changelog support\r\n"
        }"###;
        let (tag, body, url) = parse_github_release_notes_json(json, "owner/repo", "", "App")?;
        assert_eq!(tag, "v2.5.0");
        assert!(body.contains("Added changelog support"));
        assert_eq!(url, "https://github.com/owner/repo/releases/tag/v2.5.0");

        let empty_json = r#"{"tag_name": "v1.0", "html_url": "https://evil.example.com/bad", "body": null}"#;
        let (tag2, body2, url2) = parse_github_release_notes_json(empty_json, "owner/repo", "v1.0", "App")?;
        assert_eq!(tag2, "v1.0");
        assert_eq!(body2, "");
        assert_eq!(url2, "https://github.com/owner/repo/releases/tag/v1.0");
        Ok(())
    }

    #[test]
    fn decodes_percent_encoded_asset_filenames_and_picks_highest_fallback_version() -> Result<(), String> {
        assert_eq!(percent_decode_str("My%20App%2B1.0.exe"), "My App+1.0.exe");
        let html = r#"<a href="/owner/repo/releases/download/v1.0/My%20App%2B1.0.exe">dl</a>"#;
        let (dl_url, file_name) =
            extract_installer_url_from_html(html, "My App+*.exe", &[], "My App", "v1.0")?;
        assert_eq!(file_name, "My App+1.0.exe");
        assert!(dl_url.contains("My%20App%2B1.0.exe"));

        // Имитация бэкпорта LTS v1.9.5, опубликованного позже более нового v2.1.0.
        let releases_json = r#"[
          {
            "tag_name": "v1.9.5",
            "draft": false,
            "prerelease": false,
            "assets": [{ "name": "app-1.9.5-x64.exe", "browser_download_url": "https://github.com/o/r/releases/download/v1.9.5/app-1.9.5-x64.exe" }]
          },
          {
            "tag_name": "v2.1.0",
            "draft": false,
            "prerelease": false,
            "assets": [{ "name": "app-2.1.0-x64.exe", "browser_download_url": "https://github.com/o/r/releases/download/v2.1.0/app-2.1.0-x64.exe" }]
          }
        ]"#;
        let best = find_fallback_release_from_json(releases_json, "v2.2.0", "app-*-x64.exe", &[])?
            .expect("should pick highest matching release");
        assert_eq!(best.tag, "v2.1.0");
        assert_eq!(best.clean_version, "2.1.0");
        Ok(())
    }

    #[test]
    fn picks_previous_stable_github_release_and_blocks_downgrade() -> Result<(), String> {
        let releases_json = r#"[
          {
            "tag_name": "v7.5.4",
            "draft": true,
            "prerelease": false,
            "assets": [{ "name": "tsetup-x64.7.5.4.exe", "browser_download_url": "https://github.com/telegramdesktop/tdesktop/releases/download/v7.5.4/tsetup-x64.7.5.4.exe" }]
          },
          {
            "tag_name": "v7.5.3",
            "draft": false,
            "prerelease": false,
            "assets": [{ "name": "Telegram.app.tar.xz", "browser_download_url": "https://github.com/telegramdesktop/tdesktop/releases/download/v7.5.3/Telegram.app.tar.xz" }]
          },
          {
            "tag_name": "v7.5.3-beta",
            "draft": false,
            "prerelease": true,
            "assets": [{ "name": "tsetup-x64.7.5.3-beta.exe", "browser_download_url": "https://github.com/telegramdesktop/tdesktop/releases/download/v7.5.3-beta/tsetup-x64.7.5.3-beta.exe" }]
          },
          {
            "tag_name": "v7.5.2",
            "draft": false,
            "prerelease": false,
            "assets": [
              { "name": "tsetup-x64.7.5.2.exe", "browser_download_url": "https://github.com/telegramdesktop/tdesktop/releases/download/v7.5.2/tsetup-x64.7.5.2.exe" }
            ]
          }
        ]"#;

        let candidate = find_fallback_release_from_json(
            releases_json,
            "v7.5.3",
            "tsetup-x64.*.exe",
            &[],
        )?
        .expect("should pick v7.5.2");
        assert_eq!(candidate.tag, "v7.5.2");
        assert_eq!(candidate.clean_version, "7.5.2");

        // Не установлена -> предлагаем fallback
        let not_installed = evaluate_fallback_candidate(
            &candidate,
            "v7.5.3",
            "tsetup-x64.*.exe",
            "Telegram Desktop",
            None,
        );
        assert!(matches!(
            not_installed,
            FallbackDecision::Offer { ref tag, ref version, .. } if tag == "v7.5.2" && version == "7.5.2"
        ));

        // Установлена 7.5.1 < 7.5.2 -> предлагаем обновление до 7.5.2
        let older_installed = evaluate_fallback_candidate(
            &candidate,
            "v7.5.3",
            "tsetup-x64.*.exe",
            "Telegram Desktop",
            Some("7.5.1"),
        );
        assert!(matches!(
            older_installed,
            FallbackDecision::Offer { ref tag, ref version, .. } if tag == "v7.5.2" && version == "7.5.2"
        ));

        // Установлена уже 7.5.2 -> запрещаем откат, возвращаем объяснение
        let same_installed = evaluate_fallback_candidate(
            &candidate,
            "v7.5.3",
            "tsetup-x64.*.exe",
            "Telegram Desktop",
            Some("7.5.2"),
        );
        assert!(matches!(
            same_installed,
            FallbackDecision::NotNewer(ref msg) if msg.contains("уже установлена") && msg.contains("7.5.2")
        ));

        // Установлена 7.5.3 > 7.5.2 -> запрещаем откат
        let newer_installed = evaluate_fallback_candidate(
            &candidate,
            "v7.5.3",
            "tsetup-x64.*.exe",
            "Telegram Desktop",
            Some("7.5.3"),
        );
        assert!(matches!(
            newer_installed,
            FallbackDecision::NotNewer(ref msg) if msg.contains("старее") && msg.contains("7.5.2")
        ));

        Ok(())
    }

    #[tokio::test]
    async fn cancelling_streaming_download_closes_and_deletes_part_file() -> Result<(), String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;

        let (wrote_first_tx, wrote_first_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut req_buf = [0u8; 1024];
                let _ = socket.read(&mut req_buf).await;
                let header = "HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\nContent-Type: application/octet-stream\r\n\r\n";
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&[0x55u8; 4096]).await;
                let _ = socket.flush().await;
                let _ = wrote_first_tx.send(());
                // Удерживаем соединение открытым дольше обычного, чтобы проверить мгновенную отмену.
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        });

        let registry = DownloadCancelRegistry::new();
        let mut reg = registry.register("test-cancel-app");

        let client = Client::builder()
            .no_proxy()
            .build()
            .map_err(|e| e.to_string())?;
        let response = client
            .get(format!("http://{addr}/payload.bin"))
            .send()
            .await
            .map_err(|e| e.to_string())?;

        let part_path = std::env::temp_dir().join(format!(
            "obnovshik-cancel-test-{}.part",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&part_path);
        let guard = TempFileGuard::new(part_path.clone());

        let cancel_task = tokio::spawn(async move {
            let _ = wrote_first_rx.await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(registry.cancel("test-cancel-app"));
        });

        let res = stream_response_to_file_checked(
            response,
            guard,
            None,
            false,
            Some(&mut reg.rx),
            |_, _, _| {},
        )
        .await;

        assert!(matches!(res, Err(AssetFetchError::Cancelled)));
        assert!(
            !part_path.exists(),
            "temporary .part file must be closed and deleted on cancel: {}",
            part_path.display()
        );

        let _ = cancel_task.await;
        server.abort();
        Ok(())
    }

    #[test]
    fn blocks_ssrf_ips_and_local_hosts_in_mirror_redirects() -> Result<(), String> {
        for raw_ip in [
            "127.0.0.1",
            "127.255.255.254",
            "0.0.0.0",
            "0.10.20.30",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.10",
            "169.254.169.254",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.5",
            "::ffff:169.254.169.254",
            "::ffff:192.168.0.1",
        ] {
            let ip: IpAddr = raw_ip.parse().map_err(|e| format!("{raw_ip}: {e}"))?;
            assert!(
                is_disallowed_redirect_ip(ip),
                "expected IP to be blocked: {raw_ip}"
            );
        }

        for raw_ip in ["8.8.8.8", "172.15.0.1", "172.32.0.1", "1.1.1.1", "2606:4700::1", "::ffff:8.8.8.8"] {
            let ip: IpAddr = raw_ip.parse().map_err(|e| format!("{raw_ip}: {e}"))?;
            assert!(
                !is_disallowed_redirect_ip(ip),
                "expected public IP to be allowed: {raw_ip}"
            );
        }

        let mirror_policy = RedirectPolicy::MirrorWithVerifiedHash(vec!["cdn.example.org".to_string()]);
        for blocked in [
            "https://localhost/file.exe",
            "https://localhost./file.exe",
            "https://sub.localhost/file.exe",
            "https://nas.local/file.exe",
            "https://nas.local./file.exe",
            "https://127.0.0.1/file.exe",
            "https://169.254.169.254/latest/meta-data",
            "https://10.1.2.3/file.exe",
            "https://[::ffff:127.0.0.1]/file.exe",
            "https://[fe80::1]/file.exe",
            "https://[fd00::1]/file.exe",
            "https://user:pass@mirror.example.net/file.exe",
        ] {
            let parsed = Url::parse(blocked).map_err(|e| e.to_string())?;
            assert!(
                validate_url_for_hop(&parsed, &mirror_policy, false).is_err(),
                "expected mirror hop to be rejected: {blocked}"
            );
        }

        let ok_mirror = Url::parse("https://mirror.example.net/file.exe").map_err(|e| e.to_string())?;
        assert!(validate_url_for_hop(&ok_mirror, &mirror_policy, false).is_ok());

        let ok_domain = Url::parse("https://notlocalhost.example.com/file.exe").map_err(|e| e.to_string())?;
        assert!(!is_disallowed_redirect_host(&ok_domain));
        Ok(())
    }

    #[test]
    fn hardens_official_github_url_checks() -> Result<(), String> {
        let obj = Url::parse("https://objects.githubusercontent.com/asset").map_err(|e| e.to_string())?;
        let rel = Url::parse("https://release-assets.githubusercontent.com/asset").map_err(|e| e.to_string())?;
        let ghr = Url::parse("https://github-releases.githubusercontent.com/asset").map_err(|e| e.to_string())?;
        let raw = Url::parse("https://raw.githubusercontent.com/o/r/main/f").map_err(|e| e.to_string())?;
        let evil_sub = Url::parse("https://evil.githubusercontent.com/asset").map_err(|e| e.to_string())?;
        let bad_port = Url::parse("https://github.com:8443/o/r").map_err(|e| e.to_string())?;
        let userinfo = Url::parse("https://user:pass@github.com/o/r").map_err(|e| e.to_string())?;

        for allowed in [&obj, &rel, &ghr] {
            assert!(is_official_github_url(allowed, true));
            assert!(!is_official_github_url(allowed, false));
        }
        assert!(!is_official_github_url(&raw, true));
        assert!(!is_official_github_url(&evil_sub, true));
        assert!(!is_official_github_url(&bad_port, true));
        assert!(!is_official_github_url(&userinfo, true));
        assert!(validate_url_for_hop_with_cdn(&obj, &RedirectPolicy::GithubOnly, false, false).is_err());
        assert!(validate_url_for_hop_with_cdn(&obj, &RedirectPolicy::GithubOnly, false, true).is_ok());
        Ok(())
    }

    #[test]
    fn decodes_tag_without_double_encoding_and_distinguishes_build_metadata() -> Result<(), String> {
        let tag = extract_tag_from_location(
            "https://github.com/owner/repo/releases/tag/v1.0%2Bbuild%201",
            "owner/repo",
        )?;
        assert_eq!(tag, "v1.0+build 1");
        assert_eq!(encode_url_path_segment(&tag), "v1.0%2Bbuild%201");
        assert!(is_same_release_tag("v1.0+build 1", "v1.0%2Bbuild%201"));
        assert!(is_same_release_tag("v1.0+build 1", "v1.0+build 1"));
        assert!(!is_same_release_tag("v1.0+build 1", "v1.0+build 2"));
        assert!(!is_same_release_tag("v1.0+build 1", "v1.0"));
        Ok(())
    }

    #[tokio::test]
    async fn cancel_registry_handles_reregister_and_shutdown_atomically() {
        let registry = DownloadCancelRegistry::new();
        let reg1 = registry.register("same-key");
        let mut reg2 = registry.register("same-key");

        // Повторная регистрация отменяет предыдущую.
        assert!(*reg1.rx.borrow());
        assert!(!*reg2.rx.borrow());

        // Drop старого guard не должен удалять новый CancelEntry.
        drop(reg1);
        assert!(registry.cancel("same-key"));
        assert!(*reg2.rx.borrow_and_update());
        drop(reg2);

        // После shutdown новая регистрация сразу создаётся отменённой.
        registry.shutdown_and_cancel_all(Duration::from_millis(200)).await;
        let after_shutdown = registry.register("late-key");
        assert!(*after_shutdown.rx.borrow());
    }

    #[test]
    fn builds_distinct_temp_paths_on_consecutive_calls() {
        let p1 = build_unique_temp_path("app", "setup.exe");
        let p2 = build_unique_temp_path("app", "setup.exe");
        assert_ne!(p1, p2);
    }

    #[tokio::test]
    async fn rejects_oversized_text_response_and_empty_download() -> Result<(), String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let server = tokio::spawn(async move {
            if let Ok((mut s1, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s1.read(&mut buf).await;
                let body = "x".repeat(256);
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                let _ = s1.write_all(resp.as_bytes()).await;
            }
            if let Ok((mut s2, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s2.read(&mut buf).await;
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                let _ = s2.write_all(resp.as_bytes()).await;
            }
        });

        let client = Client::builder().no_proxy().build().map_err(|e| e.to_string())?;
        let resp1 = client.get(format!("http://{addr}/big")).send().await.map_err(|e| e.to_string())?;
        let too_big = read_text_limited(resp1, 64, Duration::from_secs(5), "test", false).await;
        assert!(too_big.is_err());

        let resp2 = client.get(format!("http://{addr}/empty")).send().await.map_err(|e| e.to_string())?;
        let empty_path = build_unique_temp_path("empty-test", "a.exe");
        let empty_res = stream_response_to_file_checked(
            resp2,
            TempFileGuard::new(empty_path.clone()),
            None,
            false,
            None,
            |_, _, _| {},
        )
        .await;
        assert!(empty_res.is_err());
        assert!(!empty_path.exists());

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn strips_extra_headers_on_cross_origin_redirect() -> Result<(), String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let l1 = TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
        let l2 = TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
        let addr1 = l1.local_addr().map_err(|e| e.to_string())?;
        let addr2 = l2.local_addr().map_err(|e| e.to_string())?;

        let (hdr_tx, hdr_rx) = tokio::sync::oneshot::channel::<String>();
        let server1 = tokio::spawn(async move {
            if let Ok((mut s, _)) = l1.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let resp = format!("HTTP/1.1 302 Found\r\nLocation: http://{addr2}/final\r\nContent-Length: 0\r\n\r\n");
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let server2 = tokio::spawn(async move {
            if let Ok((mut s, _)) = l2.accept().await {
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let _ = hdr_tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
            }
        });

        let client = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .build()
            .map_err(|e| e.to_string())?;
        let resp = send_get_checked_with_validator(
            &client,
            &format!("http://{addr1}/start"),
            "test",
            false,
            Some(Duration::from_secs(5)),
            &[("X-Custom-Secret", "top-secret")],
            |u, _| {
                if u.host_str() == Some("127.0.0.1") {
                    Ok(())
                } else {
                    Err("blocked".to_string())
                }
            },
        )
        .await
        .map_err(|e| e.into_message())?;
        let body = read_text_limited(resp, 64, Duration::from_secs(5), "test", false).await?;
        assert_eq!(body, "ok");
        let received_req = hdr_rx.await.map_err(|e| e.to_string())?.to_ascii_lowercase();
        assert!(!received_req.contains("x-custom-secret"));

        server1.abort();
        server2.abort();
        Ok(())
    }
}
