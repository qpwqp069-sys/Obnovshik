use crate::config::{AppConfig, SourceConfig};
use crate::github::{
    fetch_github_release_notes, fetch_installer_url_checked, fetch_latest_tag, fetch_text_checked,
    percent_decode_str, validate_url_for_hop, AssetFetchError, RedirectPolicy,
};
use regex::Regex;
use reqwest::Client;
use std::sync::OnceLock;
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
    }
}

/// Убирает HTML-комментарии (`<!-- ... -->`), не трогая содержимое fenced-блоков кода
/// (` ``` ` / `~~~`) и инлайн-кода; незакрытый `<!--` оставляется без обрезки хвоста текста.
pub fn strip_html_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    let mut at_line_start = true;
    let mut in_fence: Option<(char, usize)> = None;

    while pos < input.len() {
        let rest = &input[pos..];

        if at_line_start {
            let line_end_rel = rest.find('\n');
            let full_line = match line_end_rel {
                Some(rel) => &rest[..=rel],
                None => rest,
            };
            let line_no_nl = full_line.trim_end_matches('\n').trim_end_matches('\r');
            let trimmed_start = line_no_nl.trim_start();

            if let Some((f_char, f_len)) = in_fence {
                out.push_str(full_line);
                pos += full_line.len();
                let count = trimmed_start.chars().take_while(|&c| c == f_char).count();
                if count >= f_len
                    && trimmed_start
                        .trim_start_matches(f_char)
                        .trim()
                        .is_empty()
                {
                    in_fence = None;
                }
                at_line_start = full_line.ends_with('\n');
                continue;
            } else if let Some((f_char, f_len)) = detect_commonmark_fence(trimmed_start) {
                out.push_str(full_line);
                pos += full_line.len();
                in_fence = Some((f_char, f_len));
                at_line_start = full_line.ends_with('\n');
                continue;
            }
        }

        if rest.starts_with('\\') {
            let mut chars = rest.chars();
            if let Some(slash) = chars.next() {
                out.push(slash);
                pos += slash.len_utf8();
                at_line_start = false;
            }
            if let Some(escaped) = chars.next() {
                out.push(escaped);
                pos += escaped.len_utf8();
                at_line_start = escaped == '\n';
            }
            continue;
        }

        if rest.starts_with('`') {
            let tick_len = rest.bytes().take_while(|&b| b == b'`').count();
            let after_open = &rest[tick_len..];
            if let Some(close_rel) = find_matching_backticks_raw(after_open, tick_len) {
                let total_len = tick_len + close_rel + tick_len;
                let span = &rest[..total_len];
                if !span.contains("\n\n") {
                    out.push_str(span);
                    pos += total_len;
                    at_line_start = span.ends_with('\n');
                    continue;
                }
            }
            out.push_str(&rest[..tick_len]);
            pos += tick_len;
            at_line_start = false;
            continue;
        }

        if rest.starts_with("<!--") {
            let after_open = &rest[4..];
            if let Some(end_rel) = after_open.find("-->") {
                pos += 4 + end_rel + 3;
                at_line_start = pos > 0 && input.as_bytes()[pos - 1] == b'\n';
                continue;
            }
            out.push_str(rest);
            break;
        }

        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            pos += ch.len_utf8();
            at_line_start = ch == '\n';
        } else {
            break;
        }
    }

    out
}

