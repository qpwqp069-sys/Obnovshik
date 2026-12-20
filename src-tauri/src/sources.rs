use crate::config::{AppConfig, SourceConfig};
use crate::github::{
    fetch_github_release_notes, fetch_installer_url_checked, fetch_latest_tag, fetch_text_checked,
    validate_url_for_hop, AssetFetchError, RedirectPolicy,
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
    pub is_github: bool,
}

/// Ошибка определения цели скачивания (отличает отсутствие ассета в GitHub-релизе от прочих сбоев).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveDownloadError {
    GithubAssetMissing { failed_tag: String, message: String },
    Other(String),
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

/// Описание изменений (Release Notes) для новой версии приложения.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct ReleaseNotesResult {
    pub app_id: String,
    pub version: String,
    pub body_markdown: String,
    pub release_url: String,
    pub is_empty: bool,
}

/// Загружает описание релиза (changelog) из источника программы (GitHub API или официальный фид).
/// Второй элемент кортежа равен `false`, если запрошенный GitHub-тег вернул 404 и вместо него
/// загружен `/releases/latest` (нельзя кэшировать под ключом отсутствующего тега).
pub async fn fetch_release_notes(
    _head_client: &Client,
    download_client: &Client,
    app: &AppConfig,
    known_tag: Option<String>,
    known_version: Option<String>,
) -> Result<(ReleaseNotesResult, bool), String> {
    let clean_known_ver = known_version
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());

    match app.resolved_source()? {
        SourceConfig::Github { repo, .. } => {
            let (resolved_tag, raw_body, release_url, matches_requested) =
                fetch_github_release_notes(
                    download_client,
                    &repo,
                    known_tag.as_deref(),
                    &app.name,
                )
                .await?;

            let body_markdown = strip_html_comments(&raw_body).trim().to_string();
            let is_empty = body_markdown.is_empty();
            let version = if matches_requested {
                clean_known_ver.or_else(|| {
                    let t = resolved_tag.trim().to_string();
                    if t.is_empty() { None } else { Some(t) }
                })
            } else {
                let t = resolved_tag.trim().to_string();
                if t.is_empty() { clean_known_ver } else { Some(t) }
            }
            .unwrap_or_default();

            Ok((
                ReleaseNotesResult {
                    app_id: app.id.clone(),
                    version,
                    body_markdown,
                    release_url,
                    is_empty,
                },
                matches_requested,
            ))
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
                &format!("при загрузке списка изменений для «{}»", app.name),
                true,
            )
            .await?;

            let version = extract_version_from_text(
                &body,
                &version_regex,
                version_underscore_to_dot,
                &app.name,
            )
            .map(|(_, clean)| clean)
            .ok()
            .or(clean_known_ver)
            .unwrap_or_default();

            let homepage = app.resolve_homepage_url();
            let (body_markdown, release_url) =
                extract_external_feed_release_notes(&app.id, &url, &body, &version, &homepage);
            let clean_body = body_markdown.trim().to_string();

            Ok((
                ReleaseNotesResult {
                    app_id: app.id.clone(),
                    version,
                    is_empty: clean_body.is_empty(),
                    body_markdown: clean_body,
                    release_url,
                },
                true,
            ))
        }
        SourceConfig::HttpRedirect { .. } => Ok((
            ReleaseNotesResult {
                app_id: app.id.clone(),
                version: clean_known_ver.unwrap_or_default(),
                body_markdown: String::new(),
                release_url: app.resolve_homepage_url(),
                is_empty: true,
            },
            true,
        )),
    }
}

