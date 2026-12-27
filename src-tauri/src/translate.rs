use crate::config::is_allowed_https_url;
use crate::github::read_text_limited;
use regex::Regex;
use reqwest::header::{ACCEPT, CONTENT_TYPE, LOCATION, RETRY_AFTER};
use reqwest::redirect::Policy;
use reqwest::{Client, Method};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use url::{form_urlencoded, Url};

const TRANSLATE_ENDPOINT_URL: &str =
    "https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl=ru&dt=t";
const TRANSLATE_ALLOWED_HOSTS: &[&str] = &["translate.googleapis.com"];
const TRANSLATE_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const TRANSLATE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TRANSLATE_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const TRANSLATE_TOTAL_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_TRANSLATE_REDIRECTS: usize = 2;
const MAX_TRANSLATE_RETRY_AFTER_SECS: u64 = 3;
const MAX_TRANSLATE_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_CHUNK_CHARS: usize = 1500;
const MAX_TOTAL_TRANSLATE_CHARS: usize = 30_000;
const MAX_PROTECTED_TRANSLATE_CHARS: usize = 45_000;
const TRANSLATION_CACHE_MAX_ENTRIES: usize = 64;
const TRANSLATION_CACHE_MAX_BYTES: usize = 2 * 1024 * 1024;
const TRANSLATION_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
const MAX_RESTORE_PASSES: usize = 8;

/// Структурированный ключ кэша переводов (без разделителя `::`, с SHA-256 от исходного текста).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TranslationCacheKey {
    pub app_id: String,
    pub version_key: String,
    pub text_sha256: [u8; 32],
}

struct CacheEntry {
    translated: String,
    inserted_at: Instant,
    last_used_seq: u64,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<TranslationCacheKey, CacheEntry>,
    total_bytes: usize,
    next_seq: u64,
}

struct InflightEntry {
    lock: Arc<tokio::sync::Mutex<()>>,
    refs: usize,
}

struct InflightHandle<'a> {
    map: &'a StdMutex<HashMap<TranslationCacheKey, InflightEntry>>,
    key: TranslationCacheKey,
}

impl Drop for InflightHandle<'_> {
    fn drop(&mut self) {
        let mut guard = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(&self.key) {
            entry.refs = entry.refs.saturating_sub(1);
            if entry.refs == 0 {
                guard.remove(&self.key);
            }
        }
    }
}

/// Кэш переводов Release Notes в памяти с TTL, лимитом записей/объёма (LRU) и singleflight-дедупликацией.
/// Ошибки сети, капча и HTTP 429 в кэш не записываются.
pub struct TranslationCache {
    state: StdMutex<CacheState>,
    inflight: StdMutex<HashMap<TranslationCacheKey, InflightEntry>>,
    max_entries: usize,
    max_bytes: usize,
    ttl: Duration,
}

impl Default for TranslationCache {
    fn default() -> Self {
        Self::with_limits(
            TRANSLATION_CACHE_MAX_ENTRIES,
            TRANSLATION_CACHE_MAX_BYTES,
            TRANSLATION_CACHE_TTL,
        )
    }
}

