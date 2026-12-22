use crate::config::is_allowed_https_url;
use regex::Regex;
use reqwest::header::{ACCEPT, CONTENT_TYPE, LOCATION};
use reqwest::redirect::Policy;
use reqwest::Client;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::RwLock;
use url::{form_urlencoded, Url};

const TRANSLATE_ENDPOINT_URL: &str =
    "https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl=ru&dt=t";
const TRANSLATE_ALLOWED_HOSTS: &[&str] = &["translate.googleapis.com"];
const TRANSLATE_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const TRANSLATE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TRANSLATE_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_TRANSLATE_REDIRECTS: usize = 2;
const MAX_CHUNK_CHARS: usize = 1500;
const MAX_TOTAL_TRANSLATE_CHARS: usize = 30_000;

/// Кэш переводов Release Notes в памяти на время текущей сессии приложения.
/// Ошибки сети и HTTP 429 в кэш не записываются.
#[derive(Default)]
pub struct TranslationCache {
    entries: RwLock<HashMap<String, String>>,
}

impl TranslationCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn get(&self, key: &str) -> Option<String> {
        let guard = self.entries.read().await;
        guard.get(key).cloned()
    }

    pub async fn insert(&self, key: String, translated: String) {
        let mut guard = self.entries.write().await;
        guard.insert(key, translated);
    }
}

pub fn build_translation_cache_key(app_id: &str, version_key: &str) -> String {
    format!("{}::{}", app_id.trim(), version_key.trim())
}

/// Отдельный HTTP-клиент для Google Translate: без автоматических редиректов,
/// с жёсткой проверкой HTTPS и домена `translate.googleapis.com` на каждом шаге.
pub fn create_translate_client() -> Result<Client, String> {
    Client::builder()
        .redirect(Policy::none())
        .connect_timeout(TRANSLATE_CONNECT_TIMEOUT)
        .timeout(TRANSLATE_REQUEST_TIMEOUT)
        .user_agent(TRANSLATE_USER_AGENT)
        .build()
        .map_err(|err| format!("Не удалось инициализировать HTTP-клиент перевода: {err}"))
}

/// Переводит список изменений через кэш; при ошибке сети/429 не кэширует результат.
pub async fn translate_release_notes_cached(
    client: &Client,
    cache: &TranslationCache,
    app_id: &str,
    version_key: &str,
    text: &str,
) -> Result<String, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("Текст списка изменений пуст".to_string());
    }

    let key = build_translation_cache_key(app_id, version_key);
    if let Some(cached) = cache.get(&key).await {
        return Ok(cached);
    }

    let translated = translate_with_fetcher(trimmed, MAX_CHUNK_CHARS, |chunk| {
        request_google_translate(client, chunk)
    })
    .await?;

    cache.insert(key, translated.clone()).await;
    Ok(translated)
}

/// Общий конвейер перевода: защита Markdown -> разбиение на чанки -> перевод -> восстановление.
async fn translate_with_fetcher<F, Fut>(
    text: &str,
    max_chunk_chars: usize,
    mut translate_chunk: F,
) -> Result<String, String>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    if text.chars().count() > MAX_TOTAL_TRANSLATE_CHARS {
        return Err(
            "Текст списка изменений слишком длинный для автоматического перевода".to_string(),
        );
    }

    let protected = protect_markdown(text);
    let chunks = split_into_chunks(&protected.text, max_chunk_chars);
    let mut output = String::with_capacity(protected.text.len());

    for (chunk_text, separator_after) in chunks {
        if chunk_text.trim().is_empty() {
            output.push_str(&chunk_text);
        } else {
            let translated_chunk = translate_chunk(chunk_text.clone()).await?;
            let normalized_chunk = normalize_list_bullets_from_source(&chunk_text, &translated_chunk);
            output.push_str(&normalized_chunk);
        }
        output.push_str(&separator_after);
    }

    Ok(restore_markdown(&output, &protected))
}

