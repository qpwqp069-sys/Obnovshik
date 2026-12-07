use crate::config::{is_allowed_https_url, matches_asset_mask};
use reqwest::header::LOCATION;
use reqwest::redirect::Policy;
use reqwest::{Client, Response};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;
use url::Url;

const MAX_REPO_REDIRECTS: usize = 2;
const MAX_DOWNLOAD_REDIRECTS: usize = 6;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const METADATA_TIMEOUT: Duration = Duration::from_secs(20);
const CHUNK_READ_TIMEOUT: Duration = Duration::from_secs(20);
const PROGRESS_THROTTLE: Duration = Duration::from_millis(100);

/// Этап установки/обновления/скачивания для событий прогресса на фронтенд.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallStage {
    Downloading,
    Installing,
    Uninstalling,
    Completed,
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

/// Проверяет, что URL использует HTTPS и ведет на официальный домен GitHub.
pub fn is_official_github_url(parsed: &Url, allow_cdn: bool) -> bool {
    if parsed.scheme() != "https" {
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
        && (host_lower == "githubusercontent.com" || host_lower.ends_with(".githubusercontent.com"))
    {
        return true;
    }
    false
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
            .map_err(|_| format!("Некорректная кодировка заголовка Location для {repo}"))?;

        if location.contains("/releases/tag/") {
            return extract_tag_from_location(location, repo);
        }

        if location.ends_with("/releases/latest") {
            let next_url = if location.starts_with("https://") {
                location.to_string()
            } else if location.starts_with('/') {
                format!("https://github.com{location}")
            } else {
                return Err(format!(
                    "Неподдерживаемый адрес перенаправления для {repo}: {location}"
                ));
            };
            let parsed = Url::parse(&next_url).map_err(|err| {
                format!("Некорректный URL перенаправления для {repo}: {err}")
            })?;
            if !is_official_github_url(&parsed, false) {
                return Err(format!(
                    "Перенаправление для {repo} ведет на сторонний домен: {next_url}"
                ));
            }
            url = next_url;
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

/// Извлекает тег релиза из URL вида `https://github.com/{owner}/{repo}/releases/tag/{tag}`.
pub fn extract_tag_from_location(location: &str, repo: &str) -> Result<String, String> {
    let (_, raw_tail) = location.split_once("/releases/tag/").ok_or_else(|| {
        format!("Не удалось извлечь тег релиза из Location для {repo}: {location}")
    })?;

    let clean_tag = raw_tail
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
        .trim();

    if clean_tag.is_empty() {
        return Err(format!("Пустой тег релиза в заголовке Location для {repo}"));
    }

    Ok(clean_tag.to_string())
}

/// Загружает `releases/expanded_assets/{tag}`, находит файл по `installer_mask` и `installer_exclude`
/// и проверяет, что URL ведет на `https://github.com`.
pub async fn fetch_installer_url(
    client: &Client,
    repo: &str,
    tag: &str,
    installer_mask: &str,
    installer_exclude: &[String],
    app_name: &str,
) -> Result<(String, String), String> {
    let assets_url = format!("https://github.com/{repo}/releases/expanded_assets/{tag}");
    let response = send_get_checked(
        client,
        &assets_url,
        &RedirectPolicy::GithubOnly,
        &format!("при получении списка файлов релиза {tag} ({repo})"),
        false,
        Some(METADATA_TIMEOUT),
    )
    .await?;

    let html = tokio::time::timeout(METADATA_TIMEOUT, response.text())
        .await
        .map_err(|_| {
            format!("Превышено время чтения списка файлов релиза {tag} для «{app_name}»")
        })?
        .map_err(|err| format!("Не удалось прочитать список файлов релиза {tag}: {err}"))?;

    extract_installer_url_from_html(&html, installer_mask, installer_exclude, app_name, tag)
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

        let Some(filename) = parsed
            .path_segments()
            .and_then(|mut segments| segments.next_back())
            .filter(|name| !name.is_empty())
        else {
            continue;
        };

        if matches_asset_mask(installer_mask, installer_exclude, filename) {
            return Ok((parsed.to_string(), filename.to_string()));
        }
    }

    Err(format!(
        "В релизе {tag} для «{app_name}» не найден файл по маске \"{installer_mask}\""
    ))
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

    tokio::time::timeout(METADATA_TIMEOUT, response.text())
        .await
        .map_err(|_| timeout_error_message(context, suggest_vpn_on_timeout))?
        .map_err(|err| format_reqwest_error(context, &err, suggest_vpn_on_timeout))
}

/// Скачивает файл потоково по указанному пути `target_path` с проверкой редиректов,
/// таймаутом каждого чанка 20 с, необязательной проверкой SHA-256 и троттлингом прогресса 100 мс.
pub async fn download_to_path_streaming(
    client: &Client,
    url: &str,
    policy: &RedirectPolicy,
    target_path: PathBuf,
    app_id: &str,
    expected_sha256: Option<&str>,
    suggest_vpn_on_timeout: bool,
    app_handle: &AppHandle,
) -> Result<TempFileGuard, String> {
    let guard = TempFileGuard::new(target_path);

    emit_progress(
        app_handle,
        InstallProgressEvent {
            app_id: app_id.to_string(),
            stage: InstallStage::Downloading,
            downloaded_bytes: 0,
            total_bytes: None,
            percent: Some(0.0),
            message: None,
        },
    );

    let mut response = send_get_checked(
        client,
        url,
        policy,
        "при скачивании файла",
        suggest_vpn_on_timeout,
        None,
    )
    .await?;

    let total_bytes = response.content_length();
    let mut file = tokio::fs::File::create(&guard.path)
        .await
        .map_err(|err| format!("Не удалось создать временный файл загрузки: {err}"))?;

    let mut hasher = expected_sha256.map(|_| Sha256::new());
    let mut downloaded_bytes: u64 = 0;
    let mut last_emit = Instant::now();

    loop {
        let chunk_res = tokio::time::timeout(CHUNK_READ_TIMEOUT, response.chunk())
            .await
            .map_err(|_| {
                timeout_error_message("во время скачивания файла", suggest_vpn_on_timeout)
            })?;

        let Some(chunk) = chunk_res
            .map_err(|err| format_reqwest_error("во время скачивания файла", &err, suggest_vpn_on_timeout))?
        else {
            break;
        };

        if let Some(ref mut digest) = hasher {
            digest.update(&chunk);
        }

        file.write_all(&chunk)
            .await
            .map_err(|err| format!("Ошибка записи скачанного файла: {err}"))?;
        downloaded_bytes = downloaded_bytes.saturating_add(chunk.len() as u64);

        if last_emit.elapsed() >= PROGRESS_THROTTLE {
            emit_progress(
                app_handle,
                InstallProgressEvent {
                    app_id: app_id.to_string(),
                    stage: InstallStage::Downloading,
                    downloaded_bytes,
                    total_bytes,
                    percent: compute_percent(downloaded_bytes, total_bytes),
                    message: None,
                },
            );
            last_emit = Instant::now();
        }
    }

    file.flush()
        .await
        .map_err(|err| format!("Не удалось завершить запись скачанного файла: {err}"))?;

    if let (Some(expected), Some(digest)) = (expected_sha256, hasher) {
        let actual = encode_lower_hex(&digest.finalize());
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            return Err(format!(
                "Контрольная сумма SHA-256 скачанного файла не совпадает с официальной (ожидалось {}, получено {})",
                expected.trim(),
                actual
            ));
        }
    }

    emit_progress(
        app_handle,
        InstallProgressEvent {
            app_id: app_id.to_string(),
            stage: InstallStage::Downloading,
            downloaded_bytes,
            total_bytes: total_bytes.or(Some(downloaded_bytes)),
            percent: Some(100.0),
            message: None,
        },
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
    let pid = std::process::id();

    std::env::temp_dir().join(format!("obnovshik-{safe_id}-{pid}-{nonce}.{ext}"))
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
    let mut current = Url::parse(url)
        .map_err(|err| format!("Некорректный URL {context}: {err}"))?;
    validate_url_for_hop(&current, policy, true)?;

    for _ in 0..=MAX_DOWNLOAD_REDIRECTS {
        let mut builder = client.get(current.clone());
        if let Some(timeout) = request_timeout {
            builder = builder.timeout(timeout);
        }

        let response = builder
            .send()
            .await
            .map_err(|err| format_reqwest_error(context, &err, suggest_vpn_on_timeout))?;

        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .ok_or_else(|| format!("Сервер не передал заголовок Location {context}"))?
                .to_str()
                .map_err(|_| format!("Некорректная кодировка заголовка Location {context}"))?;

            let next = current
                .join(location.trim())
                .map_err(|err| format!("Некорректный URL перенаправления {context}: {err}"))?;
            validate_url_for_hop(&next, policy, false)?;
            current = next;
            continue;
        }

        if !status.is_success() {
            return Err(format!(
                "Сервер вернул ошибку HTTP {} {context}",
                status.as_u16()
            ));
        }

        return Ok(response);
    }

    Err(format!("Превышено число перенаправлений {context}"))
}

pub fn validate_url_for_hop(
    parsed: &Url,
    policy: &RedirectPolicy,
    is_initial: bool,
) -> Result<(), String> {
    if parsed.scheme() != "https" {
        return Err(format!("Отклонён незащищённый (не HTTPS) URL: {parsed}"));
    }
    match policy {
        RedirectPolicy::GithubOnly => {
            if !is_official_github_url(parsed, !is_initial) {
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
        }
        RedirectPolicy::MirrorWithVerifiedHash(initial_hosts) => {
            if is_initial && !is_allowed_https_url(parsed, initial_hosts) {
                return Err(format!(
                    "Начальный адрес не входит в allowed_hosts: {parsed}"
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
}
