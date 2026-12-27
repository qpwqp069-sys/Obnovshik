use crate::logger;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;
use url::Url;

const EMBEDDED_APPS_JSON: &str = include_str!("../../apps.json");

/// Режим установки/доставки программы.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallMode {
    Silent,
    Interactive,
    Download,
}

/// Декларативное описание источника получения версий и бинарных файлов.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SourceConfig {
    Github {
        repo: String,
        installer_mask: String,
        #[serde(default)]
        installer_exclude: Vec<String>,
    },
    TextFeed {
        url: String,
        version_regex: String,
        #[serde(default)]
        version_underscore_to_dot: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        download_url_regex: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        download_url_template: Option<String>,
        #[serde(default)]
        force_https: bool,
        #[serde(default)]
        allow_mirror_redirects: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256_url_template: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256_regex: Option<String>,
        #[serde(default)]
        allowed_hosts: Vec<String>,
    },
}

/// Описание отслеживаемой программы из `apps.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub id: String,
    pub name: String,
    pub category: String,
    pub description: String,
    #[serde(default)]
    pub registry_patterns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_pattern: Option<String>,
    #[serde(default)]
    pub process_name: String,
    #[serde(default)]
    pub extra_process_names: Vec<String>,
    #[serde(default)]
    pub scoped_process_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default)]
    pub installer_mask: String,
    #[serde(default)]
    pub installer_exclude: Vec<String>,
    #[serde(default)]
    pub silent_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_mode: Option<InstallMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceConfig>,
}