/// Результат временной замены кода и ссылок на устойчивые плейсхолдеры.
#[derive(Debug, Clone)]
pub struct ProtectedMarkdown {
    pub text: String,
    marker_prefix: String,
    tokens: Vec<String>,
}

fn pick_marker_prefix(source: &str) -> String {
    let upper = source.to_ascii_uppercase();
    let mut candidate = "ZXQ".to_string();
    while upper.contains(&candidate) {
        candidate.push('Q');
    }
    candidate
}

fn format_marker(prefix: &str, index: usize) -> String {
    format!("{prefix}{index}XZ")
}

/// Выносит в устойчивые плейсхолдеры блоки кода, инлайн-код, URL в Markdown/HTML-ссылках и голые HTTPS-ссылки.
pub fn protect_markdown(raw: &str) -> ProtectedMarkdown {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let prefix = pick_marker_prefix(&normalized);
    let mut tokens = Vec::new();

    let step1 = protect_fenced_code_blocks(&normalized, &prefix, &mut tokens);
    let step2 = protect_inline_code(&step1, &prefix, &mut tokens);
    let step3 = protect_markdown_link_urls(&step2, &prefix, &mut tokens);
    let step4 = protect_html_anchor_hrefs(&step3, &prefix, &mut tokens);
    let step5 = protect_bare_https_urls(&step4, &prefix, &mut tokens);

    ProtectedMarkdown {
        text: step5,
        marker_prefix: prefix,
        tokens,
    }
}

fn push_token(prefix: &str, tokens: &mut Vec<String>, original: String) -> String {
    let idx = tokens.len();
    tokens.push(original);
    format_marker(prefix, idx)
}

fn protect_fenced_code_blocks(input: &str, prefix: &str, tokens: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    let mut current_block = String::new();

    for segment in input.split_inclusive('\n') {
        let line = segment.trim_end_matches('\n');
        let trimmed_start = line.trim_start();

        if !in_fence {
            if let Some((ch, len)) = detect_fence_marker(trimmed_start) {
                in_fence = true;
                fence_char = ch;
                fence_len = len;
                current_block.clear();
                current_block.push_str(segment);
            } else {
                out.push_str(segment);
            }
        } else {
            current_block.push_str(segment);
            let is_closing = trimmed_start
                .chars()
                .take_while(|&c| c == fence_char)
                .count()
                >= fence_len
                && trimmed_start
                    .trim_start_matches(fence_char)
                    .trim()
                    .is_empty();
            if is_closing {
                let trailing_nl = if current_block.ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                let block_body = current_block.trim_end_matches('\n').to_string();
                let marker = push_token(prefix, tokens, block_body);
                out.push_str(&marker);
                out.push_str(trailing_nl);
                current_block.clear();
                in_fence = false;
            }
        }
    }

    // Незакрытый блок кода в конце текста тоже защищаем целиком.
    if in_fence && !current_block.is_empty() {
        let trailing_nl = if current_block.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        let block_body = current_block.trim_end_matches('\n').to_string();
        let marker = push_token(prefix, tokens, block_body);
        out.push_str(&marker);
        out.push_str(trailing_nl);
    }

    out
}

fn detect_fence_marker(trimmed_start: &str) -> Option<(char, usize)> {
    let first = trimmed_start.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed_start.chars().take_while(|&c| c == first).count();
    (count >= 3).then_some((first, count))
}