fn detect_commonmark_fence(trimmed_start: &str) -> Option<(char, usize)> {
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

fn find_matching_backticks_raw(text: &str, tick_len: usize) -> Option<usize> {
    let mut pos = 0usize;
    while pos < text.len() {
        let rest = &text[pos..];
        if rest.starts_with('`') {
            let run = rest.bytes().take_while(|&b| b == b'`').count();
            if run == tick_len {
                return Some(pos);
            }
            pos += run;
            continue;
        }
        if let Some(ch) = rest.chars().next() {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }
    None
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
    let target = target_version.trim();
    let header_idx = if target.is_empty() {
        lines
            .iter()
            .position(|line| extract_everything_header_version(line).is_some())
    } else {
        lines.iter().position(|line| {
            extract_everything_header_version(line)
                .is_some_and(|ver| ver.eq_ignore_ascii_case(target))
        })
    };

    let Some(start) = header_idx else {
        return String::new();
    };

    let header = lines[start].trim();
    let mut items = Vec::new();

    for line in &lines[start + 1..] {
        if extract_everything_header_version(line).is_some() {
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

fn extract_everything_header_version(line: &str) -> Option<&str> {
    if line.is_empty() || line.starts_with([' ', '\t']) {
        return None;
    }
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE
        .get_or_init(|| {
            Regex::new(
                r"(?i)^(?:(?:[A-Za-z]+,\s+)?\d{1,2}\s+[A-Za-z]+\s+\d{4}:\s+)?Version\s+([0-9]+(?:\.[0-9]+)+[A-Za-z0-9._-]*)(?:$|\s|:)",
            )
            .ok()
        })
        .as_ref()?;
    re.captures(line)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str())
}

fn parse_vlc_status_notes(feed_body: &str, version: &str) -> String {
    let non_empty: Vec<&str> = feed_body
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let Some(paragraphs) = non_empty.get(2..) else {
        return String::new();
    };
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

fn find_tag_end_respecting_quotes(after_lt: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (idx, b) in after_lt.bytes().enumerate() {
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'<' => return None,
                b'>' => return Some(idx),
                _ => {}
            },
        }
    }
    None
}

fn parse_tag_name_and_kind(tag_inner: &str) -> (&str, bool, bool) {
    let trimmed = tag_inner.trim();
    let (is_close, rest) = match trimmed.strip_prefix('/') {
        Some(r) => (true, r.trim_start()),
        None => (false, trimmed),
    };
    let is_self_closing = !is_close && trimmed.ends_with('/');
    let name_end = rest
        .find(|c: char| c.is_ascii_whitespace() || c == '/')
        .unwrap_or(rest.len());
    (&rest[..name_end], is_close, is_self_closing)
}

fn extract_html_attr(tag_inner: &str, attr_name: &str) -> Option<String> {
    let trimmed = tag_inner.trim();
    let after_slash = trimmed.strip_prefix('/').unwrap_or(trimmed).trim_start();
    let name_end = after_slash
        .find(|c: char| c.is_ascii_whitespace() || c == '/')
        .unwrap_or(after_slash.len());
    let mut rest = &after_slash[name_end..];

    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        if rest.is_empty() {
            return None;
        }
        let attr_end = rest
            .find(|c: char| c.is_ascii_whitespace() || matches!(c, '=' | '/'))
            .unwrap_or(rest.len());
        if attr_end == 0 {
            if let Some(ch) = rest.chars().next() {
                rest = &rest[ch.len_utf8()..];
                continue;
            }
            return None;
        }
        let current_name = &rest[..attr_end];
        rest = rest[attr_end..].trim_start();

        let value = if let Some(after_eq) = rest.strip_prefix('=') {
            let after_eq_ws = after_eq.trim_start();
            if let Some(quoted) = after_eq_ws.strip_prefix('"') {
                let end = quoted.find('"').unwrap_or(quoted.len());
                rest = quoted.get(end + 1..).unwrap_or("");
                &quoted[..end]
            } else if let Some(quoted) = after_eq_ws.strip_prefix('\'') {
                let end = quoted.find('\'').unwrap_or(quoted.len());
                rest = quoted.get(end + 1..).unwrap_or("");
                &quoted[..end]
            } else {
                let end = after_eq_ws
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(after_eq_ws.len());
                rest = &after_eq_ws[end..];
                &after_eq_ws[..end]
            }
        } else {
            ""
        };

        if current_name.eq_ignore_ascii_case(attr_name) {
            return Some(value.to_string());
        }
    }
}

fn find_matching_close_tag(inner_start: &str, tag: &str) -> Option<(usize, usize)> {
    let mut pos = 0usize;
    let mut depth = 1usize;

    while let Some(lt_rel) = inner_start[pos..].find('<') {
        let lt = pos + lt_rel;
        let after_lt = &inner_start[lt + 1..];

        if let Some(after_comment) = after_lt.strip_prefix("!--") {
            if let Some(end_rel) = after_comment.find("-->") {
                pos = lt + 1 + 3 + end_rel + 3;
                continue;
            }
            return None;
        }

        let Some(first_byte) = after_lt.as_bytes().first().copied() else {
            return None;
        };
        if !(first_byte.is_ascii_alphabetic() || first_byte == b'/') {
            pos = lt + 1;
            continue;
        }

        let Some(gt_rel) = find_tag_end_respecting_quotes(after_lt) else {
            pos = lt + 1;
            continue;
        };
        let tag_inner = &after_lt[..gt_rel];
        let tag_end = lt + 1 + gt_rel + 1;
        let (name, is_close, is_self_closing) = parse_tag_name_and_kind(tag_inner);

        if name.eq_ignore_ascii_case(tag) {
            if is_close {
                depth -= 1;
                if depth == 0 {
                    return Some((lt, tag_end));
                }
            } else if !is_self_closing {
                depth += 1;
            }
        }

        pos = tag_end;
    }

    None
}

fn find_element_inner_by_class<'a>(html: &'a str, tag: &str, target_class: &str) -> Option<(&'a str, &'a str)> {
    let mut pos = 0usize;
    while let Some(lt_rel) = html[pos..].find('<') {
        let lt = pos + lt_rel;
        let after_lt = &html[lt + 1..];

        if let Some(after_comment) = after_lt.strip_prefix("!--") {
            if let Some(end_rel) = after_comment.find("-->") {
                pos = lt + 1 + 3 + end_rel + 3;
                continue;
            }
            return None;
        }

        let Some(first_byte) = after_lt.as_bytes().first().copied() else {
            return None;
        };
        if !first_byte.is_ascii_alphabetic() {
            pos = lt + 1;
            continue;
        }

        let Some(gt_rel) = find_tag_end_respecting_quotes(after_lt) else {
            pos = lt + 1;
            continue;
        };
        let tag_inner = &after_lt[..gt_rel];
        let tag_end = lt + 1 + gt_rel + 1;
        let (name, is_close, is_self_closing) = parse_tag_name_and_kind(tag_inner);

        if !is_close && !is_self_closing && name.eq_ignore_ascii_case(tag) {
            let has_class = extract_html_attr(tag_inner, "class")
                .is_some_and(|val| val.split_ascii_whitespace().any(|tok| tok == target_class));
            if has_class {
                let inner_start = &html[tag_end..];
                let (close_start, close_end) = find_matching_close_tag(inner_start, tag)?;
                return Some((&inner_start[..close_start], &inner_start[close_end..]));
            }
        }

        pos = tag_end;
    }

    None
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
    let mut pos = 0usize;
    while let Some(lt_rel) = ul_body[pos..].find('<') {
        let lt = pos + lt_rel;
        let after_lt = &ul_body[lt + 1..];

        if let Some(after_comment) = after_lt.strip_prefix("!--") {
            if let Some(end_rel) = after_comment.find("-->") {
                pos = lt + 1 + 3 + end_rel + 3;
                continue;
            }
            break;
        }

        let Some(first_byte) = after_lt.as_bytes().first().copied() else {
            break;
        };
        if !first_byte.is_ascii_alphabetic() {
            pos = lt + 1;
            continue;
        }

        let Some(gt_rel) = find_tag_end_respecting_quotes(after_lt) else {
            pos = lt + 1;
            continue;
        };
        let tag_inner = &after_lt[..gt_rel];
        let tag_end = lt + 1 + gt_rel + 1;
        let (name, is_close, is_self_closing) = parse_tag_name_and_kind(tag_inner);

        if is_close || is_self_closing || !name.eq_ignore_ascii_case("li") {
            pos = tag_end;
            continue;
        }

        let li_content_start = &ul_body[tag_end..];
        let Some((close_start, close_end)) = find_matching_close_tag(li_content_start, "li") else {
            break;
        };
        let li_raw = &li_content_start[..close_start];
        pos = tag_end + close_end;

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
        if let Some(after_comment) = after_lt.strip_prefix("!--") {
            if let Some(end_rel) = after_comment.find("-->") {
                rest = &after_comment[end_rel + 3..];
                continue;
            }
            let literal = decode_basic_html_entities(&rest[lt..]);
            if open_anchor_href.is_some() {
                anchor_label.push_str(&literal);
            } else {
                out.push_str(&literal);
            }
            rest = "";
            break;
        }

        let looks_like_tag_start = after_lt
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'/' | b'!'));
        if !looks_like_tag_start {
            if open_anchor_href.is_some() {
                anchor_label.push('<');
            } else {
                out.push('<');
            }
            rest = after_lt;
            continue;
        }

        let Some(gt) = find_tag_end_respecting_quotes(after_lt) else {
            if open_anchor_href.is_some() {
                anchor_label.push('<');
            } else {
                out.push('<');
            }
            rest = after_lt;
            continue;
        };
        let tag_inner = after_lt[..gt].trim();
        rest = &after_lt[gt + 1..];

        let (raw_tag_name, is_close, _) = parse_tag_name_and_kind(tag_inner);
        let tag_name = raw_tag_name.to_ascii_lowercase();

        if is_close && tag_name == "a" {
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
            if !is_close && tag_name == "br" {
                anchor_label.push(' ');
            }
            continue;
        }

        match (is_close, tag_name.as_str()) {
            (_, "b" | "strong") => out.push_str("**"),
            (_, "code") => out.push('`'),
            (false, "br") => out.push('\n'),
            (false, "a") => {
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
    extract_html_attr(tag_inner, "href")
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
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while pos < input.len() {
        let rest = &input[pos..];
        if let Some(amp_rel) = rest.find('&') {
            out.push_str(&rest[..amp_rel]);
            let after_amp = &rest[amp_rel..];
            if let Some(semi_rel) = after_amp.find(';') {
                if semi_rel <= 10 {
                    let entity = &after_amp[..=semi_rel];
                    let decoded = match entity {
                        "&amp;" => Some("&"),
                        "&lt;" => Some("<"),
                        "&gt;" => Some(">"),
                        "&quot;" => Some("\""),
                        "&#39;" | "&apos;" => Some("'"),
                        "&nbsp;" => Some(" "),
                        _ => None,
                    };
                    if let Some(rep) = decoded {
                        out.push_str(rep);
                        pos += amp_rel + semi_rel + 1;
                        continue;
                    }
                }
            }
            out.push('&');
            pos += amp_rel + 1;
        } else {
            out.push_str(rest);
            break;
        }
    }
    out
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
        let hash = parse_sha256_for_file(&sha_body, sha256_regex, Some(&filename), app_name)?;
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
        parsed.set_scheme("https").map_err(|()| {
            format!("Не удалось перевести ссылку загрузки на HTTPS для «{app_name}»: {parsed}")
        })?;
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
        .map(percent_decode_str)
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

#[cfg(test)]
pub fn parse_sha256_from_text(
    text: &str,
    custom_regex: Option<&str>,
    app_name: &str,
) -> Result<String, String> {
    parse_sha256_for_file(text, custom_regex, None, app_name)
}

pub(crate) fn parse_sha256_for_file(
    text: &str,
    custom_regex: Option<&str>,
    expected_filename: Option<&str>,
    app_name: &str,
) -> Result<String, String> {
    let custom = custom_regex.map(str::trim).filter(|s| !s.is_empty());
    if let Some(pattern) = custom {
        let re = Regex::new(pattern).map_err(|err| {
            format!("Некорректный sha256_regex для «{app_name}»: {err}")
        })?;
        let captures = re.captures(text).ok_or_else(|| {
            format!("В ответе сервера не найден корректный SHA-256 хэш для «{app_name}»")
        })?;
        return captures
            .get(1)
            .or_else(|| captures.get(0))
            .map(|m| m.as_str().trim().to_ascii_lowercase())
            .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(|| format!("Некорректный формат SHA-256 хэша для «{app_name}»"));
    }

    static DEFAULT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = DEFAULT_RE
        .get_or_init(|| Regex::new(DEFAULT_SHA256_REGEX).ok())
        .as_ref()
        .ok_or_else(|| "Не удалось инициализировать шаблон SHA-256".to_string())?;

    let mut entries: Vec<(String, Option<String>)> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(caps) = re.captures(trimmed) else {
            continue;
        };
        let Some(m) = caps.get(1) else {
            continue;
        };
        let hex = m.as_str().to_ascii_lowercase();
        let after_hex = trimmed[m.end()..]
            .trim()
            .trim_start_matches(['*', ':'])
            .trim();
        let file_token = if after_hex.is_empty() {
            None
        } else {
            let basename = after_hex
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(after_hex)
                .trim();
            (!basename.is_empty()).then(|| basename.to_string())
        };
        entries.push((hex, file_token));
    }

    if entries.is_empty() {
        return Err(format!(
            "В ответе сервера не найден корректный SHA-256 хэш для «{app_name}»"
        ));
    }

    if let Some(target_file) = expected_filename.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((hex, _)) = entries.iter().find(|(_, file_opt)| {
            file_opt
                .as_deref()
                .is_some_and(|f| f.eq_ignore_ascii_case(target_file))
        }) {
            return Ok(hex.clone());
        }

        if entries.len() == 1 && entries[0].1.is_none() {
            return Ok(entries[0].0.clone());
        }

        return Err(format!(
            "В файле контрольных сумм SHA-256 для «{app_name}» не найдена запись для {target_file}"
        ));
    }

    let first_hex = &entries[0].0;
    if entries.iter().all(|(hex, _)| hex == first_hex) {
        return Ok(first_hex.clone());
    }

    Err(format!(
        "В ответе сервера найдено несколько разных SHA-256 хэшей для «{app_name}»"
    ))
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

    #[test]
    fn strips_html_comments_safely_around_code_and_unclosed_markers() {
        let src = concat!(
            "Intro <!-- remove --> end\n",
            "```html\n<!-- keep in fence -->\n```\n",
            "~~~\n<!-- keep in tilde -->\n~~~\n",
            "Inline `<!-- keep in code -->` and ```foo``` <!-- remove after inline -->\n\n",
            "Escaped \\`<!-- remove escaped -->`\n\n",
            "Double \\\\`<!-- keep after escaped slash -->`\n\n",
            "Tail <!-- unclosed stays"
        );
        let cleaned = strip_html_comments(src);
        assert!(cleaned.contains("Intro  end"));
        assert!(cleaned.contains("<!-- keep in fence -->"));
        assert!(cleaned.contains("<!-- keep in tilde -->"));
        assert!(cleaned.contains("`<!-- keep in code -->`"));
        assert!(!cleaned.contains("remove after inline"));
        assert!(!cleaned.contains("remove escaped"));
        assert!(cleaned.contains("`<!-- keep after escaped slash -->`"));
        assert!(cleaned.ends_with("Tail <!-- unclosed stays"));
    }

    #[test]
    fn everything_parser_checks_exact_version_boundary_and_strict_headers() {
        let feed = concat!(
            "Friday, 23 January 2026: Version 1.4.1.1032\n",
            "\tnewer release fix.\n\n",
            "Thursday, 15 January 2026: Version 1.4.1.103\n",
            "\texact target fix.\n",
            "Updated Version display wording.\n",
            "\tsecond item after non-header line.\n\n",
            "Wednesday, 14 January 2026: Version 1.4.1.102\n",
            "\told item.\n"
        );
        let (md, _) = extract_external_feed_release_notes(
            "everything",
            "https://www.voidtools.com/Changes.txt",
            feed,
            "1.4.1.103",
            "https://www.voidtools.com/",
        );
        assert!(md.contains("### Thursday, 15 January 2026: Version 1.4.1.103"));
        assert!(md.contains("- exact target fix."));
        assert!(md.contains("- Updated Version display wording."));
        assert!(md.contains("- second item after non-header line."));
        assert!(!md.contains("newer release fix."));
        assert!(!md.contains("old item."));

        let (missing_md, _) = extract_external_feed_release_notes(
            "everything",
            "https://www.voidtools.com/Changes.txt",
            "Friday, 23 January 2026: Version 1.4.1.1032\n\tonly newer\n",
            "1.4.1.103",
            "https://www.voidtools.com/",
        );
        assert!(missing_md.is_empty());
    }

    #[test]
    fn wiztree_parser_handles_class_tokens_nesting_attrs_entities_and_lone_lt() {
        let html = r#"
          <h4 class="log-windows-old">Wrong Old</h4>
          <h4 data-class="log-windows">Wrong Attr</h4>
          <h4 class="not-log-windows">Wrong Prefix</h4>
          <h4 class="header log-windows">WizTree 4.40</h4>
          <ul class="log-windows">
            <link rel="stylesheet" href="ignore.css">
            <listing>ignored</listing>
            <LI>Nested <ul><li>sub item</li></ul> and &amp;lt;tag&amp;gt; for values &lt; 10</LI>
            <li><a data-href="https://evil.example/bad" href = 'https://diskanalyzer.com/info?a=1>2'>info</a> <a href=https://diskanalyzer.com/raw/path>raw</a> and a < b and <unclosed</li>
          </ul>
        "#;
        let (md, _) = extract_external_feed_release_notes(
            "wiztree",
            "https://diskanalyzer.com/download",
            html,
            "4.40",
            "https://diskanalyzer.com/",
        );
        assert!(md.contains("### WizTree 4.40"));
        assert!(!md.contains("Wrong Old"));
        assert!(!md.contains("Wrong Attr"));
        assert!(!md.contains("Wrong Prefix"));
        assert!(!md.contains("ignore.css"));
        assert!(md.contains("sub item"));
        assert!(md.contains("&lt;tag&gt;"));
        assert!(md.contains("values < 10"));
        assert!(md.contains("[info](https://diskanalyzer.com/info?a=1%3E2)"));
        assert!(md.contains("[raw](https://diskanalyzer.com/raw/path)"));
        assert!(!md.contains("evil.example"));
        assert!(md.contains("a < b"));
        assert!(md.contains("<unclosed"));
    }

    #[test]
    fn decodes_filename_and_matches_sha256_by_filename_and_vlc_blank_lines() -> Result<(), String> {
        let url = Url::parse("https://example.com/files/My%20App%2B1.0.exe").map_err(|e| e.to_string())?;
        assert_eq!(extract_filename_from_url(&url).as_deref(), Some("My App+1.0.exe"));

        let multi_sha = concat!(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  app-x86.exe\n",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb *app-x64.exe\n"
        );
        assert_eq!(
            parse_sha256_for_file(multi_sha, None, Some("app-x64.exe"), "App")?,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        );
        assert!(parse_sha256_for_file(multi_sha, None, Some("missing.exe"), "App").is_err());
        assert!(parse_sha256_from_text(multi_sha, None, "App").is_err());

        let single_raw = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc\n";
        assert_eq!(
            parse_sha256_for_file(single_raw, None, Some("anything.exe"), "App")?,
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
        );

        let vlc_with_blanks = "\n3.0.25\n\nhttp://get.videolan.org/vlc/3.0.25/win64/vlc-3.0.25-win64.exe\n\nSecurity fix.\n";
        let (vlc_md, _) = extract_external_feed_release_notes(
            "vlc",
            "https://update.videolan.org/vlc/status-win-x64",
            vlc_with_blanks,
            "3.0.25",
            "https://www.videolan.org/vlc/",
        );
        assert!(vlc_md.contains("### VLC 3.0.25"));
        assert!(vlc_md.contains("Security fix."));
        assert!(!vlc_md.contains("vlc-3.0.25-win64.exe"));
        assert!(parse_vlc_status_notes("3.0.25\n", "3.0.25").is_empty());
        Ok(())
    }
}