fn dedup_process_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in names {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn clean_trimmed_vec(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

fn trim_optional(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

impl AppConfig {
    /// Возвращает все отслеживаемые имена процессов программы (основной, дополнительные и scoped) без дублей.
    #[cfg(test)]
    pub fn all_process_names(&self) -> Vec<String> {
        dedup_process_names(
            std::iter::once(self.process_name.as_str())
                .chain(self.extra_process_names.iter().map(String::as_str))
                .chain(self.scoped_process_names.iter().map(String::as_str)),
        )
    }

    /// Возвращает имена процессов, которые проверяются без привязки к каталогу установки.
    pub fn non_scoped_process_names(&self) -> Vec<String> {
        dedup_process_names(
            std::iter::once(self.process_name.as_str())
                .chain(self.extra_process_names.iter().map(String::as_str)),
        )
    }

    /// Возвращает очищенный список имён процессов, требующих проверки пути `exe()`.
    pub fn scoped_process_names_clean(&self) -> Vec<String> {
        dedup_process_names(self.scoped_process_names.iter().map(String::as_str))
    }

    /// Проверяет, подходит ли `DisplayName` из реестра хотя бы под один шаблон программы.
    pub fn matches_display_name(&self, display_name: &str) -> bool {
        self.registry_patterns
            .iter()
            .any(|pattern| wildcard_match(pattern, display_name))
    }

    /// Возвращает эффективный режим установки с учётом обратной совместимости.
    pub fn effective_install_mode(&self) -> InstallMode {
        if let Some(mode) = self.install_mode {
            return mode;
        }
        let is_msi = self
            .effective_installer_mask()
            .is_some_and(|mask| mask.trim().to_ascii_lowercase().ends_with(".msi"));
        let has_silent_args = self.silent_args.iter().any(|arg| !arg.trim().is_empty());
        if is_msi || has_silent_args {
            InstallMode::Silent
        } else {
            InstallMode::Interactive
        }
    }

    /// Возвращает источник программы (явный `source` или legacy-поля `repo` + `installer_mask`) в trimmed-виде.
    pub fn resolved_source(&self) -> Result<SourceConfig, String> {
        if let Some(source) = &self.source {
            return Ok(normalize_source_clone(source));
        }
        let repo = self
            .repo
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .ok_or_else(|| format!("В записи \"{}\" не указаны ни source, ни repo", self.id))?;
        Ok(SourceConfig::Github {
            repo: repo.to_string(),
            installer_mask: self.installer_mask.trim().to_string(),
            installer_exclude: clean_trimmed_vec(&self.installer_exclude),
        })
    }

    /// Возвращает краткую подпись источника для отображения в карточке UI и поиска.
    pub fn source_label(&self) -> String {
        match self.resolved_source() {
            Ok(SourceConfig::Github { repo, .. }) => repo,
            Ok(SourceConfig::TextFeed {
                url,
                allowed_hosts,
                ..
            }) => pick_display_host(&url, &allowed_hosts),
            Err(_) => self.repo.as_deref().map(str::trim).unwrap_or_default().to_string(),
        }
    }

    /// Возвращает URL домашней страницы или репозитория программы (строго HTTPS).
    pub fn resolve_homepage_url(&self) -> String {
        if let Some(raw) = self.homepage_url.as_deref() {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        match self.resolved_source() {
            Ok(SourceConfig::Github { repo, .. }) => format!("https://github.com/{repo}"),
            _ => {
                let host = self.source_label();
                if host.is_empty() {
                    String::new()
                } else {
                    format!("https://{host}/")
                }
            }
        }
    }

    fn effective_installer_mask(&self) -> Option<&str> {
        let raw = match &self.source {
            Some(SourceConfig::Github { installer_mask, .. }) => installer_mask.as_str(),
            Some(SourceConfig::TextFeed { .. }) => return None,
            None => self.installer_mask.as_str(),
        };
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }
}

fn normalize_source_clone(source: &SourceConfig) -> SourceConfig {
    match source {
        SourceConfig::Github {
            repo,
            installer_mask,
            installer_exclude,
        } => SourceConfig::Github {
            repo: repo.trim().to_string(),
            installer_mask: installer_mask.trim().to_string(),
            installer_exclude: clean_trimmed_vec(installer_exclude),
        },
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
        } => SourceConfig::TextFeed {
            url: url.trim().to_string(),
            version_regex: version_regex.trim().to_string(),
            version_underscore_to_dot: *version_underscore_to_dot,
            download_url_regex: trim_optional(download_url_regex.clone()),
            download_url_template: trim_optional(download_url_template.clone()),
            force_https: *force_https,
            allow_mirror_redirects: *allow_mirror_redirects,
            sha256_url_template: trim_optional(sha256_url_template.clone()),
            sha256_regex: trim_optional(sha256_regex.clone()),
            allowed_hosts: allowed_hosts
                .iter()
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty())
                .collect(),
        },
    }
}

fn host_matches_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn pick_display_host(url: &str, allowed_hosts: &[String]) -> String {
    let parsed_host = Url::parse(url.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default();

    if let Some(base) = allowed_hosts
        .iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty() && !parsed_host.is_empty() && host_matches_domain(&parsed_host, h))
        .min_by_key(|h| h.len())
    {
        return base.strip_prefix("www.").unwrap_or(&base).to_string();
    }

    parsed_host
        .strip_prefix("www.")
        .unwrap_or(&parsed_host)
        .to_string()
}

/// Загружает и проверяет конфигурацию программ из внешнего `apps.json`
/// (в релизе — только рядом с `.exe`; в debug — также из `cwd` и родительского каталога)
/// с автоматическим fallback на встроенный `EMBEDDED_APPS_JSON` при любой ошибке.
pub fn load_apps_config() -> Result<Vec<AppConfig>, String> {
    load_apps_from_paths(&candidate_config_paths())
}

fn load_apps_from_paths(paths: &[PathBuf]) -> Result<Vec<AppConfig>, String> {
    match read_external_from_paths(paths) {
        Ok(Some((path, content))) => {
            let source_label = format!("внешний файл {}", path.display());
            match parse_and_validate_apps(&content) {
                Ok(apps) => {
                    logger::log_line(&format!(
                        "Загружен {source_label}: программ в каталоге {}",
                        apps.len()
                    ));
                    return Ok(apps);
                }
                Err(err) => {
                    logger::log_line(&format!(
                        "Предупреждение: ошибка загрузки {source_label} ({err}); выполняется fallback на встроенный apps.json"
                    ));
                }
            }
        }
        Ok(None) => {}
        Err(io_err) => {
            logger::log_line(&format!(
                "Предупреждение: {io_err}; выполняется fallback на встроенный apps.json"
            ));
        }
    }

    let apps = parse_and_validate_apps(EMBEDDED_APPS_JSON).inspect_err(|err| {
        logger::log_line(&format!("Ошибка разбора встроенного apps.json: {err}"));
    })?;
    logger::log_line(&format!(
        "Загружен встроенный apps.json: программ в каталоге {}",
        apps.len()
    ));
    Ok(apps)
}

/// Находит конфигурацию конкретной программы по её `id`.
pub fn find_app_config(app_id: &str) -> Result<AppConfig, String> {
    let target_id = app_id.trim();
    let apps = load_apps_config()?;
    apps.into_iter()
        .find(|app| app.id == target_id)
        .ok_or_else(|| format!("Программа с идентификатором \"{target_id}\" не найдена в каталоге"))
}

fn read_external_from_paths(paths: &[PathBuf]) -> Result<Option<(PathBuf, String)>, String> {
    for candidate in paths {
        if candidate.is_file() {
            let content = std::fs::read_to_string(candidate).map_err(|err| {
                format!(
                    "Не удалось прочитать файл конфигурации {}: {err}",
                    candidate.display()
                )
            })?;
            return Ok(Some((candidate.clone(), content)));
        }
    }
    Ok(None)
}

fn candidate_config_paths_for(
    exe_dir: Option<PathBuf>,
    cwd: Option<PathBuf>,
    include_cwd: bool,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = exe_dir {
        paths.push(dir.join("apps.json"));
    }
    if include_cwd {
        if let Some(dir) = cwd {
            paths.push(dir.join("apps.json"));
            if let Some(parent) = dir.parent() {
                paths.push(parent.join("apps.json"));
            }
        }
    }
    paths
}

fn candidate_config_paths() -> Vec<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from));
    #[cfg(debug_assertions)]
    let cwd = std::env::current_dir().ok();
    #[cfg(not(debug_assertions))]
    let cwd = None;
    candidate_config_paths_for(exe_dir, cwd, cfg!(debug_assertions))
}