fn protect_inline_code(input: &str, prefix: &str, tokens: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;

    while pos < input.len() {
        let rest = &input[pos..];
        if rest.starts_with('`') {
            let tick_len = rest.bytes().take_while(|&b| b == b'`').count();
            let opener = &rest[..tick_len];
            let after_open = &rest[tick_len..];
            if let Some(close_rel) = find_matching_backticks(after_open, tick_len) {
                let total_len = tick_len + close_rel + tick_len;
                let span = &rest[..total_len];
                // Не захватываем многострочные пустые абзацы как один инлайн-код.
                if !span.contains("\n\n") {
                    let marker = push_token(prefix, tokens, span.to_string());
                    out.push_str(&marker);
                    pos += total_len;
                    continue;
                }
            }
            out.push_str(opener);
            pos += tick_len;
            continue;
        }

        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            pos += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

fn find_matching_backticks(text: &str, tick_len: usize) -> Option<usize> {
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

fn protect_markdown_link_urls(input: &str, prefix: &str, tokens: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;

    while pos < input.len() {
        let rest = &input[pos..];
        if rest.starts_with("](") {
            if let Some(close_rel) = find_matching_close_paren(&rest[2..]) {
                let raw_target = &rest[2..2 + close_rel];
                let trimmed = raw_target.trim();
                let lower = trimmed.to_ascii_lowercase();
                if lower.starts_with("https://") || lower.starts_with("http://") {
                    let url_end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
                    let url_part = &trimmed[..url_end];
                    let suffix_part = &trimmed[url_end..];
                    let marker = push_token(prefix, tokens, url_part.to_string());
                    out.push_str("](");
                    out.push_str(&marker);
                    out.push_str(suffix_part);
                    out.push(')');
                    pos += 2 + close_rel + 1;
                    continue;
                }
            }
            out.push_str("](");
            pos += 2;
            continue;
        }

        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            pos += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

fn find_matching_close_paren(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, ch) in text.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return Some(idx);
                }
                depth -= 1;
            }
            '\n' => return None,
            _ => {}
        }
    }
    None
}

fn html_anchor_href_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)(<a\s+[^>]*href\s*=\s*)(?:"(https?://[^"\s<>]+)"|'(https?://[^'\s<>]+)')"#)
            .ok()
    })
    .as_ref()
}

fn protect_html_anchor_hrefs(input: &str, prefix: &str, tokens: &mut Vec<String>) -> String {
    let Some(re) = html_anchor_href_regex() else {
        return input.to_string();
    };

    re.replace_all(input, |caps: &regex::Captures<'_>| {
        let head = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        if let Some(m) = caps.get(2) {
            let marker = push_token(prefix, tokens, m.as_str().to_string());
            format!("{head}\"{marker}\"")
        } else if let Some(m) = caps.get(3) {
            let marker = push_token(prefix, tokens, m.as_str().to_string());
            format!("{head}'{marker}'")
        } else {
            caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
        }
    })
    .into_owned()
}

fn protect_bare_https_urls(input: &str, prefix: &str, tokens: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;

    while pos < input.len() {
        let rest = &input[pos..];
        if rest.starts_with("https://") {
            let raw_len = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\''))
                .unwrap_or(rest.len());
            let raw_candidate = &rest[..raw_len];
            let clean_url = trim_bare_url_suffix(raw_candidate);
            if clean_url.len() > "https://".len() {
                let marker = push_token(prefix, tokens, clean_url.to_string());
                out.push_str(&marker);
                pos += clean_url.len();
                continue;
            }
        }

        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            pos += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

fn trim_bare_url_suffix(raw_url: &str) -> &str {
    let mut clean = raw_url;
    while let Some(last) = clean.chars().next_back() {
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | ')') {
            if last == ')' {
                let opens = clean.chars().filter(|&c| c == '(').count();
                let closes = clean.chars().filter(|&c| c == ')').count();
                if closes <= opens {
                    break;
                }
            }
            clean = &clean[..clean.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    clean
}

/// Устойчиво восстанавливает плейсхолдеры (даже если переводчик добавил пробелы или поменял регистр).
pub fn restore_markdown(translated: &str, protected: &ProtectedMarkdown) -> String {
    if protected.tokens.is_empty() {
        return translated.to_string();
    }

    let spaced_prefix = protected
        .marker_prefix
        .chars()
        .map(|c| regex::escape(&c.to_string()))
        .collect::<Vec<_>>()
        .join(r"\s*");
    let pattern = format!(r"(?i){spaced_prefix}\s*(\d+)\s*x\s*z");

    let restored = match Regex::new(&pattern) {
        Ok(re) => re
            .replace_all(translated, |caps: &regex::Captures<'_>| {
                let idx = caps
                    .get(1)
                    .and_then(|m| m.as_str().parse::<usize>().ok());
                match idx.and_then(|i| protected.tokens.get(i)) {
                    Some(original) => original.clone(),
                    None => caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string(),
                }
            })
            .into_owned(),
        Err(_) => translated.to_string(),
    };

    // Google Translate иногда вставляет пробел между `]` и `(` у Markdown-ссылок: `[Текст] (https://...)`.
    normalize_markdown_link_spacing(&restored)
}

fn normalize_markdown_link_spacing(text: &str) -> String {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re) = RE
        .get_or_init(|| Regex::new(r"\]\s+\(\s*(https?://)").ok())
        .as_ref()
    else {
        return text.to_string();
    };
    re.replace_all(text, "]($1").into_owned()
}

