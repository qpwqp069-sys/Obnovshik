use crate::config::{AppConfig, SourceConfig};
use crate::github::{
    fetch_installer_url, fetch_latest_tag, fetch_text_checked, validate_url_for_hop, RedirectPolicy,
};
use regex::Regex;
use reqwest::header::LOCATION;
use reqwest::Client;
use url::Url;

const DEFAULT_SHA256_REGEX: &str = r"(?i)\b([0-9a-f]{64})\b";

/// Итог проверки последней версии программы (унифицирован для GitHub и внешних источников).
#[derive(Debug, Clone)]
pub struct VersionCheckResult {
    pub raw_tag: String,
    pub clean_version: String,
}

/// Разрешённая цель для скачивания (прямой URL, имя файла, политика редиректов, SHA-256).
#[derive(Debug, Clone)]
pub struct ResolvedDownload {
    pub tag: String,
    pub url: String,
    pub filename: String,
    pub policy: RedirectPolicy,
    pub expected_sha256: Option<String>,
    pub suggest_vpn_on_timeout: bool,
}

/// Проверяет последнюю доступную версию программы из её источника (GitHub или внешний сайт).
pub async fn check_latest_version(
    head_client: &Client,
    download_client: &Client,
    app: &AppConfig,
) -> Result<VersionCheckResult, String> {
    match app.resolved_source()? {
        SourceConfig::Github { repo, .. } => {
            let tag = fetch_latest_tag(head_client, &repo).await?;
            Ok(VersionCheckResult {
                raw_tag: tag.clone(),
                clean_version: tag,
            })
        }
        SourceConfig::TextFeed {
            url,
            version_regex,
            version_underscore_to_dot,
            allowed_hosts,
            ..
        } => {
            let policy = RedirectPolicy::AllowedHosts(allowed_hosts);
            let body = fetch_text_checked(
                download_client,
                &url,
                &policy,
                &format!("при проверке версии «{}»", app.name),
                true,
            )
            .await?;
            let (raw_tag, clean_version) =
                extract_version_from_text(&body, &version_regex, version_underscore_to_dot, &app.name)?;
            Ok(VersionCheckResult {
                raw_tag,
                clean_version,
            })
        }
        SourceConfig::HttpRedirect {
            url,
            version_regex,
            version_underscore_to_dot,
            allowed_hosts,
            ..
        } => {
            let location = fetch_redirect_location(head_client, &url, &allowed_hosts, &app.name).await?;
            let (raw_tag, clean_version) = extract_version_from_text(
                &location,
                &version_regex,
                version_underscore_to_dot,
                &app.name,
            )?;
            Ok(VersionCheckResult {
                raw_tag,
                clean_version,
            })
        }
    }
}