impl TranslationCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_limits(max_entries: usize, max_bytes: usize, ttl: Duration) -> Self {
        Self {
            state: StdMutex::new(CacheState::default()),
            inflight: StdMutex::new(HashMap::new()),
            max_entries,
            max_bytes,
            ttl,
        }
    }

    pub async fn get(&self, key: &TranslationCacheKey) -> Option<String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let expired = guard
            .entries
            .get(key)
            .is_some_and(|entry| entry.inserted_at.elapsed() > self.ttl);
        if expired {
            if let Some(removed) = guard.entries.remove(key) {
                guard.total_bytes = guard.total_bytes.saturating_sub(removed.translated.len());
            }
            return None;
        }
        guard.next_seq = guard.next_seq.wrapping_add(1);
        let seq = guard.next_seq;
        let entry = guard.entries.get_mut(key)?;
        entry.last_used_seq = seq;
        Some(entry.translated.clone())
    }

    pub async fn insert(&self, key: TranslationCacheKey, translated: String) {
        if self.max_entries == 0 || translated.len() > self.max_bytes {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let ttl = self.ttl;
        let mut removed_bytes = 0usize;
        guard.entries.retain(|_, entry| {
            let keep = entry.inserted_at.elapsed() <= ttl;
            if !keep {
                removed_bytes = removed_bytes.saturating_add(entry.translated.len());
            }
            keep
        });
        guard.total_bytes = guard.total_bytes.saturating_sub(removed_bytes);

        if let Some(prev) = guard.entries.remove(&key) {
            guard.total_bytes = guard.total_bytes.saturating_sub(prev.translated.len());
        }

        let new_len = translated.len();
        guard.next_seq = guard.next_seq.wrapping_add(1);
        let seq = guard.next_seq;
        guard.entries.insert(
            key,
            CacheEntry {
                translated,
                inserted_at: Instant::now(),
                last_used_seq: seq,
            },
        );
        guard.total_bytes = guard.total_bytes.saturating_add(new_len);

        while guard.entries.len() > self.max_entries || guard.total_bytes > self.max_bytes {
            let lru_key = guard
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_seq)
                .map(|(k, _)| k.clone());
            let Some(evict_key) = lru_key else {
                break;
            };
            if let Some(evicted) = guard.entries.remove(&evict_key) {
                guard.total_bytes = guard.total_bytes.saturating_sub(evicted.translated.len());
            }
        }
    }

    fn acquire_inflight(&self, key: &TranslationCacheKey) -> (Arc<tokio::sync::Mutex<()>>, InflightHandle<'_>) {
        let lock = {
            let mut guard = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entry(key.clone()).or_insert_with(|| InflightEntry {
                lock: Arc::new(tokio::sync::Mutex::new(())),
                refs: 0,
            });
            entry.refs = entry.refs.saturating_add(1);
            Arc::clone(&entry.lock)
        };
        (
            lock,
            InflightHandle {
                map: &self.inflight,
                key: key.clone(),
            },
        )
    }
}

pub fn build_translation_cache_key(app_id: &str, version_key: &str, text: &str) -> TranslationCacheKey {
    let mut hasher = Sha256::new();
    hasher.update(text.trim().as_bytes());
    let digest = hasher.finalize();
    let mut text_sha256 = [0u8; 32];
    text_sha256.copy_from_slice(&digest);
    TranslationCacheKey {
        app_id: app_id.trim().to_string(),
        version_key: version_key.trim().to_string(),
        text_sha256,
    }
}

/// Отдельный HTTP-клиент для Google Translate: без автоматических редиректов,
/// с жёсткой проверкой HTTPS и домена `translate.googleapis.com` на каждом шаге.
pub fn create_translate_client() -> Result<Client, String> {
    Client::builder()
        .redirect(Policy::none())
        .connect_timeout(TRANSLATE_CONNECT_TIMEOUT)
        .user_agent(TRANSLATE_USER_AGENT)
        .build()
        .map_err(|err| format!("Не удалось инициализировать HTTP-клиент перевода: {err}"))
}

/// Переводит список изменений через кэш с singleflight; при ошибке сети/429 не кэширует результат.
pub async fn translate_release_notes_cached(
    client: &Client,
    cache: &TranslationCache,
    app_id: &str,
    version_key: &str,
    text: &str,
) -> Result<String, String> {
    let total_deadline = Instant::now() + TRANSLATE_TOTAL_TIMEOUT;
    translate_release_notes_cached_with_fetcher(cache, app_id, version_key, text, |chunk| {
        request_google_translate(client, chunk, total_deadline)
    })
    .await
}