fn parse_and_validate_apps(raw_json: &str) -> Result<Vec<AppConfig>, String> {
    let mut apps: Vec<AppConfig> = serde_json::from_str(raw_json)
        .map_err(|err| format!("Не удалось разобрать JSON конфигурации apps.json: {err}"))?;

    if apps.is_empty() {
        return Err("Список программ в apps.json пуст".to_string());
    }

    let mut seen_ids = HashSet::with_capacity(apps.len());
    for (idx, app) in apps.iter_mut().enumerate() {
        validate_and_normalize_app(idx + 1, app, &mut seen_ids)?;
    }

    Ok(apps)
}

fn validate_and_normalize_app(
    pos: usize,
    app: &mut AppConfig,
    seen_ids: &mut HashSet<String>,
) -> Result<(), String> {
    app.id = app.id.trim().to_string();
    if app.id.is_empty() {
        return Err(format!("В записи #{pos} apps.json не указан id"));
    }
    if !seen_ids.insert(app.id.clone()) {
        return Err(format!("Дублирующийся идентификатор \"{}\" в apps.json", app.id));
    }
    app.name = app.name.trim().to_string();
    if app.name.is_empty() {
        return Err(format!("В записи \"{}\" не указано название", app.id));
    }
    app.category = app.category.trim().to_string();
    if app.category.is_empty() {
        return Err(format!("В записи \"{}\" не указана категория", app.id));
    }
    app.description = app.description.trim().to_string();
    if app.description.is_empty() {
        return Err(format!("В записи \"{}\" не указано описание", app.id));
    }

    app.process_name = app.process_name.trim().to_string();
    app.extra_process_names =
        dedup_process_names(app.extra_process_names.iter().map(String::as_str));
    app.scoped_process_names =
        dedup_process_names(app.scoped_process_names.iter().map(String::as_str));
    app.repo = trim_optional(app.repo.take());
    app.installer_mask = app.installer_mask.trim().to_string();
    app.installer_exclude = clean_trimmed_vec(&app.installer_exclude);
    app.silent_args = clean_trimmed_vec(&app.silent_args);

    normalize_registry_patterns(app)?;
    let mode = app.effective_install_mode();
    if mode != InstallMode::Download && app.process_name.is_empty() {
        return Err(format!("В записи \"{}\" не указано имя процесса", app.id));
    }

    validate_homepage_url(app)?;
    validate_source(app)
}

fn validate_homepage_url(app: &mut AppConfig) -> Result<(), String> {
    let Some(raw) = app.homepage_url.as_deref() else {
        return Ok(());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        app.homepage_url = None;
        return Ok(());
    }
    let parsed = Url::parse(trimmed).map_err(|err| {
        format!(
            "Некорректный homepage_url \"{trimmed}\" для \"{}\": {err}",
            app.id
        )
    })?;
    if parsed.scheme() != "https" || parsed.host_str().is_none_or(str::is_empty) {
        return Err(format!(
            "Поле homepage_url для \"{}\" должно быть корректным HTTPS URL",
            app.id
        ));
    }
    app.homepage_url = Some(parsed.to_string());
    Ok(())
}

fn normalize_registry_patterns(app: &mut AppConfig) -> Result<(), String> {
    let mut normalized_patterns = Vec::new();
    let mut seen = HashSet::new();
    for raw in &app.registry_patterns {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_lowercase()) {
            normalized_patterns.push(trimmed.to_string());
        }
    }
    let normalized_single = trim_optional(app.registry_pattern.take());
    if let Some(ref single) = normalized_single {
        if seen.insert(single.to_lowercase()) {
            normalized_patterns.push(single.clone());
        }
    }
    app.registry_pattern = normalized_single;
    if app.effective_install_mode() != InstallMode::Download && normalized_patterns.is_empty() {
        return Err(format!(
            "В записи \"{}\" не указаны шаблоны поиска в реестре",
            app.id
        ));
    }
    app.registry_patterns = normalized_patterns;
    Ok(())
}