/// Убирает HTML-комментарии (`<!-- ... -->`), которые часто добавляют генераторы релизов на GitHub.
pub fn strip_html_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 4..];
        if let Some(end) = after_open.find("-->") {
            rest = &after_open[end + 3..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

pub fn extract_external_feed_release_notes(
    app_id: &str,
    feed_url: &str,
    feed_body: &str,
    version: &str,
    homepage_url: &str,
) -> (String, String) {
    let url_lower = feed_url.to_ascii_lowercase();
    if app_id == "everything" || url_lower.contains("voidtools.com/changes.txt") {
        let notes = parse_everything_changes_txt_notes(feed_body, version);
        let release_url = if feed_url.starts_with("https://") {
            feed_url.to_string()
        } else {
            homepage_url.to_string()
        };
        return (notes, release_url);
    }

    if app_id == "vlc" || url_lower.contains("videolan.org/vlc/status-") {
        let notes = parse_vlc_status_notes(feed_body, version);
        return (notes, homepage_url.to_string());
    }

    if app_id == "wiztree" || url_lower.contains("diskanalyzer.com/download") {
        let notes = parse_wiztree_download_notes(feed_body, feed_url);
        let release_url = if feed_url.starts_with("https://") {
            feed_url.to_string()
        } else {
            homepage_url.to_string()
        };
        return (notes, release_url);
    }

    (String::new(), homepage_url.to_string())
}

fn parse_everything_changes_txt_notes(feed_body: &str, target_version: &str) -> String {
    let lines: Vec<&str> = feed_body.lines().collect();
    let header_idx = lines
        .iter()
        .position(|line| is_everything_version_header(line) && !target_version.is_empty() && line.contains(target_version))
        .or_else(|| lines.iter().position(|line| is_everything_version_header(line)));

    let Some(start) = header_idx else {
        return String::new();
    };

    let header = lines[start].trim();
    let mut items = Vec::new();

    for line in &lines[start + 1..] {
        if is_everything_version_header(line) {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let bullet = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .unwrap_or(trimmed);
        items.push(format!("- {bullet}"));
    }

    if items.is_empty() {
        return String::new();
    }

    format!("### {header}\n\n{}", items.join("\n"))
}

fn is_everything_version_header(line: &str) -> bool {
    !line.is_empty()
        && !line.starts_with([' ', '\t'])
        && line.contains("Version ")
}

fn parse_vlc_status_notes(feed_body: &str, version: &str) -> String {
    let lines: Vec<&str> = feed_body.lines().map(str::trim).collect();
    if lines.len() <= 2 {
        return String::new();
    }

    let paragraphs: Vec<&str> = lines[2..]
        .iter()
        .copied()
        .filter(|line| !line.is_empty())
        .collect();

    if paragraphs.is_empty() {
        return String::new();
    }

    let clean_ver = version.trim();
    if clean_ver.is_empty() {
        paragraphs.join("\n\n")
    } else {
        format!("### VLC {clean_ver}\n\n{}", paragraphs.join("\n\n"))
    }
}

fn find_element_inner_by_class<'a>(html: &'a str, tag: &str, target_class: &str) -> Option<(&'a str, &'a str)> {
    let pattern = format!(
        r#"(?is)<{tag}\b[^>]*\bclass\s*=\s*(?:"[^"]*\b{target_class}\b[^"]*"|'[^']*\b{target_class}\b[^']*'|[^\s>]*\b{target_class}\b[^\s>]*)[^>]*>"#
    );
    let re = Regex::new(&pattern).ok()?;
    let open_match = re.find(html)?;
    let inner_start = &html[open_match.end()..];
    let close_pattern = format!(r"(?i)</{tag}\s*>");
    let close_re = Regex::new(&close_pattern).ok()?;
    let close_match = close_re.find(inner_start)?;
    let inner = &inner_start[..close_match.start()];
    let rest = &inner_start[close_match.end()..];
    Some((inner, rest))
}

fn parse_wiztree_download_notes(html: &str, base_url: &str) -> String {
    let Some((heading_raw, rest_after_h4)) = find_element_inner_by_class(html, "h4", "log-windows")
    else {
        return String::new();
    };
    let heading_text = html_fragment_to_markdown(heading_raw, None)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    let Some((ul_body, _)) = find_element_inner_by_class(rest_after_h4, "ul", "log-windows")
    else {
        return String::new();
    };
    let base = Url::parse(base_url).ok();

    let mut bullets = Vec::new();
    let mut cursor = ul_body;
    while let Some(li_start) = cursor.find("<li") {
        let after_li_tag = &cursor[li_start..];
        let Some(gt_idx) = after_li_tag.find('>') else {
            break;
        };
        let li_content_start = &after_li_tag[gt_idx + 1..];
        let Some(li_end) = li_content_start.find("</li>") else {
            break;
        };
        let li_raw = &li_content_start[..li_end];
        cursor = &li_content_start[li_end + "</li>".len()..];

        let md_item = html_fragment_to_markdown(li_raw, base.as_ref())
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !md_item.is_empty() {
            bullets.push(format!("- {md_item}"));
        }
    }

    if bullets.is_empty() {
        return String::new();
    }

    if heading_text.is_empty() {
        bullets.join("\n")
    } else {
        format!("### {heading_text}\n\n{}", bullets.join("\n"))
    }
}

fn html_fragment_to_markdown(fragment: &str, base_url: Option<&Url>) -> String {
    let mut out = String::with_capacity(fragment.len());
    let mut rest = fragment;
    let mut open_anchor_href: Option<String> = None;
    let mut anchor_label = String::new();

    while let Some(lt) = rest.find('<') {
        let text_chunk = decode_basic_html_entities(&rest[..lt]);
        if open_anchor_href.is_some() {
            anchor_label.push_str(&text_chunk);
        } else {
            out.push_str(&text_chunk);
        }

        let after_lt = &rest[lt + 1..];
        let Some(gt) = after_lt.find('>') else {
            rest = "";
            break;
        };
        let tag_inner = after_lt[..gt].trim();
        rest = &after_lt[gt + 1..];

        let tag_lower = tag_inner.to_ascii_lowercase();
        let tag_name = tag_lower
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_end_matches('/');

        if tag_name == "/a" {
            if let Some(href_opt) = open_anchor_href.take() {
                let label = anchor_label.trim();
                if let Some(clean_https) = resolve_safe_markdown_link(&href_opt, base_url) {
                    if !label.is_empty() {
                        out.push_str(&format!("[{label}]({clean_https})"));
                    }
                } else {
                    out.push_str(label);
                }
                anchor_label.clear();
            }
            continue;
        }

        if open_anchor_href.is_some() {
            if tag_name == "br" {
                anchor_label.push(' ');
            }
            continue;
        }

        match tag_name {
            "b" | "strong" => out.push_str("**"),
            "/b" | "/strong" => out.push_str("**"),
            "code" => out.push('`'),
            "/code" => out.push('`'),
            "br" => out.push('\n'),
            "a" => {
                if let Some(href) = extract_href_attr(tag_inner) {
                    open_anchor_href = Some(href);
                    anchor_label.clear();
                }
            }
            _ => {}
        }
    }

    let tail = decode_basic_html_entities(rest);
    if open_anchor_href.is_some() {
        anchor_label.push_str(&tail);
        out.push_str(anchor_label.trim());
    } else {
        out.push_str(&tail);
    }

    out
}

fn extract_href_attr(tag_inner: &str) -> Option<String> {
    let lower = tag_inner.to_ascii_lowercase();
    let idx = lower.find("href=")?;
    let after_eq = tag_inner.get(idx + 5..)?.trim_start();
    if let Some(quoted) = after_eq.strip_prefix('"') {
        quoted.split('"').next().map(str::to_string)
    } else if let Some(quoted) = after_eq.strip_prefix('\'') {
        quoted.split('\'').next().map(str::to_string)
    } else {
        after_eq.split_whitespace().next().map(str::to_string)
    }
}

fn resolve_safe_markdown_link(raw_href: &str, base_url: Option<&Url>) -> Option<String> {
    let clean = decode_basic_html_entities(raw_href).trim().to_string();
    if clean.is_empty() {
        return None;
    }
    let parsed = match base_url {
        Some(base) => base.join(&clean).ok()?,
        None => Url::parse(&clean).ok()?,
    };
    if parsed.scheme() == "https" {
        Some(parsed.to_string())
    } else {
        None
    }
}

fn decode_basic_html_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

/// Получает конечную ссылку для скачивания и параметры защиты (SHA-256, redirect policy).
/// При передаче `target_tag` скачивает строго указанный тег без обращения к `/releases/latest`
/// и без возможности запускать fallback-поиск повторно.
pub async fn resolve_download_target(
    head_client: &Client,
    download_client: &Client,
    app: &AppConfig,
    known_tag: Option<String>,
    target_tag: Option<String>,
) -> Result<ResolvedDownload, ResolveDownloadError> {
    let explicit_target = target_tag
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());

    match app
        .resolved_source()
        .map_err(ResolveDownloadError::Other)?
    {
        SourceConfig::Github {
            repo,
            installer_mask,
            installer_exclude,
        } => {
            let allow_fallback = explicit_target.is_none();
            let tag = match explicit_target {
                Some(t) => t,
                None => match known_tag.filter(|t| !t.trim().is_empty()) {
                    Some(t) => t,
                    None => fetch_latest_tag(head_client, &repo)
                        .await
                        .map_err(ResolveDownloadError::Other)?,
                },
            };

            let (url, filename) = fetch_installer_url_checked(
                download_client,
                &repo,
                &tag,
                &installer_mask,
                &installer_exclude,
                &app.name,
            )
            .await
            .map_err(|err| match err {
                AssetFetchError::NotFound(msg) if allow_fallback => {
                    ResolveDownloadError::GithubAssetMissing {
                        failed_tag: tag.clone(),
                        message: msg,
                    }
                }
                other => ResolveDownloadError::Other(other.into_message()),
            })?;

            Ok(ResolvedDownload {
                tag,
                url,
                filename,
                policy: RedirectPolicy::GithubOnly,
                expected_sha256: None,
                suggest_vpn_on_timeout: false,
                is_github: true,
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
            .await
            .map_err(ResolveDownloadError::Other)?;

            let (raw_version, clean_version) = extract_version_from_text(
                &body,
                &version_regex,
                version_underscore_to_dot,
                &app.name,
            )
            .map_err(ResolveDownloadError::Other)?;

            let dl_url = resolve_feed_download_url(
                &url,
                &body,
                download_url_regex.as_deref(),
                download_url_template.as_deref(),
                &clean_version,
                &raw_version,
                force_https,
                &app.name,
            )
            .map_err(ResolveDownloadError::Other)?;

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
            .map_err(ResolveDownloadError::Other)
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
            let location = fetch_redirect_location(head_client, &url, &allowed_hosts, &app.name)
                .await
                .map_err(ResolveDownloadError::Other)?;
            let (raw_version, clean_version) = extract_version_from_text(
                &location,
                &version_regex,
                version_underscore_to_dot,
                &app.name,
            )
            .map_err(ResolveDownloadError::Other)?;

            let tpl = download_url_template
                .as_deref()
                .ok_or_else(|| format!("Отсутствует шаблон скачивания для «{}»", app.name))
                .map_err(ResolveDownloadError::Other)?;
            let raw_dl = apply_version_template(tpl, &clean_version, &raw_version);
            let dl_url = normalize_https_url(None, &raw_dl, force_https, &app.name)
                .map_err(ResolveDownloadError::Other)?;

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
            .map_err(ResolveDownloadError::Other)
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
        is_github: false,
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

    #[test]
    fn extracts_release_notes_from_external_feeds() {
        let ev_changes = "Friday, 23 January 2026: Version 1.4.1.1032\n\tfixed a security issue.\n\timproved speed.\n\nThursday, 22 January 2026: Version 1.4.1.1031\n\told fix\n";
        let (ev_md, ev_url) = extract_external_feed_release_notes(
            "everything",
            "https://www.voidtools.com/Changes.txt",
            ev_changes,
            "1.4.1.1032",
            "https://www.voidtools.com/",
        );
        assert!(ev_md.contains("### Friday, 23 January 2026: Version 1.4.1.1032"));
        assert!(ev_md.contains("- fixed a security issue."));
        assert!(!ev_md.contains("old fix"));
        assert_eq!(ev_url, "https://www.voidtools.com/Changes.txt");

        let vlc_feed = "3.0.24\nhttp://get.videolan.org/vlc/3.0.24/win64/vlc-3.0.24-win64.exe\nVideoLAN presents VLC 3.0.24.\nOver 130 security fixes.\n";
        let (vlc_md, vlc_url) = extract_external_feed_release_notes(
            "vlc",
            "https://update.videolan.org/vlc/status-win-x64",
            vlc_feed,
            "3.0.24",
            "https://www.videolan.org/vlc/",
        );
        assert!(vlc_md.contains("### VLC 3.0.24"));
        assert!(vlc_md.contains("Over 130 security fixes."));
        assert!(!vlc_md.contains("vlc-3.0.24-win64.exe"));
        assert_eq!(vlc_url, "https://www.videolan.org/vlc/");

        let wiz_html = r#"
          <h4 class="log-windows">WizTree 4.34 <span>(17 November 2026)</span></h4>
          <ul class="log-windows">
            <li><b>Faster scanning</b> &amp; export - <a href="whatsnew">details</a></li>
            <li>CSV fix</li>
          </ul>
        "#;
        let (wiz_md, wiz_url) = extract_external_feed_release_notes(
            "wiztree",
            "https://diskanalyzer.com/download",
            wiz_html,
            "4.34",
            "https://diskanalyzer.com/",
        );
        assert!(wiz_md.contains("### WizTree 4.34 (17 November 2026)"));
        assert!(wiz_md.contains("- **Faster scanning** & export - [details](https://diskanalyzer.com/whatsnew)"));
        assert!(wiz_md.contains("- CSV fix"));
        assert_eq!(wiz_url, "https://diskanalyzer.com/download");

        assert_eq!(
            strip_html_comments("<!-- auto notes -->\n  ").trim(),
            ""
        );

        // Устойчивость к порядку атрибутов/классам и отсутствие ложного закрытия ссылки на `</abbr>`.
        let reordered_wiz_html = r#"
          <h4 data-os="win" class='release log-windows active'>WizTree 4.35</h4>
          <ul id="notes" class="changes log-windows">
            <li><a href="https://diskanalyzer.com/faq"><abbr title="New Technology File System">NTFS</abbr> scan</a></li>
          </ul>
        "#;
        let (reordered_md, _) = extract_external_feed_release_notes(
            "wiztree",
            "https://diskanalyzer.com/download",
            reordered_wiz_html,
            "4.35",
            "https://diskanalyzer.com/",
        );
        assert!(reordered_md.contains("### WizTree 4.35"));
        assert!(reordered_md.contains("- [NTFS scan](https://diskanalyzer.com/faq)"));
    }
}