async fn translate_release_notes_cached_with_fetcher<F, Fut>(
    cache: &TranslationCache,
    app_id: &str,
    version_key: &str,
    text: &str,
    translate_chunk: F,
) -> Result<String, String>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("Текст списка изменений пуст".to_string());
    }

    let key = build_translation_cache_key(app_id, version_key, trimmed);
    if let Some(cached) = cache.get(&key).await {
        return Ok(cached);
    }

    let (flight_lock, _flight_handle) = cache.acquire_inflight(&key);
    let _flight_guard = flight_lock.lock().await;

    if let Some(cached) = cache.get(&key).await {
        return Ok(cached);
    }

    let translated = translate_with_fetcher(trimmed, MAX_CHUNK_CHARS, translate_chunk).await?;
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
    if protected.text.chars().count() > MAX_PROTECTED_TRANSLATE_CHARS {
        return Err(
            "Текст списка изменений после обработки разметки слишком длинный для автоматического перевода"
                .to_string(),
        );
    }

    let marker_re = build_marker_regex(&protected.marker_prefix);
    let chunks = split_into_chunks(&protected.text, max_chunk_chars);
    let mut output = String::with_capacity(protected.text.len());

    for (chunk_text, separator_after) in chunks {
        if chunk_text.trim().is_empty()
            || marker_re
                .as_ref()
                .is_some_and(|re| is_placeholder_only_chunk(&chunk_text, re))
        {
            output.push_str(&chunk_text);
        } else {
            let translated_chunk = translate_chunk(chunk_text.clone()).await?;
            let safe_chunk = match marker_re.as_ref() {
                Some(re) if !markers_preserved(&chunk_text, &translated_chunk, re) => chunk_text,
                _ => normalize_list_bullets_from_source(&chunk_text, &translated_chunk),
            };
            output.push_str(&safe_chunk);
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
    let bytes = source.as_bytes();
    let mut max_q_run = 0usize;
    let mut i = 0usize;
    while i + 2 < bytes.len() {
        if bytes[i].eq_ignore_ascii_case(&b'Z')
            && bytes[i + 1].eq_ignore_ascii_case(&b'X')
            && bytes[i + 2].eq_ignore_ascii_case(&b'Q')
        {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].eq_ignore_ascii_case(&b'Q') {
                j += 1;
            }
            let run_len = j - (i + 2);
            if run_len > max_q_run {
                max_q_run = run_len;
            }
            i = j;
        } else {
            i += 1;
        }
    }

    let mut candidate = String::with_capacity(3 + max_q_run);
    candidate.push_str("ZX");
    for _ in 0..=max_q_run {
        candidate.push('Q');
    }
    candidate
}

fn build_marker_regex(prefix: &str) -> Option<Regex> {
    let spaced_prefix = prefix
        .chars()
        .map(|c| regex::escape(&c.to_string()))
        .collect::<Vec<_>>()
        .join(r"\s*");
    let pattern = format!(r"(?i){spaced_prefix}\s*(\d+)\s*x\s*z");
    Regex::new(&pattern).ok()
}

fn is_placeholder_only_chunk(chunk: &str, marker_re: &Regex) -> bool {
    let without_markers = marker_re.replace_all(chunk, "");
    !without_markers.chars().any(char::is_alphanumeric)
}

fn count_markers(text: &str, marker_re: &Regex) -> HashMap<usize, usize> {
    let mut counts = HashMap::new();
    for caps in marker_re.captures_iter(text) {
        if let Some(idx) = caps.get(1).and_then(|m| m.as_str().parse::<usize>().ok()) {
            *counts.entry(idx).or_insert(0) += 1;
        }
    }
    counts
}