fn is_source_unordered_list_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    let mut chars = trimmed.chars();
    matches!(chars.next(), Some('-' | '*' | '+'))
        && chars.next().is_some_and(|c| c == ' ' || c == '\t')
}

/// Восстанавливает маркер списка `- `, если Google Переводчик заменил его в начале строки
/// на короткое (`– `) или длинное (`— `) тире, и при этом исходная строка была пунктом списка.
pub fn normalize_list_bullets_from_source(source: &str, translated: &str) -> String {
    let src_lines: Vec<&str> = source.split('\n').collect();
    let tr_lines: Vec<&str> = translated.split('\n').collect();
    if src_lines.len() != tr_lines.len() {
        return translated.to_string();
    }

    let mut out = Vec::with_capacity(tr_lines.len());
    for (src_line, tr_line) in src_lines.iter().zip(tr_lines.iter()) {
        if is_source_unordered_list_line(src_line) {
            let indent_len = tr_line.len() - tr_line.trim_start().len();
            let indent = &tr_line[..indent_len];
            let trimmed = &tr_line[indent_len..];
            if let Some(after_dash) = trimmed
                .strip_prefix('\u{2013}')
                .or_else(|| trimmed.strip_prefix('\u{2014}'))
            {
                if after_dash.starts_with([' ', '\t']) {
                    out.push(format!("{indent}-{after_dash}"));
                    continue;
                }
            }
        }
        out.push((*tr_line).to_string());
    }
    out.join("\n")
}

/// Разбивает текст на чанки не длиннее `max_chars` по абзацам/строкам (и по пробелам для сверхдлинных строк),
/// сохраняя точные разделители переносов строк между чанками.
pub fn split_into_chunks(text: &str, max_chars: usize) -> Vec<(String, String)> {
    let limit = max_chars.max(1);
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.is_empty() {
        return Vec::new();
    }

    if normalized.chars().count() <= limit {
        return vec![(normalized, String::new())];
    }

    let units = split_paragraphs_with_separators(&normalized);
    let mut expanded: Vec<(String, String)> = Vec::new();

    for (para, sep) in units {
        if para.chars().count() <= limit {
            expanded.push((para, sep));
            continue;
        }

        let lines: Vec<&str> = para.split('\n').collect();
        for (idx, line) in lines.iter().enumerate() {
            let line_sep = if idx + 1 == lines.len() {
                sep.clone()
            } else {
                "\n".to_string()
            };

            if line.chars().count() <= limit {
                expanded.push(((*line).to_string(), line_sep));
            } else {
                let mut pieces = split_long_line_preserving_spaces(line, limit);
                let last_idx = pieces.len().saturating_sub(1);
                for (p_idx, (piece, piece_sep)) in pieces.drain(..).enumerate() {
                    let final_sep = if p_idx == last_idx {
                        line_sep.clone()
                    } else {
                        piece_sep
                    };
                    expanded.push((piece, final_sep));
                }
            }
        }
    }

    let mut chunks: Vec<(String, String)> = Vec::new();
    let mut current_text = String::new();
    let mut current_sep = String::new();

    for (unit_text, unit_sep) in expanded {
        if current_text.is_empty() {
            current_text = unit_text;
            current_sep = unit_sep;
            continue;
        }

        let combined_len = current_text.chars().count()
            + current_sep.chars().count()
            + unit_text.chars().count();
        if combined_len <= limit {
            current_text.push_str(&current_sep);
            current_text.push_str(&unit_text);
            current_sep = unit_sep;
        } else {
            chunks.push((current_text, current_sep));
            current_text = unit_text;
            current_sep = unit_sep;
        }
    }

    if !current_text.is_empty() || !current_sep.is_empty() {
        chunks.push((current_text, current_sep));
    }

    chunks
}