fn validate_source(app: &mut AppConfig) -> Result<(), String> {
    let mut resolved = app.resolved_source()?;
    match &mut resolved {
        SourceConfig::Github {
            repo,
            installer_mask,
            installer_exclude,
        } => {
            *repo = repo.trim().to_string();
            *installer_mask = installer_mask.trim().to_string();
            *installer_exclude = clean_trimmed_vec(installer_exclude);
            if !is_valid_repo(repo) {
                return Err(format!(
                    "В записи \"{}\" некорректный формат repo (ожидается owner/repo): \"{repo}\"",
                    app.id
                ));
            }
            if installer_mask.is_empty() {
                return Err(format!(
                    "В записи \"{}\" не указана маска установщика",
                    app.id
                ));
            }
        }
        SourceConfig::TextFeed {
            url,
            version_regex,
            download_url_regex,
            download_url_template,
            allow_mirror_redirects,
            sha256_url_template,
            sha256_regex,
            allowed_hosts,
            ..
        } => {
            *url = url.trim().to_string();
            *version_regex = version_regex.trim().to_string();
            *download_url_regex = trim_optional(download_url_regex.take());
            *download_url_template = trim_optional(download_url_template.take());
            *sha256_url_template = trim_optional(sha256_url_template.take());
            *sha256_regex = trim_optional(sha256_regex.take());
            validate_http_feed_source(
                &app.id,
                url,
                version_regex,
                download_url_regex.as_deref(),
                download_url_template.as_deref(),
                *allow_mirror_redirects,
                sha256_url_template.as_deref(),
                sha256_regex.as_deref(),
                allowed_hosts,
            )?;
        }
    }

    if app.source.is_some() {
        app.source = Some(resolved);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_http_feed_source(
    app_id: &str,
    url: &str,
    version_regex: &str,
    download_url_regex: Option<&str>,
    download_url_template: Option<&str>,
    allow_mirror_redirects: bool,
    sha256_url_template: Option<&str>,
    sha256_regex: Option<&str>,
    allowed_hosts: &mut Vec<String>,
) -> Result<(), String> {
    let mut normalized_hosts = Vec::new();
    let mut seen_hosts = HashSet::new();
    for raw in allowed_hosts.iter() {
        let host = raw.trim().to_ascii_lowercase();
        if !host.is_empty() && seen_hosts.insert(host.clone()) {
            normalized_hosts.push(host);
        }
    }
    if normalized_hosts.is_empty() {
        return Err(format!(
            "В записи \"{app_id}\" не указаны allowed_hosts для внешнего источника"
        ));
    }
    for host in &normalized_hosts {
        if !is_valid_allowed_host(host) {
            return Err(format!(
                "В записи \"{app_id}\" некорректный домен в allowed_hosts: \"{host}\""
            ));
        }
    }
    *allowed_hosts = normalized_hosts;

    let parsed_url = Url::parse(url.trim())
        .map_err(|err| format!("В записи \"{app_id}\" некорректный URL источника: {err}"))?;
    if !is_allowed_https_url(&parsed_url, allowed_hosts) {
        return Err(format!(
            "URL источника \"{url}\" для \"{app_id}\" должен быть HTTPS и входить в allowed_hosts"
        ));
    }

    let ver_re = Regex::new(version_regex.trim()).map_err(|err| {
        format!("Некорректное регулярное выражение version_regex для \"{app_id}\": {err}")
    })?;
    if ver_re.captures_len() < 2 {
        return Err(format!(
            "В version_regex для \"{app_id}\" отсутствует группа захвата версии (...)"
        ));
    }

    let has_dl_regex = download_url_regex
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let has_dl_template = download_url_template
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if !has_dl_regex && !has_dl_template {
        return Err(format!(
            "В записи \"{app_id}\" нужно указать download_url_regex или download_url_template"
        ));
    }

    if let Some(dl_re_str) = download_url_regex.map(str::trim).filter(|s| !s.is_empty()) {
        Regex::new(dl_re_str).map_err(|err| {
            format!("Некорректный download_url_regex для \"{app_id}\": {err}")
        })?;
    }

    if let Some(dl_tpl) = download_url_template
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        validate_url_template(app_id, "download_url_template", dl_tpl, allowed_hosts)?;
    }

    if allow_mirror_redirects
        && sha256_url_template
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
    {
        return Err(format!(
            "В записи \"{app_id}\" allow_mirror_redirects=true требует sha256_url_template для проверки целостности"
        ));
    }

    if let Some(sha_tpl) = sha256_url_template.map(str::trim).filter(|s| !s.is_empty()) {
        validate_url_template(app_id, "sha256_url_template", sha_tpl, allowed_hosts)?;
    }

    if let Some(sha_re_str) = sha256_regex.map(str::trim).filter(|s| !s.is_empty()) {
        Regex::new(sha_re_str)
            .map_err(|err| format!("Некорректный sha256_regex для \"{app_id}\": {err}"))?;
    }

    Ok(())
}

fn validate_url_template(
    app_id: &str,
    field_name: &str,
    template: &str,
    allowed_hosts: &[String],
) -> Result<(), String> {
    let sample = template
        .replace("{version}", "1.0.0")
        .replace("{raw_version}", "1.0.0");
    let parsed = Url::parse(&sample).map_err(|err| {
        format!("В записи \"{app_id}\" некорректный шаблон {field_name}: {err}")
    })?;
    if !is_allowed_https_url(&parsed, allowed_hosts) {
        return Err(format!(
            "Шаблон {field_name} для \"{app_id}\" должен вести на HTTPS-домен из allowed_hosts"
        ));
    }
    Ok(())
}

/// Проверяет, что URL использует HTTPS и его хост присутствует в списке `allowed_hosts`.
pub fn is_allowed_https_url(parsed: &Url, allowed_hosts: &[String]) -> bool {
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    allowed_hosts.iter().any(|allowed| host_lower == *allowed)
}

fn is_valid_allowed_host(host: &str) -> bool {
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return false;
    }
    if host
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '/' | ':' | '?' | '#' | '\\' | '@'))
    {
        return false;
    }
    host.split('.').all(|label| !label.is_empty())
}

fn is_valid_repo_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.contains("..")
        && !seg.starts_with('.')
        && !seg.ends_with('.')
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn is_valid_repo(repo: &str) -> bool {
    let trimmed = repo.trim();
    let mut parts = trimmed.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(name), None) => {
            is_valid_repo_segment(owner) && is_valid_repo_segment(name)
        }
        _ => false,
    }
}

/// Проверяет совпадение имени файла с `installer_mask` и отсутствие совпадений с `installer_exclude`.
pub fn matches_asset_mask(mask: &str, excludes: &[String], filename: &str) -> bool {
    wildcard_match(mask, filename)
        && !excludes
            .iter()
            .any(|exclude| wildcard_match(exclude, filename))
}

