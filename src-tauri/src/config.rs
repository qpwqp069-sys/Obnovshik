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
    HttpRedirect {
        url: String,
        version_regex: String,
        #[serde(default)]
        version_underscore_to_dot: bool,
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
    #[serde(default)]
    pub is_secret: bool,
}

impl AppConfig {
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
        if is_msi || !self.silent_args.is_empty() {
            InstallMode::Silent
        } else {
            InstallMode::Interactive
        }
    }

    /// Возвращает источник программы (явный `source` или legacy-поля `repo` + `installer_mask`).
    pub fn resolved_source(&self) -> Result<SourceConfig, String> {
        if let Some(source) = &self.source {
            return Ok(source.clone());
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
            installer_exclude: self.installer_exclude.clone(),
        })
    }

    /// Возвращает краткую подпись источника для отображения в карточке UI и поиска.
    pub fn source_label(&self) -> String {
        match self.resolved_source() {
            Ok(SourceConfig::Github { repo, .. }) => repo,
            Ok(
                SourceConfig::TextFeed {
                    url,
                    allowed_hosts,
                    ..
                }
                | SourceConfig::HttpRedirect {
                    url,
                    allowed_hosts,
                    ..
                },
            ) => pick_display_host(&url, &allowed_hosts),
            Err(_) => self.repo.clone().unwrap_or_default(),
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
        match &self.source {
            Some(SourceConfig::Github { installer_mask, .. }) => Some(installer_mask.as_str()),
            Some(SourceConfig::TextFeed { .. } | SourceConfig::HttpRedirect { .. }) => None,
            None => Some(self.installer_mask.as_str()),
        }
    }
}

fn pick_display_host(url: &str, allowed_hosts: &[String]) -> String {
    let parsed_host = Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default();

    if let Some(base) = allowed_hosts
        .iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty() && !parsed_host.is_empty() && parsed_host.ends_with(h))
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
/// (рядом с exe или в каталоге проекта) либо из встроенного fallback.
pub fn load_apps_config() -> Result<Vec<AppConfig>, String> {
    let (source_label, raw_json) = match read_external_apps_json()? {
        Some((path, content)) => (format!("внешний файл {}", path.display()), content),
        None => ("встроенный apps.json".to_string(), EMBEDDED_APPS_JSON.to_string()),
    };

    let apps = parse_and_validate_apps(&raw_json).inspect_err(|err| {
        logger::log_line(&format!("Ошибка разбора {source_label}: {err}"));
    })?;

    logger::log_line(&format!(
        "Загружен {source_label}: программ в каталоге {}",
        apps.len()
    ));

    Ok(apps)
}

/// Находит конфигурацию конкретной программы по её `id` (с учётом секретного каталога при `include_secret = true`).
pub fn find_app_config(app_id: &str, include_secret: bool) -> Result<AppConfig, String> {
    let apps = load_visible_apps(include_secret)?;
    apps.into_iter()
        .find(|app| app.id == app_id)
        .ok_or_else(|| format!("Программа с идентификатором \"{app_id}\" не найдена в каталоге"))
}

/// Загружает основной каталог программ и (при разблокированном промокоде) встроенный секретный каталог.
pub fn load_visible_apps(include_secret: bool) -> Result<Vec<AppConfig>, String> {
    let mut apps = load_apps_config()?;
    if include_secret {
        apps.extend(load_secret_apps_config()?);
    }
    Ok(apps)
}

/// Встроенный секретный каталог (зашит строго в Rust-коде, не попадает во внешний `apps.json`).
pub fn load_secret_apps_config() -> Result<Vec<AppConfig>, String> {
    let mut secret_apps = build_secret_catalog();
    let mut seen_ids = HashSet::with_capacity(secret_apps.len());
    for (idx, app) in secret_apps.iter_mut().enumerate() {
        app.is_secret = true;
        validate_and_normalize_app(idx + 1, app, &mut seen_ids)?;
    }
    Ok(secret_apps)
}