fn markers_preserved(source: &str, translated: &str, marker_re: &Regex) -> bool {
    let expected = count_markers(source, marker_re);
    if expected.is_empty() {
        return true;
    }
    count_markers(translated, marker_re) == expected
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
    if count < 3 {
        return None;
    }
    // По CommonMark info-строка backtick-fence не может содержать символ `` ` ``.
    if first == '`' && trimmed_start[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn protect_inline_code(input: &str, prefix: &str, tokens: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;

    while pos < input.len() {
        let rest = &input[pos..];
        if rest.starts_with('\\') {
            let mut chars = rest.chars();
            if let Some(slash) = chars.next() {
                out.push(slash);
                pos += slash.len_utf8();
            }
            if let Some(escaped) = chars.next() {
                out.push(escaped);
                pos += escaped.len_utf8();
            }
            continue;
        }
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
                if let Some(after_lt) = trimmed.strip_prefix('<') {
                    if let Some(gt_rel) = after_lt.find('>') {
                        let inner_url = &after_lt[..gt_rel];
                        if match_url_scheme_len(inner_url).is_some() {
                            let suffix_part = &after_lt[gt_rel + 1..];
                            let marker = push_token(prefix, tokens, inner_url.to_string());
                            out.push_str("](<");
                            out.push_str(&marker);
                            out.push('>');
                            out.push_str(suffix_part);
                            out.push(')');
                            pos += 2 + close_rel + 1;
                            continue;
                        }
                    }
                } else if match_url_scheme_len(trimmed).is_some() {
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
    let mut in_angle = false;
    for (idx, ch) in text.char_indices() {
        match ch {
            '<' if !in_angle && text[..idx].trim().is_empty() => in_angle = true,
            '>' if in_angle => in_angle = false,
            '(' if !in_angle => depth += 1,
            ')' if !in_angle => {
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

fn match_url_scheme_len(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        Some(8)
    } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        Some(7)
    } else {
        None
    }
}

fn protect_bare_https_urls(input: &str, prefix: &str, tokens: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;

    while pos < input.len() {
        let rest = &input[pos..];
        let at_boundary = pos == 0 || !input.as_bytes()[pos - 1].is_ascii_alphanumeric();
        if at_boundary {
            if let Some(scheme_len) = match_url_scheme_len(rest) {
                let raw_len = rest
                    .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '`'))
                    .unwrap_or(rest.len());
                let raw_candidate = &rest[..raw_len];
                let clean_url = trim_bare_url_suffix(raw_candidate);
                if clean_url.len() > scheme_len {
                    let marker = push_token(prefix, tokens, clean_url.to_string());
                    out.push_str(&marker);
                    pos += clean_url.len();
                    continue;
                }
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
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | ')' | '*' | '_' | ']' | '`') {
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

/// Устойчиво восстанавливает плейсхолдеры (включая вложенные слои, пробелы и регистр).
pub fn restore_markdown(translated: &str, protected: &ProtectedMarkdown) -> String {
    if protected.tokens.is_empty() {
        return translated.to_string();
    }

    let mut current = translated.to_string();
    if let Some(re) = build_marker_regex(&protected.marker_prefix) {
        for _ in 0..MAX_RESTORE_PASSES {
            let mut changed = false;
            let next = re
                .replace_all(&current, |caps: &regex::Captures<'_>| {
                    let idx = caps
                        .get(1)
                        .and_then(|m| m.as_str().parse::<usize>().ok());
                    match idx.and_then(|i| protected.tokens.get(i)) {
                        Some(original) => {
                            changed = true;
                            original.clone()
                        }
                        None => caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string(),
                    }
                })
                .into_owned();
            current = next;
            if !changed {
                break;
            }
        }
    }

    // Google Translate иногда вставляет пробел между `]` и `(` у Markdown-ссылок: `[Текст] (https://...)`.
    normalize_markdown_link_spacing(&current)
}

fn normalize_markdown_link_spacing(text: &str) -> String {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re) = RE
        .get_or_init(|| Regex::new(r"(?i)\]\s+\(\s*(<?https?://)").ok())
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

fn replace_translated_bullet_prefix(tr_line: &str) -> String {
    let indent_len = tr_line.len() - tr_line.trim_start().len();
    let indent = &tr_line[..indent_len];
    let trimmed = &tr_line[indent_len..];
    if let Some(after_bullet) = trimmed
        .strip_prefix('\u{2013}')
        .or_else(|| trimmed.strip_prefix('\u{2014}'))
        .or_else(|| trimmed.strip_prefix('\u{2022}'))
    {
        if after_bullet.starts_with([' ', '\t']) {
            return format!("{indent}-{after_bullet}");
        }
    }
    tr_line.to_string()
}

/// Восстанавливает маркер списка `- `, если Google Переводчик заменил его в начале строки
/// на `– `, `— ` или `• `, и при этом исходная строка была пунктом списка.
pub fn normalize_list_bullets_from_source(source: &str, translated: &str) -> String {
    let src_lines: Vec<&str> = source.split('\n').collect();
    let tr_lines: Vec<&str> = translated.split('\n').collect();

    if src_lines.len() == tr_lines.len() {
        return src_lines
            .iter()
            .zip(tr_lines.iter())
            .map(|(src_line, tr_line)| {
                if is_source_unordered_list_line(src_line) {
                    replace_translated_bullet_prefix(tr_line)
                } else {
                    (*tr_line).to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
    }

    let src_non_empty: Vec<&str> = src_lines
        .iter()
        .copied()
        .filter(|l| !l.trim().is_empty())
        .collect();
    let tr_non_empty_count = tr_lines.iter().filter(|l| !l.trim().is_empty()).count();

    if src_non_empty.len() == tr_non_empty_count {
        let mut src_iter = src_non_empty.into_iter();
        return tr_lines
            .iter()
            .map(|tr_line| {
                if tr_line.trim().is_empty() {
                    (*tr_line).to_string()
                } else if src_iter
                    .next()
                    .is_some_and(is_source_unordered_list_line)
                {
                    replace_translated_bullet_prefix(tr_line)
                } else {
                    (*tr_line).to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
    }

    let src_trimmed: Vec<&str> = src_lines
        .iter()
        .rev()
        .skip_while(|l| l.trim().is_empty())
        .copied()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    tr_lines
        .iter()
        .enumerate()
        .map(|(idx, tr_line)| {
            if src_trimmed
                .get(idx)
                .is_some_and(|s| is_source_unordered_list_line(s))
            {
                replace_translated_bullet_prefix(tr_line)
            } else {
                (*tr_line).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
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
            if !current_sep.is_empty() {
                chunks.push((String::new(), std::mem::take(&mut current_sep)));
            }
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
        if let Some((sep_rel, sep_len)) = find_blank_line_separator(rest) {
            let para = &rest[..sep_rel];
            let sep = &rest[sep_rel..sep_rel + sep_len];
            out.push((para.to_string(), sep.to_string()));
            cursor += sep_rel + sep_len;
        } else {
            out.push((rest.to_string(), String::new()));
            break;
        }
    }

    out
}

fn find_blank_line_separator(text: &str) -> Option<(usize, usize)> {
    let mut pos = 0usize;
    while pos < text.len() {
        let rest = &text[pos..];
        let nl_rel = rest.find('\n')?;
        let sep_start = pos + nl_rel;
        let mut cursor = sep_start + 1;
        let mut saw_blank_line = false;

        while cursor < text.len() {
            let line_rest = &text[cursor..];
            let line_end_rel = line_rest.find('\n');
            let line_content = match line_end_rel {
                Some(rel) => &line_rest[..rel],
                None => line_rest,
            };
            if line_content.bytes().all(|b| b == b' ' || b == b'\t') {
                if let Some(rel) = line_end_rel {
                    saw_blank_line = true;
                    cursor += rel + 1;
                    continue;
                }
            }
            break;
        }

        if saw_blank_line {
            return Some((sep_start, cursor - sep_start));
        }
        pos = sep_start + 1;
    }

    None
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

            if current_len + ws_len + next_word_len > max_chars {
                if !current.is_empty() {
                    out.push((std::mem::take(&mut current), ws.to_string()));
                    current_len = 0;
                } else if next_word_len > max_chars {
                    out.push((String::new(), ws.to_string()));
                } else {
                    current.push_str(ws);
                    current_len += ws_len;
                }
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
            let after_word = &rest[word_end..];
            let trailing_ws_end = after_word
                .find(|c: char| !c.is_whitespace())
                .unwrap_or(after_word.len());
            let trailing_ws = &after_word[..trailing_ws_end];
            out.push((word.to_string(), trailing_ws.to_string()));
            pos += word_end + trailing_ws_end;
            continue;
        }

        current.push_str(word);
        current_len += word_len;
        pos += word_end;
    }

    if !current.is_empty() {
        out.push((current, String::new()));
    }

    out
}

async fn request_google_translate(
    client: &Client,
    chunk: String,
    total_deadline: Instant,
) -> Result<String, String> {
    let allowed_hosts = TRANSLATE_ALLOWED_HOSTS
        .iter()
        .map(|h| (*h).to_string())
        .collect::<Vec<_>>();
    let initial_url = Url::parse(TRANSLATE_ENDPOINT_URL)
        .map_err(|err| format!("Некорректный адрес Google Переводчика: {err}"))?;
    if !is_allowed_https_url(&initial_url, &allowed_hosts) {
        return Err("Адрес Google Переводчика не прошёл проверку безопасности".to_string());
    }

    let form_body = form_urlencoded::Serializer::new(String::new())
        .append_pair("q", &chunk)
        .finish();

    let chunk_deadline = (Instant::now() + TRANSLATE_REQUEST_TIMEOUT).min(total_deadline);
    let mut retried_429 = false;

    loop {
        let Some(remaining) = chunk_deadline.checked_duration_since(Instant::now()) else {
            return Err("Превышено время ожидания ответа от Google Переводчика".to_string());
        };
        if remaining.is_zero() {
            return Err("Превышено время ожидания ответа от Google Переводчика".to_string());
        }

        let mut current_url = initial_url.clone();
        let mut method = Method::POST;
        let retry_delay = tokio::time::timeout(remaining, async {
            for _ in 0..=MAX_TRANSLATE_REDIRECTS {
                let mut builder = client
                    .request(method.clone(), current_url.clone())
                    .header(ACCEPT, "application/json");
                if method == Method::POST {
                    builder = builder
                        .header(CONTENT_TYPE, "application/x-www-form-urlencoded; charset=utf-8")
                        .body(form_body.clone());
                }

                let response = builder.send().await.map_err(|err| {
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
                            "Google Переводчик вернул перенаправление без заголовка Location"
                                .to_string()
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
                    if matches!(status.as_u16(), 301 | 302 | 303) {
                        method = Method::GET;
                    }
                    current_url = next_url;
                    continue;
                }

                if status.as_u16() == 429 {
                    let retry_after_secs = response
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok());
                    if !retried_429 {
                        if let Some(secs) = retry_after_secs.filter(|&s| s <= MAX_TRANSLATE_RETRY_AFTER_SECS) {
                            let delay = Duration::from_secs(secs);
                            if Instant::now() + delay < total_deadline {
                                return Ok(Err(delay));
                            }
                        }
                    }
                    let msg = match retry_after_secs {
                        Some(secs) => format!(
                            "Превышен лимит запросов к Google Переводчику (HTTP 429, повторите примерно через {secs} с). Попробуйте позже или откройте перевод в браузере."
                        ),
                        None => "Превышен лимит запросов к Google Переводчику (HTTP 429). Попробуйте позже или откройте перевод в браузере."
                            .to_string(),
                    };
                    return Err(msg);
                }

                if !status.is_success() {
                    return Err(format!(
                        "Google Переводчик вернул ошибку HTTP {}",
                        status.as_u16()
                    ));
                }

                let is_html_content_type = response
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"));

                let read_timeout = chunk_deadline
                    .checked_duration_since(Instant::now())
                    .unwrap_or(Duration::ZERO);
                if read_timeout.is_zero() {
                    return Err(
                        "Превышено время чтения ответа от Google Переводчика".to_string(),
                    );
                }
                let body = read_text_limited(
                    response,
                    MAX_TRANSLATE_RESPONSE_BYTES,
                    read_timeout,
                    "от Google Переводчика",
                    false,
                )
                .await?;

                if is_html_content_type {
                    return Err(
                        "Google Переводчик запросил проверку (капчу) или вернул HTML-страницу вместо перевода. Попробуйте позже или откройте перевод в браузере."
                            .to_string(),
                    );
                }

                return parse_google_translate_response(&body).map(Ok);
            }

            Err("Превышено число перенаправлений при запросе к Google Переводчику".to_string())
        })
        .await
        .map_err(|_| "Превышено время ожидания ответа от Google Переводчика".to_string())??;

        match retry_delay {
            Ok(translated) => return Ok(translated),
            Err(delay) => {
                retried_429 = true;
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// Извлекает переведённые сегменты из первого массива JSON-ответа Google Translate (`data[0][*][0]`).
pub fn parse_google_translate_response(raw_json: &str) -> Result<String, String> {
    let trimmed = raw_json.trim_start();
    if trimmed.starts_with('<') {
        return Err(
            "Google Переводчик запросил проверку (капчу) или вернул HTML-страницу вместо перевода. Попробуйте позже или откройте перевод в браузере."
                .to_string(),
        );
    }

    let parsed: Value = serde_json::from_str(raw_json)
        .map_err(|err| format!("Некорректный JSON-ответ от Google Переводчика: {err}"))?;

    let segments = parsed
        .as_array()
        .and_then(|root| root.first())
        .and_then(Value::as_array)
        .ok_or_else(|| "Неожиданный формат ответа Google Переводчика".to_string())?;

    let mut result = String::new();
    for entry in segments {
        let entry_arr = entry
            .as_array()
            .ok_or_else(|| "Неожиданный формат сегмента ответа Google Переводчика".to_string())?;
        let piece = entry_arr
            .first()
            .and_then(Value::as_str)
            .ok_or_else(|| {
                "Некорректный тип сегмента перевода в ответе Google Переводчика".to_string()
            })?;
        result.push_str(piece);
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
        assert!(parse_google_translate_response("[[[\"ok\"], [null]]]").is_err());
        assert!(parse_google_translate_response("[[[123]]]").is_err());
        assert!(parse_google_translate_response("not json").is_err());
        let captcha_err = parse_google_translate_response("<!DOCTYPE html><html>captcha</html>");
        assert!(captcha_err.is_err_and(|m| m.contains("капчу")));
        Ok(())
    }

    #[tokio::test]
    async fn translation_cache_stores_success_and_skips_errors() -> Result<(), String> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let cache = TranslationCache::new();
        let should_fail = AtomicBool::new(true);
        let calls = AtomicUsize::new(0);

        // Первая попытка падает -> ошибка не должна кэшироваться.
        let key = build_translation_cache_key("7zip", "26.06", "Hello");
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
        // Другой ключ или другой текст изолированы.
        assert!(cache.get(&build_translation_cache_key("7zip", "26.07", "Hello")).await.is_none());
        assert!(cache.get(&build_translation_cache_key("7zip", "26.06", "Other text")).await.is_none());
        // Коллизия с `::` невозможна.
        assert_ne!(
            build_translation_cache_key("a::b", "c", "x"),
            build_translation_cache_key("a", "b::c", "x")
        );
        Ok(())
    }

    #[tokio::test]
    async fn translation_cache_evicts_lru_expires_ttl_and_deduplicates_singleflight() -> Result<(), String> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let lru = TranslationCache::with_limits(2, 1024, Duration::from_secs(60));
        let k1 = build_translation_cache_key("a", "1", "one");
        let k2 = build_translation_cache_key("a", "2", "two");
        let k3 = build_translation_cache_key("a", "3", "three");
        lru.insert(k1.clone(), "1".to_string()).await;
        lru.insert(k2.clone(), "2".to_string()).await;
        // Обращение к k1 делает k2 самым старым.
        assert_eq!(lru.get(&k1).await.as_deref(), Some("1"));
        lru.insert(k3.clone(), "3".to_string()).await;
        assert!(lru.get(&k1).await.is_some());
        assert!(lru.get(&k2).await.is_none());
        assert!(lru.get(&k3).await.is_some());

        let short_ttl = TranslationCache::with_limits(4, 1024, Duration::from_millis(30));
        short_ttl.insert(k1.clone(), "tmp".to_string()).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(short_ttl.get(&k1).await.is_none());

        let sf_cache = Arc::new(TranslationCache::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let c1 = Arc::clone(&sf_cache);
        let c2 = Arc::clone(&sf_cache);
        let n1 = Arc::clone(&calls);
        let n2 = Arc::clone(&calls);

        let (r1, r2) = tokio::join!(
            translate_release_notes_cached_with_fetcher(&c1, "app", "1.0", "Hello world", |_| {
                let n = Arc::clone(&n1);
                async move {
                    n.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    Ok("Привет мир".to_string())
                }
            }),
            translate_release_notes_cached_with_fetcher(&c2, "app", "1.0", "Hello world", |_| {
                let n = Arc::clone(&n2);
                async move {
                    n.fetch_add(1, Ordering::SeqCst);
                    Ok("Второй вызов".to_string())
                }
            })
        );
        assert_eq!(r1?, "Привет мир");
        assert_eq!(r2?, "Привет мир");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn handles_nested_placeholders_fences_escaped_backticks_urls_and_spaces() {
        let nested = "Read [docs](https://example.com/a`b`c) and [Docs](<https://example.com/a b>)";
        let prot_nested = protect_markdown(nested);
        assert!(!prot_nested.text.contains("https://example.com"));
        let restored_nested = restore_markdown(&prot_nested.text, &prot_nested);
        assert_eq!(restored_nested, nested);

        let inline_fence = "```foo``` fixed bug\nReal text after";
        let prot_fence = protect_markdown(inline_fence);
        assert!(prot_fence.text.contains("fixed bug"));
        assert!(prot_fence.text.contains("Real text after"));
        assert_eq!(restore_markdown(&prot_fence.text, &prot_fence), inline_fence);

        let escaped = r"Use \`not code`";
        let prot_esc = protect_markdown(escaped);
        assert!(prot_esc.text.contains("not code"));
        assert_eq!(restore_markdown(&prot_esc.text, &prot_esc), escaped);

        let double_slash = r"Use \\`real code`";
        let prot_double = protect_markdown(double_slash);
        assert!(!prot_double.text.contains("real code"));
        assert_eq!(restore_markdown(&prot_double.text, &prot_double), double_slash);

        let urls = "Visit **https://example.com** and HTTP://sub.example.org/p_1.";
        let prot_urls = protect_markdown(urls);
        assert!(prot_urls.text.contains("**ZXQ0XZ**"));
        assert!(prot_urls.text.contains("ZXQ1XZ."));
        assert_eq!(restore_markdown(&prot_urls.text, &prot_urls), urls);

        assert_eq!(pick_marker_prefix("ZXQQQQQ test"), "ZXQQQQQQ");

        let spaced_line = "  SUPERLONGWORD next";
        let chunks = split_into_chunks(spaced_line, 6);
        let rebuilt: String = chunks
            .iter()
            .map(|(c, s)| format!("{c}{s}"))
            .collect();
        assert_eq!(rebuilt, spaced_line);

        let blank_sep = "Para one\n  \nPara two";
        let p_chunks = split_into_chunks(blank_sep, 10);
        let p_rebuilt: String = p_chunks
            .iter()
            .map(|(c, s)| format!("{c}{s}"))
            .collect();
        assert_eq!(p_rebuilt, blank_sep);
    }

    #[tokio::test]
    async fn skips_placeholder_only_chunks_and_falls_back_when_marker_dropped() -> Result<(), String> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = AtomicUsize::new(0);
        let only_code = "```rust\nfn main() {}\n```";
        let res = translate_with_fetcher(only_code, 1500, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok("broken".to_string()) }
        })
        .await?;
        assert_eq!(res, only_code);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let with_link = "See https://example.com/path for details";
        let fallback = translate_with_fetcher(with_link, 1500, |_| async {
            Ok("Смотрите подробности".to_string())
        })
        .await?;
        assert_eq!(fallback, with_link);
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

        let source_nl = "- First\n- Second\n";
        let translated_no_nl = "\u{2022} Первый\n\u{2013} Второй";
        assert_eq!(
            normalize_list_bullets_from_source(source_nl, translated_no_nl),
            "- Первый\n- Второй"
        );
        Ok(())
    }
}