fn split_paragraphs_with_separators(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut cursor = 0usize;

    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(sep_rel) = find_blank_line_separator(rest) {
            let para = &rest[..sep_rel];
            let after_para = &rest[sep_rel..];
            let sep_len = after_para.bytes().take_while(|&b| b == b'\n').count();
            let sep = &after_para[..sep_len];
            out.push((para.to_string(), sep.to_string()));
            cursor += sep_rel + sep_len;
        } else {
            out.push((rest.to_string(), String::new()));
            break;
        }
    }

    out
}

fn find_blank_line_separator(text: &str) -> Option<usize> {
    text.find("\n\n")
}

fn split_long_line_preserving_spaces(line: &str, max_chars: usize) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    let mut pos = 0usize;
    while pos < line.len() {
        let rest = &line[pos..];
        let ws_end = rest
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(rest.len());
        if ws_end > 0 {
            let ws = &rest[..ws_end];
            let ws_len = ws.chars().count();
            let after_ws = &rest[ws_end..];
            let next_word_len = after_ws
                .find(char::is_whitespace)
                .map(|i| after_ws[..i].chars().count())
                .unwrap_or_else(|| after_ws.chars().count());

            if !current.is_empty() && current_len + ws_len + next_word_len > max_chars {
                out.push((std::mem::take(&mut current), ws.to_string()));
                current_len = 0;
            } else {
                current.push_str(ws);
                current_len += ws_len;
            }
            pos += ws_end;
            continue;
        }

        let word_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let word = &rest[..word_end];
        let word_len = word.chars().count();

        if current.is_empty() && word_len > max_chars {
            // Экстремально длинный токен без пробелов (не разрываем маркеры, т.к. они короткие).
            out.push((word.to_string(), String::new()));
        } else {
            current.push_str(word);
            current_len += word_len;
        }
        pos += word_end;
    }

    if !current.is_empty() {
        out.push((current, String::new()));
    }

    out
}

async fn request_google_translate(client: &Client, chunk: String) -> Result<String, String> {
    let allowed_hosts = TRANSLATE_ALLOWED_HOSTS
        .iter()
        .map(|h| (*h).to_string())
        .collect::<Vec<_>>();
    let mut current_url = Url::parse(TRANSLATE_ENDPOINT_URL)
        .map_err(|err| format!("Некорректный адрес Google Переводчика: {err}"))?;
    if !is_allowed_https_url(&current_url, &allowed_hosts) {
        return Err("Адрес Google Переводчика не прошёл проверку безопасности".to_string());
    }

    let form_body = form_urlencoded::Serializer::new(String::new())
        .append_pair("q", &chunk)
        .finish();

    for _ in 0..=MAX_TRANSLATE_REDIRECTS {
        let send_fut = client
            .post(current_url.clone())
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded; charset=utf-8")
            .header(ACCEPT, "application/json")
            .timeout(TRANSLATE_REQUEST_TIMEOUT)
            .body(form_body.clone())
            .send();

        let response = tokio::time::timeout(TRANSLATE_REQUEST_TIMEOUT, send_fut)
            .await
            .map_err(|_| "Превышено время ожидания ответа от Google Переводчика".to_string())?
            .map_err(|err| {
                if err.is_timeout() {
                    "Превышено время ожидания ответа от Google Переводчика".to_string()
                } else {
                    format!("Не удалось связаться с Google Переводчиком: {err}")
                }
            })?;

        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .ok_or_else(|| {
                    "Google Переводчик вернул перенаправление без заголовка Location".to_string()
                })?
                .to_str()
                .map_err(|_| "Некорректная кодировка заголовка Location".to_string())?;
            let next_url = current_url
                .join(location.trim())
                .map_err(|err| format!("Некорректный адрес перенаправления: {err}"))?;
            if !is_allowed_https_url(&next_url, &allowed_hosts) {
                return Err(format!(
                    "Заблокировано перенаправление на сторонний домен: {next_url}"
                ));
            }
            current_url = next_url;
            continue;
        }

        if status.as_u16() == 429 {
            return Err(
                "Превышен лимит запросов к Google Переводчику (HTTP 429). Попробуйте позже или откройте перевод в браузере."
                    .to_string(),
            );
        }

        if !status.is_success() {
            return Err(format!(
                "Google Переводчик вернул ошибку HTTP {}",
                status.as_u16()
            ));
        }

        let body = tokio::time::timeout(TRANSLATE_REQUEST_TIMEOUT, response.text())
            .await
            .map_err(|_| "Превышено время чтения ответа от Google Переводчика".to_string())?
            .map_err(|err| format!("Ошибка чтения ответа от Google Переводчика: {err}"))?;

        return parse_google_translate_response(&body);
    }

    Err("Превышено число перенаправлений при запросе к Google Переводчику".to_string())
}