fn make_secret_github_app(
    id: &str,
    name: &str,
    category: &str,
    description: &str,
    registry_patterns: &[&str],
    process_name: &str,
    repo: &str,
    installer_mask: &str,
    install_mode: InstallMode,
) -> AppConfig {
    AppConfig {
        id: id.to_string(),
        name: name.to_string(),
        category: category.to_string(),
        description: description.to_string(),
        registry_patterns: registry_patterns.iter().map(|s| (*s).to_string()).collect(),
        registry_pattern: None,
        process_name: process_name.to_string(),
        repo: Some(repo.to_string()),
        installer_mask: installer_mask.to_string(),
        installer_exclude: Vec::new(),
        silent_args: Vec::new(),
        install_mode: Some(install_mode),
        homepage_url: None,
        source: None,
        is_secret: true,
    }
}

fn build_secret_catalog() -> Vec<AppConfig> {
    vec![
        make_secret_github_app(
            "secret-derevnya-za-1-rubl",
            "Деревня за 1 рубль",
            "Игры",
            "Секретная авторская игра в честь 1 000 просмотров",
            &[],
            "DerevnyaZa1Rubl.exe",
            "qpwqp069-sys/DerevnyaZa1Rubl",
            "DerevnyaZa1Rubl*.exe",
            InstallMode::Download,
        ),
        make_secret_github_app(
            "secret-osu-lazer",
            "osu!lazer",
            "Игры",
            "Опенсорсная ритм-игра",
            &["osu!*", "osu!(lazer)*", "osulazer*"],
            "osu!.exe",
            "ppy/osu",
            "install.exe",
            InstallMode::Interactive,
        ),
        make_secret_github_app(
            "secret-lively-wallpaper",
            "Lively Wallpaper",
            "Утилиты",
            "Бесплатные живые обои для рабочего стола Windows",
            &["Lively Wallpaper*"],
            "Lively.exe",
            "lively-community/lively",
            "lively_setup_*.exe",
            InstallMode::Interactive,
        ),
        make_secret_github_app(
            "secret-supertuxkart",
            "SuperTuxKart",
            "Игры",
            "Весёлые 3D-гонки в стиле Mario Kart",
            &["SuperTuxKart*"],
            "supertuxkart.exe",
            "supertuxkart/stk-code",
            "SuperTuxKart-*-installer-x86_64.exe",
            InstallMode::Interactive,
        ),
        make_secret_github_app(
            "secret-luanti",
            "Luanti (Minetest)",
            "Игры",
            "Открытая воксельная песочница с поддержкой модов",
            &["Luanti*", "Minetest*"],
            "luanti.exe",
            "luanti-org/luanti",
            "luanti-*.exe",
            InstallMode::Interactive,
        ),
        make_secret_github_app(
            "secret-openra",
            "OpenRA",
            "Игры",
            "Классические стратегии Red Alert, C&C и Dune 2000 на современном движке",
            &["OpenRA*"],
            "OpenRA.exe",
            "OpenRA/OpenRA",
            "OpenRA-release-*-x64.exe",
            InstallMode::Interactive,
        ),
    ]
}