/// Сопоставление строки с wildcard-шаблоном (`*`, `?` и `[0-9]`) без учета регистра.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p_raw: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
    let t: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();

    #[derive(Clone, Copy)]
    enum Token {
        AnySeq,
        AnyChar,
        Digit,
        Literal(char),
    }

    let mut tokens = Vec::with_capacity(p_raw.len());
    let mut i = 0usize;
    while i < p_raw.len() {
        if i + 5 <= p_raw.len() && p_raw[i..i + 5] == ['[', '0', '-', '9', ']'] {
            tokens.push(Token::Digit);
            i += 5;
        } else {
            match p_raw[i] {
                '*' => tokens.push(Token::AnySeq),
                '?' => tokens.push(Token::AnyChar),
                c => tokens.push(Token::Literal(c)),
            }
            i += 1;
        }
    }

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        let matched_single = pi < tokens.len()
            && match tokens[pi] {
                Token::AnyChar => true,
                Token::Digit => t[ti].is_ascii_digit(),
                Token::Literal(c) => c == t[ti],
                Token::AnySeq => false,
            };

        if matched_single {
            pi += 1;
            ti += 1;
        } else if pi < tokens.len() && matches!(tokens[pi], Token::AnySeq) {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(star) = star_idx {
            pi = star + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < tokens.len() && matches!(tokens[pi], Token::AnySeq) {
        pi += 1;
    }

    pi == tokens.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_embedded_apps_json() -> Result<(), String> {
        let apps = parse_and_validate_apps(EMBEDDED_APPS_JSON)?;
        assert_eq!(apps.len(), 23);
        let download_count = apps
            .iter()
            .filter(|a| a.effective_install_mode() == InstallMode::Download)
            .count();
        assert_eq!(download_count, 2);

        for app in &apps {
            assert!(app.install_mode.is_some(), "missing explicit install_mode for {}", app.id);
            assert!(!app.category.trim().is_empty());
            assert!(!app.description.trim().is_empty());
            assert!(!app.source_label().is_empty());
            let home = app.resolve_homepage_url();
            assert!(home.starts_with("https://"), "bad homepage for {}: {home}", app.id);
            if app.effective_install_mode() != InstallMode::Download {
                assert!(!app.registry_patterns.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn validates_homepage_url_and_builds_defaults() -> Result<(), String> {
        let valid = r#"[
          {
            "id": "gh",
            "name": "GH",
            "category": "Утилиты",
            "description": "Описание",
            "registry_patterns": ["GH*"],
            "process_name": "gh.exe",
            "repo": "ip7z/7zip",
            "installer_mask": "7z*.exe",
            "silent_args": ["/S"]
          },
          {
            "id": "site",
            "name": "Site",
            "category": "Утилиты",
            "description": "Описание",
            "homepage_url": "https://www.videolan.org/vlc/",
            "registry_patterns": ["VLC*"],
            "process_name": "vlc.exe",
            "install_mode": "silent",
            "silent_args": ["/S"],
            "source": {
              "type": "text_feed",
              "url": "https://update.videolan.org/vlc/status-win-x64",
              "version_regex": "^([0-9.]+)",
              "download_url_template": "https://get.videolan.org/vlc-{version}.exe",
              "allowed_hosts": ["update.videolan.org", "get.videolan.org"]
            }
          }
        ]"#;
        let apps = parse_and_validate_apps(valid)?;
        assert_eq!(apps[0].resolve_homepage_url(), "https://github.com/ip7z/7zip");
        assert_eq!(apps[1].resolve_homepage_url(), "https://www.videolan.org/vlc/");

        let invalid = valid.replace("https://www.videolan.org/vlc/", "http://www.videolan.org/vlc/");
        assert!(parse_and_validate_apps(&invalid).is_err());
        Ok(())
    }

    #[test]
    fn resolves_install_mode_backward_compatibly_and_explicitly() -> Result<(), String> {
        let json = r#"[
          {
            "id": "silent-exe",
            "name": "Silent Exe",
            "category": "Утилиты",
            "description": "Описание",
            "registry_patterns": ["Silent*"],
            "process_name": "silent.exe",
            "repo": "owner/silent",
            "installer_mask": "silent-*.exe",
            "silent_args": ["/S"]
          },
          {
            "id": "silent-msi",
            "name": "Silent MSI",
            "category": "Утилиты",
            "description": "Описание",
            "registry_patterns": ["Msi*"],
            "process_name": "msi.exe",
            "repo": "owner/msi",
            "installer_mask": "app-*.msi",
            "silent_args": []
          },
          {
            "id": "interactive-exe",
            "name": "Interactive Exe",
            "category": "Утилиты",
            "description": "Описание",
            "registry_patterns": ["Inter*"],
            "process_name": "inter.exe",
            "repo": "owner/inter",
            "installer_mask": "inter-*.exe",
            "silent_args": []
          },
          {
            "id": "portable-dl",
            "name": "Portable Download",
            "category": "Утилиты",
            "description": "Описание",
            "repo": "owner/portable",
            "installer_mask": "tool.exe",
            "install_mode": "download"
          }
        ]"#;

        let apps = parse_and_validate_apps(json)?;
        assert_eq!(apps[0].effective_install_mode(), InstallMode::Silent);
        assert_eq!(apps[1].effective_install_mode(), InstallMode::Silent);
        assert_eq!(apps[2].effective_install_mode(), InstallMode::Interactive);
        assert_eq!(apps[3].effective_install_mode(), InstallMode::Download);
        Ok(())
    }

    #[test]
    fn matches_with_exclusions_for_rufus_and_qbittorrent() {
        let rufus_ex = vec![
            "*p.exe".to_string(),
            "*_arm64*".to_string(),
            "*_x86*".to_string(),
            "*.sig".to_string(),
        ];
        assert!(matches_asset_mask("rufus-*.exe", &rufus_ex, "rufus-4.16.exe"));
        assert!(!matches_asset_mask("rufus-*.exe", &rufus_ex, "rufus-4.16p.exe"));
        assert!(!matches_asset_mask("rufus-*.exe", &rufus_ex, "rufus-4.16_arm64.exe"));
        assert!(!matches_asset_mask("rufus-*.exe", &rufus_ex, "rufus-4.16_x86.exe"));
        assert!(!matches_asset_mask("rufus-*.exe", &rufus_ex, "rufus-4.16.exe.sig"));

        let qbt_ex = vec!["*_lt12*".to_string(), "*.asc".to_string()];
        assert!(matches_asset_mask(
            "qbittorrent_*_x64_setup.exe",
            &qbt_ex,
            "qbittorrent_5.3.1_x64_setup.exe"
        ));
        assert!(!matches_asset_mask(
            "qbittorrent_*_x64_setup.exe",
            &qbt_ex,
            "qbittorrent_5.3.1_lt12_x64_setup.exe"
        ));
    }

    #[test]
    fn rejects_mirror_redirects_without_sha256_or_unlisted_host() {
        let json_missing_sha = r#"[
          {
            "id": "bad-mirror",
            "name": "Bad Mirror",
            "category": "Медиа",
            "description": "Описание",
            "registry_patterns": ["Bad*"],
            "process_name": "bad.exe",
            "install_mode": "silent",
            "silent_args": ["/S"],
            "source": {
              "type": "text_feed",
              "url": "https://example.org/status",
              "version_regex": "^([0-9.]+)",
              "download_url_template": "https://example.org/file-{version}.exe",
              "allow_mirror_redirects": true,
              "allowed_hosts": ["example.org"]
            }
          }
        ]"#;
        assert!(parse_and_validate_apps(json_missing_sha).is_err());
    }

    #[test]
    fn supports_multiple_registry_patterns_and_legacy_single_field() -> Result<(), String> {
        let json = r#"[
          {
            "id": "bcu",
            "name": "Bulk Crap Uninstaller",
            "category": "Утилиты",
            "description": "Описание",
            "registry_patterns": ["BCUninstaller*", "Bulk Crap Uninstaller*"],
            "process_name": "BCUninstaller.exe",
            "repo": "BCUninstaller/Bulk-Crap-Uninstaller",
            "installer_mask": "BCUninstaller_*_setup.exe",
            "silent_args": []
          },
          {
            "id": "legacy",
            "name": "Legacy App",
            "category": "Утилиты",
            "description": "Описание",
            "registry_pattern": "Legacy*",
            "process_name": "legacy.exe",
            "repo": "owner/legacy",
            "installer_mask": "legacy-*.exe",
            "silent_args": ["/S"]
          }
        ]"#;

        let apps = parse_and_validate_apps(json)?;
        assert!(apps[0].matches_display_name("BCUninstaller 6.3.0.0"));
        assert!(apps[0].matches_display_name("Bulk Crap Uninstaller"));
        assert!(!apps[0].matches_display_name("Other App"));

        assert!(apps[1].matches_display_name("Legacy App 1.0"));
        Ok(())
    }

    #[test]
    fn wildcard_matching_works_case_insensitively() {
        assert!(wildcard_match("Notepad++*", "Notepad++ (64-bit x64)"));
        assert!(wildcard_match("LocalSend*", "LocalSend, версия 1.19.0"));
        assert!(wildcard_match("7-Zip*", "7-Zip 26.03 (x64)"));
        assert!(wildcard_match("PowerToys*", "PowerToys (Preview) x64"));
        assert!(wildcard_match("BCUninstaller*", "BCUninstaller 6.3.0.0"));
        assert!(wildcard_match("CopyQ*", "CopyQ 17.0.0"));
        assert!(wildcard_match("HandBrake*", "HandBrake 1.11.2"));
        assert!(wildcard_match("Git", "Git"));
        assert!(!wildcard_match("Git", "GitHub CLI"));
        assert!(!wildcard_match("Git", "GitHub Desktop"));
        assert!(wildcard_match(
            "npp.*.Installer.x64.exe",
            "npp.8.9.9.1.Installer.x64.exe"
        ));
        assert!(!wildcard_match(
            "npp.*.Installer.x64.exe",
            "npp.8.9.9.1.Installer.x64.exe.sig"
        ));
        assert!(wildcard_match("Playnite[0-9]*.exe", "Playnite1066.exe"));
        assert!(!wildcard_match("Playnite[0-9]*.exe", "Playnite.exe"));
        assert!(!wildcard_match("Playnite[0-9]*.exe", "PlayniteSetup.exe"));
        assert!(!wildcard_match("Playnite[0-9]*.exe", "1065to1066.exe"));
        assert!(wildcard_match(
            "LocalSend-[0-9]*-windows-x86-64.exe",
            "LocalSend-1.19.0-windows-x86-64.exe"
        ));
        assert!(!wildcard_match(
            "LocalSend-[0-9]*-windows-x86-64.exe",
            "LocalSend-CLI-1.19.0-windows-x86-64.exe"
        ));
    }

    #[test]
    fn loads_external_apps_json_when_present() -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!("obnovshik-cfg-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let file_path = dir.join("apps.json");

        let sample = r#"[{
            "id": "demo",
            "name": "Demo App",
            "category": "Утилиты",
            "description": "Тестовое описание",
            "registry_patterns": ["Demo*"],
            "process_name": "demo.exe",
            "repo": "owner/demo",
            "installer_mask": "demo-*.exe",
            "silent_args": ["/S"]
        }]"#;
        std::fs::write(&file_path, sample).map_err(|e| e.to_string())?;

        let missing_path = dir.join("missing.json");
        let loaded = read_external_from_paths(&[missing_path, file_path.clone()])?;
        let _ = std::fs::remove_file(&file_path);
        let _ = std::fs::remove_dir(&dir);

        let (_path, raw) = loaded.ok_or_else(|| "Внешний apps.json не был прочитан".to_string())?;
        let apps = parse_and_validate_apps(&raw)?;
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "demo");
        Ok(())
    }

    #[test]
    fn collects_git_extra_process_names_without_duplicates() -> Result<(), String> {
        let apps = parse_and_validate_apps(EMBEDDED_APPS_JSON)?;
        let git = apps
            .iter()
            .find(|a| a.id == "git")
            .ok_or_else(|| "Git entry missing".to_string())?;
        assert_eq!(
            git.non_scoped_process_names(),
            vec![
                "git.exe".to_string(),
                "git-bash.exe".to_string(),
                "git-credential-manager.exe".to_string(),
            ]
        );
        assert_eq!(
            git.scoped_process_names_clean(),
            vec![
                "bash.exe".to_string(),
                "mintty.exe".to_string(),
                "ssh-agent.exe".to_string(),
                "gpg-agent.exe".to_string(),
            ]
        );
        assert_eq!(
            git.all_process_names(),
            vec![
                "git.exe".to_string(),
                "git-bash.exe".to_string(),
                "git-credential-manager.exe".to_string(),
                "bash.exe".to_string(),
                "mintty.exe".to_string(),
                "ssh-agent.exe".to_string(),
                "gpg-agent.exe".to_string(),
            ]
        );
        assert!(git.silent_args.iter().any(|arg| arg == "/CLOSEAPPLICATIONS"));

        let seven_zip = apps
            .iter()
            .find(|a| a.id == "7zip")
            .ok_or_else(|| "7zip entry missing".to_string())?;
        assert_eq!(
            seven_zip.non_scoped_process_names(),
            vec!["7zFM.exe".to_string(), "7zG.exe".to_string()]
        );
        assert_eq!(
            seven_zip.scoped_process_names_clean(),
            vec!["7z.exe".to_string()]
        );
        Ok(())
    }

    #[test]
    fn candidate_config_paths_excludes_cwd_outside_debug_mode() {
        let exe_dir = PathBuf::from(r"C:\Program Files\Obnovshik");
        let cwd = PathBuf::from(r"C:\Projects\Obnovshik\src-tauri");

        let release_paths =
            candidate_config_paths_for(Some(exe_dir.clone()), Some(cwd.clone()), false);
        assert_eq!(release_paths, vec![exe_dir.join("apps.json")]);

        let debug_paths = candidate_config_paths_for(Some(exe_dir.clone()), Some(cwd.clone()), true);
        assert_eq!(
            debug_paths,
            vec![
                exe_dir.join("apps.json"),
                cwd.join("apps.json"),
                PathBuf::from(r"C:\Projects\Obnovshik\apps.json"),
            ]
        );
    }

    #[test]
    fn falls_back_to_embedded_on_corrupt_invalid_and_io_error_external_config() -> Result<(), String>
    {
        let base_dir = std::env::temp_dir().join(format!(
            "obnovshik-cfg-fallback-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&base_dir).map_err(|e| e.to_string())?;
        let file_path = base_dir.join("apps.json");

        // 1. Повреждённый JSON
        std::fs::write(&file_path, "{ invalid json").map_err(|e| e.to_string())?;
        let from_corrupt = load_apps_from_paths(&[file_path.clone()])?;
        assert_eq!(from_corrupt.len(), 23);

        // 2. Валидный JSON, не проходящий валидацию каталога (пустой массив)
        std::fs::write(&file_path, "[]").map_err(|e| e.to_string())?;
        let from_invalid = load_apps_from_paths(&[file_path.clone()])?;
        assert_eq!(from_invalid.len(), 23);

        // 3. Ошибка чтения UTF-8 (IO-ошибка при read_to_string)
        std::fs::write(&file_path, [0xFFu8, 0xFEu8, 0xFDu8]).map_err(|e| e.to_string())?;
        let from_io_err = load_apps_from_paths(&[file_path.clone()])?;
        assert_eq!(from_io_err.len(), 23);

        let _ = std::fs::remove_file(&file_path);
        let _ = std::fs::remove_dir(&base_dir);
        Ok(())
    }

    #[test]
    fn pick_display_host_enforces_dot_boundary() {
        let allowed = vec!["videolan.org".to_string()];
        assert_eq!(
            pick_display_host("https://update.myvideolan.org/vlc/status", &allowed),
            "update.myvideolan.org"
        );
        assert_eq!(
            pick_display_host("https://update.videolan.org/vlc/status", &allowed),
            "videolan.org"
        );
        assert_eq!(
            pick_display_host("https://videolan.org/vlc/", &allowed),
            "videolan.org"
        );
    }

    #[test]
    fn validates_github_repo_segments_strictly() {
        assert!(is_valid_repo("Rem0o/FanControl.Releases"));
        assert!(is_valid_repo("notepad-plus-plus/notepad-plus-plus"));
        for bad in [
            "owner/../repo",
            "../repo",
            "owner/.",
            "owner/..",
            "owner/repo?x=1",
            "owner/repo#frag",
            "owner/repo\\x",
            "owner/repo%20",
            "owner/repo:1",
            "owner@host/repo",
            "owner/repo&a=1",
            ".owner/repo",
            "owner/repo.",
            "owner/re..po",
            "owner/repo/extra",
            "owner",
        ] {
            assert!(!is_valid_repo(bad), "expected invalid repo: {bad}");
        }
    }

    #[test]
    fn rejects_invalid_allowed_hosts() {
        let base_json = r#"[
          {
            "id": "feed",
            "name": "Feed",
            "category": "Утилиты",
            "description": "Описание",
            "registry_patterns": ["Feed*"],
            "process_name": "feed.exe",
            "install_mode": "silent",
            "silent_args": ["/S"],
            "source": {
              "type": "text_feed",
              "url": "https://example.com/status",
              "version_regex": "^([0-9.]+)",
              "download_url_template": "https://example.com/app-{version}.exe",
              "allowed_hosts": ["example.com", "__BAD_HOST__"]
            }
          }
        ]"#;
        for bad_host in [
            "example.com:443",
            "example..com",
            ".example.com",
            "example.com.",
            "example.com?a=1",
            "example.com#frag",
            "example.com\\\\sub",
            "user@example.com",
            "example.com/path",
        ] {
            let candidate = base_json.replace("__BAD_HOST__", bad_host);
            assert!(
                parse_and_validate_apps(&candidate).is_err(),
                "expected invalid host rejection for {bad_host}"
            );
        }
    }

    #[test]
    fn trims_fields_cleans_empties_and_dedups_registry_patterns() -> Result<(), String> {
        let json = r#"[
          {
            "id": "  demo-trim  ",
            "name": "  Demo Trim  ",
            "category": "  Утилиты  ",
            "description": "  Описание  ",
            "registry_patterns": ["  Demo*  ", "", "   ", "demo*"],
            "registry_pattern": "  DEMO*  ",
            "process_name": "  demo.exe  ",
            "extra_process_names": ["  helper.exe  ", "", "HELPER.EXE", "   "],
            "scoped_process_names": ["  agent.exe  ", " ", "Agent.exe"],
            "repo": "  owner/demo  ",
            "installer_mask": "  demo-*.exe  ",
            "installer_exclude": ["  *.sig  ", "", "   "],
            "silent_args": ["  /S  ", "", "   "],
            "install_mode": "silent"
          }
        ]"#;
        let apps = parse_and_validate_apps(json)?;
        let app = &apps[0];
        assert_eq!(app.id, "demo-trim");
        assert_eq!(app.name, "Demo Trim");
        assert_eq!(app.category, "Утилиты");
        assert_eq!(app.description, "Описание");
        assert_eq!(app.registry_patterns, vec!["Demo*".to_string()]);
        assert_eq!(app.registry_pattern.as_deref(), Some("DEMO*"));
        assert_eq!(app.process_name, "demo.exe");
        assert_eq!(app.extra_process_names, vec!["helper.exe".to_string()]);
        assert_eq!(app.scoped_process_names, vec!["agent.exe".to_string()]);
        assert_eq!(app.repo.as_deref(), Some("owner/demo"));
        assert_eq!(app.installer_mask, "demo-*.exe");
        assert_eq!(app.installer_exclude, vec!["*.sig".to_string()]);
        assert_eq!(app.silent_args, vec!["/S".to_string()]);
        Ok(())
    }

    #[test]
    fn effective_install_mode_ignores_blank_silent_args() {
        let app = AppConfig {
            id: "blank-args".to_string(),
            name: "Blank".to_string(),
            category: "Утилиты".to_string(),
            description: "Описание".to_string(),
            registry_patterns: vec!["Blank*".to_string()],
            registry_pattern: None,
            process_name: "blank.exe".to_string(),
            extra_process_names: vec![],
            scoped_process_names: vec![],
            repo: Some("owner/blank".to_string()),
            installer_mask: "blank-*.exe".to_string(),
            installer_exclude: vec![],
            silent_args: vec!["   ".to_string(), String::new()],
            install_mode: None,
            homepage_url: None,
            source: None,
        };
        assert_eq!(app.effective_install_mode(), InstallMode::Interactive);
    }
}