/// Извлекает переведённые сегменты из первого массива JSON-ответа Google Translate (`data[0][*][0]`).
pub fn parse_google_translate_response(raw_json: &str) -> Result<String, String> {
    let parsed: Value = serde_json::from_str(raw_json)
        .map_err(|err| format!("Некорректный JSON-ответ от Google Переводчика: {err}"))?;

    let segments = parsed
        .as_array()
        .and_then(|root| root.first())
        .and_then(Value::as_array)
        .ok_or_else(|| "Неожиданный формат ответа Google Переводчика".to_string())?;

    let mut result = String::new();
    for entry in segments {
        if let Some(piece) = entry.as_array().and_then(|arr| arr.first()).and_then(Value::as_str) {
            result.push_str(piece);
        }
    }

    if result.is_empty() {
        return Err("Google Переводчик вернул пустой перевод".to_string());
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protects_and_restores_markdown_code_and_links_resiliently() {
        let src = concat!(
            "## Changes\n\n",
            "Check [Wiki](https://en.wikipedia.org/wiki/Foo_(bar)) and `cargo test --lib`.\n",
            "Also see https://github.com/qpwqp069-sys/Obnovshik/releases.\n\n",
            "```powershell\nnpm run build:installer\n```\n",
            "<a href=\"https://example.com/docs\">Docs</a>"
        );

        let protected = protect_markdown(src);
        assert!(!protected.text.contains("https://en.wikipedia.org/wiki/Foo_(bar)"));
        assert!(!protected.text.contains("cargo test --lib"));
        assert!(!protected.text.contains("npm run build:installer"));
        assert!(!protected.text.contains("https://github.com/qpwqp069-sys/Obnovshik/releases"));
        assert!(!protected.text.contains("https://example.com/docs"));

        // Имитируем переводчик: переводит слова, добавляет пробелы, меняет регистр маркеров и ставит пробел перед `(`.
        let mut simulated = protected
            .text
            .replace("Changes", "Изменения")
            .replace("Check [Wiki]", "Проверьте [Вики] ")
            .replace("ZXQ0XZ", " zxq 0 xz ")
            .replace("ZXQ1XZ", "ZxQ 1 Xz")
            .replace("ZXQ2XZ", "zxq2xz")
            .replace("ZXQ3XZ", "ZXQ 3 XZ")
            .replace("ZXQ4XZ", "zxq 4 xz");

        // Убираем искусственные пробелы по краям плейсхолдера, чтобы проверить точное восстановление.
        simulated = simulated.replace(" zxq 0 xz ", "zxq 0 xz");

        let restored = restore_markdown(&simulated, &protected);
        assert!(restored.contains("## Изменения"));
        assert!(restored.contains("[Вики](https://en.wikipedia.org/wiki/Foo_(bar))"));
        assert!(restored.contains("`cargo test --lib`"));
        assert!(restored.contains("https://github.com/qpwqp069-sys/Obnovshik/releases."));
        assert!(restored.contains("```powershell\nnpm run build:installer\n```"));
        assert!(restored.contains("<a href=\"https://example.com/docs\">Docs</a>"));
    }

    #[test]
    fn splits_long_text_into_chunks_without_losing_newlines() {
        let mut paragraphs = Vec::new();
        for idx in 0..8 {
            paragraphs.push(format!(
                "Paragraph {idx}: {}",
                "Fixed important stability issue in module. ".repeat(10)
            ));
        }
        let original = paragraphs.join("\n\n");
        let chunks = split_into_chunks(&original, 1500);
        assert!(chunks.len() >= 3);

        let mut rebuilt = String::new();
        for (chunk, sep) in &chunks {
            assert!(
                chunk.chars().count() <= 1500,
                "chunk exceeded limit: {}",
                chunk.chars().count()
            );
            rebuilt.push_str(chunk);
            rebuilt.push_str(sep);
        }
        assert_eq!(rebuilt, original);
    }

    #[test]
    fn parses_google_translate_json_and_rejects_invalid_payloads() -> Result<(), String> {
        let sample = r#"[
            [
                ["Исправлена ошибка\n", "Fixed a bug\n", null, null, 1],
                ["Улучшена скорость", "Improved speed", null, null, 1]
            ],
            null,
            "en"
        ]"#;
        let text = parse_google_translate_response(sample)?;
        assert_eq!(text, "Исправлена ошибка\nУлучшена скорость");

        assert!(parse_google_translate_response("{}").is_err());
        assert!(parse_google_translate_response("[[[]]]").is_err());
        assert!(parse_google_translate_response("not json").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn translation_cache_stores_success_and_skips_errors() -> Result<(), String> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let cache = TranslationCache::new();
        let should_fail = AtomicBool::new(true);
        let calls = AtomicUsize::new(0);

        // Первая попытка падает -> ошибка не должна кэшироваться.
        let key = build_translation_cache_key("7zip", "26.06::26.06");
        let err_res = if let Some(hit) = cache.get(&key).await {
            Ok(hit)
        } else {
            calls.fetch_add(1, Ordering::SeqCst);
            if should_fail.load(Ordering::SeqCst) {
                Err("HTTP 429".to_string())
            } else {
                let val = "Готово".to_string();
                cache.insert(key.clone(), val.clone()).await;
                Ok(val)
            }
        };
        assert!(err_res.is_err());
        assert!(cache.get(&key).await.is_none());

        // Вторая попытка успешна -> записывается в кэш.
        should_fail.store(false, Ordering::SeqCst);
        let ok_first = translate_with_fetcher("Hello", 1500, |_| async {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok("Привет".to_string())
        })
        .await?;
        assert_eq!(ok_first, "Привет");
        cache.insert(key.clone(), ok_first.clone()).await;
        assert_eq!(cache.get(&key).await.as_deref(), Some("Привет"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // Другой ключ изолирован.
        assert!(cache.get(&build_translation_cache_key("7zip", "26.07::26.07")).await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn normalizes_en_and_em_dash_list_bullets_only_for_source_list_lines() -> Result<(), String> {
        let source = "- First item\n  * Nested item\n\u{2014} Regular quote line\nPlain text";
        let translated_raw = "\u{2013} Первый пункт\n  \u{2014} Вложенный пункт\n\u{2014} Обычная строка с тире\n\u{2013} Не список в оригинале";

        let result = translate_with_fetcher(source, 1500, |_| async {
            Ok(translated_raw.to_string())
        })
        .await?;

        assert_eq!(
            result,
            "- Первый пункт\n  - Вложенный пункт\n\u{2014} Обычная строка с тире\n\u{2013} Не список в оригинале"
        );
        Ok(())
    }
}