fn read_external_apps_json() -> Result<Option<(PathBuf, String)>, String> {
    read_external_from_paths(&candidate_config_paths())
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

fn candidate_config_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(dir) = exe_path.parent() {
            paths.push(dir.join("apps.json"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        paths.push(cwd.join("apps.json"));
        if let Some(parent) = cwd.parent() {
            paths.push(parent.join("apps.json"));
        }
    }
    paths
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
    if app.name.trim().is_empty() {
        return Err(format!("В записи \"{}\" не указано название", app.id));
    }
    if app.category.trim().is_empty() {
        return Err(format!("В записи \"{}\" не указана категория", app.id));
    }
    if app.description.trim().is_empty() {
        return Err(format!("В записи \"{}\" не указано описание", app.id));
    }

    normalize_registry_patterns(app)?;
    let mode = app.effective_install_mode();
    if mode != InstallMode::Download && app.process_name.trim().is_empty() {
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
    let mut normalized_patterns: Vec<String> = app
        .registry_patterns
        .iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    if let Some(single) = app.registry_pattern.as_deref() {
        let trimmed = single.trim();
        if !trimmed.is_empty() && !normalized_patterns.iter().any(|p| p == trimmed) {
            normalized_patterns.push(trimmed.to_string());
        }
    }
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
            ..
        } => {
            if !is_valid_repo(repo) {
                return Err(format!(
                    "В записи \"{}\" некорректный формат repo (ожидается owner/repo): \"{repo}\"",
                    app.id
                ));
            }
            if installer_mask.trim().is_empty() {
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
        SourceConfig::HttpRedirect {
            url,
            version_regex,
            download_url_template,
            allow_mirror_redirects,
            sha256_url_template,
            sha256_regex,
            allowed_hosts,
            ..
        } => {
            validate_http_feed_source(
                &app.id,
                url,
                version_regex,
                None,
                download_url_template.as_deref(),
                *allow_mirror_redirects,
                sha256_url_template.as_deref(),
                sha256_regex.as_deref(),
                allowed_hosts,
            )?;
            if download_url_template
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
            {
                return Err(format!(
                    "В записи \"{}\" для источника http_redirect требуется download_url_template",
                    app.id
                ));
            }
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
    let normalized_hosts: Vec<String> = allowed_hosts
        .iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .collect();
    if normalized_hosts.is_empty() {
        return Err(format!(
            "В записи \"{app_id}\" не указаны allowed_hosts для внешнего источника"
        ));
    }
    for host in &normalized_hosts {
        if host.contains('/') || host.contains(char::is_whitespace) {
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

fn is_valid_repo(repo: &str) -> bool {
    let trimmed = repo.trim();
    let mut parts = trimmed.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(name), None) => {
            !owner.is_empty()
                && !name.is_empty()
                && !owner.contains(char::is_whitespace)
                && !name.contains(char::is_whitespace)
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
        assert!(wildcard_match("Playnite*.exe", "Playnite1066.exe"));
        assert!(!wildcard_match("Playnite*.exe", "1065to1066.exe"));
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
    fn secret_catalog_is_valid_isolated_and_non_overlapping() -> Result<(), String> {
        let regular = parse_and_validate_apps(EMBEDDED_APPS_JSON)?;
        let secret = load_secret_apps_config()?;

        assert_eq!(secret.len(), 6);
        assert!(regular.iter().all(|a| !a.is_secret));
        assert!(secret.iter().all(|a| a.is_secret));

        let regular_ids: HashSet<&str> = regular.iter().map(|a| a.id.as_str()).collect();
        let regular_repos: HashSet<String> = regular
            .iter()
            .filter_map(|a| a.repo.as_deref().map(|r| r.to_ascii_lowercase()))
            .collect();

        for app in &secret {
            assert!(
                !regular_ids.contains(app.id.as_str()),
                "duplicate secret id: {}",
                app.id
            );
            if let Some(repo) = app.repo.as_deref() {
                assert!(
                    !regular_repos.contains(&repo.to_ascii_lowercase()),
                    "duplicate secret repo: {repo}"
                );
            }
            assert!(app.resolve_homepage_url().starts_with("https://github.com/"));
        }

        // Проверяем реальные имена ассетов секретных приложений.
        let derevnya = &secret[0];
        assert_eq!(derevnya.effective_install_mode(), InstallMode::Download);
        assert!(matches_asset_mask(&derevnya.installer_mask, &derevnya.installer_exclude, "DerevnyaZa1Rubl.exe"));

        let osu = &secret[1];
        assert_eq!(osu.effective_install_mode(), InstallMode::Interactive);
        assert!(matches_asset_mask(&osu.installer_mask, &osu.installer_exclude, "install.exe"));

        let lively = &secret[2];
        assert!(matches_asset_mask(&lively.installer_mask, &lively.installer_exclude, "lively_setup_x86_full_v2210.exe"));

        let stk = &secret[3];
        assert!(matches_asset_mask(&stk.installer_mask, &stk.installer_exclude, "SuperTuxKart-1.5-installer-x86_64.exe"));

        let luanti = &secret[4];
        assert!(matches_asset_mask(&luanti.installer_mask, &luanti.installer_exclude, "luanti-5.18.1.exe"));

        let openra = &secret[5];
        assert!(matches_asset_mask(&openra.installer_mask, &openra.installer_exclude, "OpenRA-release-20250330-x64.exe"));

        Ok(())
    }
}