/// Определяет конечную ссылку, имя файла, политику редиректов и ожидаемый SHA-256 для скачивания.
pub async fn resolve_download_target(
    head_client: &Client,
    download_client: &Client,
    app: &AppConfig,
    known_tag: Option<String>,
) -> Result<ResolvedDownload, String> {
    match app.resolved_source()? {
        SourceConfig::Github {
            repo,
            installer_mask,
            installer_exclude,
        } => {
            let tag = match known_tag.filter(|t| !t.trim().is_empty()) {
                Some(t) => t,
                None => fetch_latest_tag(head_client, &repo).await?,
            };
            let (url, filename) = fetch_installer_url(
                download_client,
                &repo,
                &tag,
                &installer_mask,
                &installer_exclude,
                &app.name,
            )
            .await?;

            Ok(ResolvedDownload {
                tag,
                url,
                filename,
                policy: RedirectPolicy::GithubOnly,
                expected_sha256: None,
                suggest_vpn_on_timeout: false,
            })
        }
        SourceConfig::TextFeed {
            url,
            version_regex,
            version_underscore_to_dot,
            download_url_regex,
            download_url_template,
            force_https,
            allow_mirror_redirects,
            sha256_url_template,
            sha256_regex,
            allowed_hosts,
        } => {
            let feed_policy = RedirectPolicy::AllowedHosts(allowed_hosts.clone());
            let body = fetch_text_checked(
                download_client,
                &url,
                &feed_policy,
                &format!("при получении ссылки для «{}»", app.name),
                true,
            )
            .await?;

            let (raw_version, clean_version) = extract_version_from_text(
                &body,
                &version_regex,
                version_underscore_to_dot,
                &app.name,
            )?;

            let dl_url = resolve_feed_download_url(
                &url,
                &body,
                download_url_regex.as_deref(),
                download_url_template.as_deref(),
                &clean_version,
                &raw_version,
                force_https,
                &app.name,
            )?;

            finalize_external_download(
                download_client,
                &app.name,
                clean_version,
                &raw_version,
                dl_url,
                allow_mirror_redirects,
                sha256_url_template.as_deref(),
                sha256_regex.as_deref(),
                allowed_hosts,
            )
            .await
        }
        SourceConfig::HttpRedirect {
            url,
            version_regex,
            version_underscore_to_dot,
            download_url_template,
            force_https,
            allow_mirror_redirects,
            sha256_url_template,
            sha256_regex,
            allowed_hosts,
        } => {
            let location = fetch_redirect_location(head_client, &url, &allowed_hosts, &app.name).await?;
            let (raw_version, clean_version) = extract_version_from_text(
                &location,
                &version_regex,
                version_underscore_to_dot,
                &app.name,
            )?;

            let tpl = download_url_template.as_deref().ok_or_else(|| {
                format!("Отсутствует шаблон скачивания для «{}»", app.name)
            })?;
            let raw_dl = apply_version_template(tpl, &clean_version, &raw_version);
            let dl_url = normalize_https_url(None, &raw_dl, force_https, &app.name)?;

            finalize_external_download(
                download_client,
                &app.name,
                clean_version,
                &raw_version,
                dl_url,
                allow_mirror_redirects,
                sha256_url_template.as_deref(),
                sha256_regex.as_deref(),
                allowed_hosts,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finalize_external_download(
    download_client: &Client,
    app_name: &str,
    clean_version: String,
    raw_version: &str,
    dl_url: Url,
    allow_mirror_redirects: bool,
    sha256_url_template: Option<&str>,
    sha256_regex: Option<&str>,
    allowed_hosts: Vec<String>,
) -> Result<ResolvedDownload, String> {
    let dl_policy = if allow_mirror_redirects {
        RedirectPolicy::MirrorWithVerifiedHash(allowed_hosts.clone())
    } else {
        RedirectPolicy::AllowedHosts(allowed_hosts.clone())
    };
    validate_url_for_hop(&dl_url, &dl_policy, true)?;

    let filename = extract_filename_from_url(&dl_url).ok_or_else(|| {
        format!("Не удалось определить имя файла из ссылки загрузки для «{app_name}»: {dl_url}")
    })?;

    let expected_sha256 = if let Some(sha_tpl) = sha256_url_template.filter(|s| !s.trim().is_empty()) {
        let sha_url = apply_version_template(sha_tpl, &clean_version, raw_version);
        let sha_policy = RedirectPolicy::AllowedHosts(allowed_hosts);
        let sha_body = fetch_text_checked(
            download_client,
            &sha_url,
            &sha_policy,
            &format!("при получении контрольной суммы SHA-256 для «{app_name}»"),
            true,
        )
        .await?;
        let hash = parse_sha256_from_text(&sha_body, sha256_regex, app_name)?;
        Some(hash)
    } else {
        None
    };

    Ok(ResolvedDownload {
        tag: clean_version,
        url: dl_url.to_string(),
        filename,
        policy: dl_policy,
        expected_sha256,
        suggest_vpn_on_timeout: true,
    })
}

async fn fetch_redirect_location(
    head_client: &Client,
    url: &str,
    allowed_hosts: &[String],
    app_name: &str,
) -> Result<String, String> {
    let parsed = Url::parse(url)
        .map_err(|err| format!("Некорректный URL проверки для «{app_name}»: {err}"))?;
    validate_url_for_hop(&parsed, &RedirectPolicy::AllowedHosts(allowed_hosts.to_vec()), true)?;

    let response = head_client.head(parsed).send().await.map_err(|err| {
        if err.is_timeout() || err.is_connect() {
            format!(
                "Превышено время ожидания подключения к серверу для «{app_name}»: {err}. Возможно, для доступа к этому сайту требуется VPN."
            )
        } else {
            format!("Ошибка проверки версии для «{app_name}»: {err}")
        }
    })?;

    if !response.status().is_redirection() {
        return Err(format!(
            "Источник для «{app_name}» не вернул перенаправление (HTTP {})",
            response.status().as_u16()
        ));
    }

    let loc = response
        .headers()
        .get(LOCATION)
        .ok_or_else(|| format!("В ответе для «{app_name}» отсутствует заголовок Location"))?
        .to_str()
        .map_err(|_| format!("Некорректная кодировка заголовка Location для «{app_name}»"))?;

    Ok(loc.to_string())
}

pub fn extract_version_from_text(
    text: &str,
    version_regex: &str,
    underscore_to_dot: bool,
    app_name: &str,
) -> Result<(String, String), String> {
    let re = Regex::new(version_regex.trim()).map_err(|err| {
        format!("Некорректное регулярное выражение версии для «{app_name}»: {err}")
    })?;

    let captures = re.captures(text).ok_or_else(|| {
        format!("Не удалось извлечь актуальную версию со страницы/фида «{app_name}»")
    })?;

    let raw_match = captures
        .get(1)
        .map(|m| m.as_str().trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Пустая версия в ответе источника для «{app_name}»"))?;

    let clean = if underscore_to_dot {
        raw_match.replace('_', ".")
    } else {
        raw_match.to_string()
    };

    Ok((raw_match.to_string(), clean))
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_feed_download_url(
    base_url: &str,
    feed_body: &str,
    download_url_regex: Option<&str>,
    download_url_template: Option<&str>,
    clean_version: &str,
    raw_version: &str,
    force_https: bool,
    app_name: &str,
) -> Result<Url, String> {
    let base = Url::parse(base_url)
        .map_err(|err| format!("Некорректный базовый URL для «{app_name}»: {err}"))?;

    if let Some(dl_re_str) = download_url_regex.map(str::trim).filter(|s| !s.is_empty()) {
        let re = Regex::new(dl_re_str).map_err(|err| {
            format!("Некорректный download_url_regex для «{app_name}»: {err}")
        })?;
        let captures = re.captures(feed_body).ok_or_else(|| {
            format!("На странице «{app_name}» не найдена ссылка на скачивание установщика")
        })?;
        let captured = captures
            .get(1)
            .or_else(|| captures.get(0))
            .map(|m| m.as_str().trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("Пустая ссылка загрузки на странице «{app_name}»"))?;

        let clean_captured = captured.replace("&amp;", "&");
        return normalize_https_url(Some(&base), &clean_captured, force_https, app_name);
    }

    if let Some(tpl) = download_url_template
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let rendered = apply_version_template(tpl, clean_version, raw_version);
        return normalize_https_url(Some(&base), &rendered, force_https, app_name);
    }

    Err(format!(
        "В конфигурации источника «{app_name}» не задан способ формирования ссылки загрузки"
    ))
}

fn normalize_https_url(
    base: Option<&Url>,
    raw_url: &str,
    force_https: bool,
    app_name: &str,
) -> Result<Url, String> {
    let mut parsed = match base {
        Some(base_url) => base_url.join(raw_url),
        None => Url::parse(raw_url),
    }
    .map_err(|err| format!("Некорректная ссылка загрузки для «{app_name}»: {err}"))?;

    if parsed.scheme() == "http" && force_https {
        let _ = parsed.set_scheme("https");
    }

    Ok(parsed)
}

fn apply_version_template(template: &str, clean_version: &str, raw_version: &str) -> String {
    template
        .replace("{version}", clean_version)
        .replace("{raw_version}", raw_version)
}

fn extract_filename_from_url(parsed: &Url) -> Option<String> {
    parsed
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

pub fn parse_sha256_from_text(
    text: &str,
    custom_regex: Option<&str>,
    app_name: &str,
) -> Result<String, String> {
    let pattern = custom_regex
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SHA256_REGEX);

    let re = Regex::new(pattern).map_err(|err| {
        format!("Некорректный sha256_regex для «{app_name}»: {err}")
    })?;
    let captures = re.captures(text).ok_or_else(|| {
        format!("В ответе сервера не найден корректный SHA-256 хэш для «{app_name}»")
    })?;
    let hex = captures
        .get(1)
        .or_else(|| captures.get(0))
        .map(|m| m.as_str().trim().to_ascii_lowercase())
        .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| format!("Некорректный формат SHA-256 хэша для «{app_name}»"))?;

    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_everything_changes_txt_and_builds_setup_url() -> Result<(), String> {
        let sample = "Friday, 23 January 2026: Version 1.4.1.1032\n\tfixed a security issue";
        let (raw, clean) = extract_version_from_text(
            sample,
            r"Version\s+([0-9]+\.[0-9]+\.[0-9]+\.[0-9]+)",
            false,
            "Everything",
        )?;
        assert_eq!(raw, "1.4.1.1032");
        assert_eq!(clean, "1.4.1.1032");

        let dl = resolve_feed_download_url(
            "https://www.voidtools.com/Changes.txt",
            sample,
            None,
            Some("https://www.voidtools.com/Everything-{version}.x64-Setup.exe"),
            &clean,
            &raw,
            false,
            "Everything",
        )?;
        assert_eq!(
            dl.as_str(),
            "https://www.voidtools.com/Everything-1.4.1.1032.x64-Setup.exe"
        );
        Ok(())
    }

    #[test]
    fn parses_vlc_status_feed_and_upgrades_http_to_https() -> Result<(), String> {
        let sample = "3.0.24\nhttp://get.videolan.org/vlc/3.0.24/win64/vlc-3.0.24-win64.exe\nVideoLAN...";
        let (raw, clean) = extract_version_from_text(
            sample,
            r"^([0-9]+\.[0-9]+(?:\.[0-9]+)*)",
            false,
            "VLC media player",
        )?;
        assert_eq!(clean, "3.0.24");

        let dl = resolve_feed_download_url(
            "https://update.videolan.org/vlc/status-win-x64",
            sample,
            Some(r#"(https?://get\.videolan\.org/vlc/[^\s"<>]+-win64\.exe)"#),
            None,
            &clean,
            &raw,
            true,
            "VLC media player",
        )?;
        assert_eq!(
            dl.as_str(),
            "https://get.videolan.org/vlc/3.0.24/win64/vlc-3.0.24-win64.exe"
        );

        let sha_text = "d711e1e1fe52052748c39080c7dce63f6b7e4c315efedf1774a3f1957b782ff3  vlc-3.0.24-win64.exe\n";
        let sha = parse_sha256_from_text(sha_text, None, "VLC media player")?;
        assert_eq!(
            sha,
            "d711e1e1fe52052748c39080c7dce63f6b7e4c315efedf1774a3f1957b782ff3"
        );
        Ok(())
    }

    #[test]
    fn parses_wiztree_download_page_with_underscores() -> Result<(), String> {
        let sample_html = r#"
          <a style="margin-bottom:7px" href="files/wiztree_4_34_setup.exe" class="orange btn">Download</a>
          <a href="files/wiztree_4_34_portable.zip">Portable</a>
        "#;
        let (raw, clean) = extract_version_from_text(
            sample_html,
            r"files/wiztree_([0-9]+_[0-9]+(?:_[0-9]+)?)_setup\.exe",
            true,
            "WizTree",
        )?;
        assert_eq!(raw, "4_34");
        assert_eq!(clean, "4.34");

        let dl = resolve_feed_download_url(
            "https://diskanalyzer.com/download",
            sample_html,
            Some(r#"href="(files/wiztree_[0-9_]+_setup\.exe)""#),
            None,
            &clean,
            &raw,
            false,
            "WizTree",
        )?;
        assert_eq!(dl.as_str(), "https://diskanalyzer.com/files/wiztree_4_34_setup.exe");
        Ok(())
    }
}
