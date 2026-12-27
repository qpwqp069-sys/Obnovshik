use crate::config::AppConfig;
use crate::logger;
use crate::uninstaller::parse_windows_command_line;
use crate::version::{normalize_version, NormalizedVersion};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use winreg::enums::{
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, RegType,
};
use winreg::{RegKey, HKEY};

const DEEP_SEARCH_COMMON_SUBDIRS: &[&str] = &[
    "bin",
    r"bin\64bit",
    r"bin\x64",
    r"bin\win64",
    "x64",
    "app",
    "cmd",
];
const DEEP_SEARCH_MAX_DEPTH: usize = 3;
const DEEP_SEARCH_MAX_DIRS: usize = 64;
const SKIPPED_DEEP_SEARCH_DIRS: &[&str] = &[
    "locales",
    "lang",
    "langs",
    "translations",
    "docs",
    "doc",
    "help",
    "cache",
    "plugins",
    "__pycache__",
    "node_modules",
];
const MAX_VERSION_INFO_BYTES: u32 = 16 * 1024 * 1024;
const MAX_ACCESS_DENIED_SUBKEY_LOGS: usize = 5;

/// Информация об установленной программе из реестра Windows.
#[derive(Debug, Clone)]
pub struct InstalledAppInfo {
    pub display_version: String,
    pub source_hive: &'static str,
    pub subkey_name: String,
    pub uninstall_string: Option<String>,
    pub quiet_uninstall_string: Option<String>,
    pub is_windows_installer: bool,
    pub install_location: Option<PathBuf>,
    priority: u8,
    normalized: Option<NormalizedVersion>,
}

impl InstalledAppInfo {
    /// Проверяет, присутствуют ли в реестре команды для удаления программы.
    pub fn can_uninstall(&self) -> bool {
        self.quiet_uninstall_string
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self
                .uninstall_string
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }

    #[cfg(test)]
    pub(crate) fn for_uninstall_test(
        subkey_name: &str,
        uninstall_string: Option<&str>,
        quiet_uninstall_string: Option<&str>,
        is_windows_installer: bool,
    ) -> Self {
        Self {
            display_version: "1.0.0".to_string(),
            source_hive: "HKLM (64-bit)",
            subkey_name: subkey_name.to_string(),
            uninstall_string: uninstall_string.map(str::to_string),
            quiet_uninstall_string: quiet_uninstall_string.map(str::to_string),
            is_windows_installer,
            install_location: None,
            priority: 3,
            normalized: None,
        }
    }
}

struct RegistryRoot {
    hive: HKEY,
    subkey: &'static str,
    label: &'static str,
    flags: u32,
    priority: u8,
}

const UNINSTALL_ROOTS: &[RegistryRoot] = &[
    RegistryRoot {
        hive: HKEY_LOCAL_MACHINE,
        subkey: r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        label: "HKLM (64-bit)",
        flags: KEY_READ | KEY_WOW64_64KEY,
        priority: 3,
    },
    RegistryRoot {
        hive: HKEY_LOCAL_MACHINE,
        subkey: r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        label: "HKLM (WOW6432Node)",
        flags: KEY_READ | KEY_WOW64_32KEY,
        priority: 2,
    },
    RegistryRoot {
        hive: HKEY_CURRENT_USER,
        subkey: r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
        label: "HKCU",
        flags: KEY_READ | KEY_WOW64_64KEY,
        priority: 1,
    },
    RegistryRoot {
        hive: HKEY_CURRENT_USER,
        subkey: r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        label: "HKCU (WOW6432Node)",
        flags: KEY_READ | KEY_WOW64_32KEY,
        priority: 0,
    },
];

/// Сырые метаданные одной записи Uninstall для определения версии с fallback-цепочкой.
#[derive(Debug, Default)]
struct RegistryEntryMeta {
    display_name: String,
    display_version: Option<String>,
    version_str: Option<String>,
    version_dword: Option<String>,
    product_version: Option<String>,
    inno_app_version: Option<String>,
    version_major: Option<u32>,
    version_minor: Option<u32>,
    install_location: Option<String>,
    display_icon: Option<String>,
    uninstall_string: Option<String>,
    quiet_uninstall_string: Option<String>,
    windows_installer: Option<u32>,
}

/// Сканирует ветки `Uninstall` в HKLM и HKCU (включая `WOW6432Node`)
/// с поддержкой отмены по флагу `cancel_flag`.
pub fn scan_installed_apps_cancellable(
    apps: &[AppConfig],
    cancel_flag: &AtomicBool,
) -> Result<HashMap<String, InstalledAppInfo>, String> {
    let mut matches: HashMap<String, InstalledAppInfo> = HashMap::new();
    let mut drive_type_cache: HashMap<char, u32> = HashMap::new();
    let mut opened_any_root = false;
    let mut last_error: Option<String> = None;

    for root in UNINSTALL_ROOTS {
        if cancel_flag.load(Ordering::Relaxed) {
            logger::log_line("Сканирование реестра прервано по таймауту");
            return Err(
                "Сканирование реестра было прервано из-за превышения времени ожидания".to_string(),
            );
        }

        let root_started = Instant::now();
        logger::log_line(&format!("Реестр: начало сканирования {}", root.label));

        let base = RegKey::predef(root.hive);
        let uninstall_key = match base.open_subkey_with_flags(root.subkey, root.flags) {
            Ok(key) => {
                opened_any_root = true;
                key
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                logger::log_line(&format!("Реестр: ветка {} отсутствует (NotFound)", root.label));
                continue;
            }
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                let err_msg = format!(
                    "Отказ в доступе (AccessDenied) к ветке реестра {} ({}): {err}",
                    root.label, root.subkey
                );
                logger::log_line(&err_msg);
                last_error = Some(err_msg);
                continue;
            }
            Err(err) => {
                let err_msg = format!(
                    "Ошибка доступа к ветке реестра {} ({}): {err}",
                    root.label, root.subkey
                );
                logger::log_line(&err_msg);
                last_error = Some(err_msg);
                continue;
            }
        };

        let mut inspected_keys: usize = 0;
        let mut root_matches: usize = 0;
        let mut access_denied_logs: usize = 0;

        for subkey_name in uninstall_key.enum_keys().flatten() {
            if cancel_flag.load(Ordering::Relaxed) {
                logger::log_line(&format!(
                    "Реестр: прервано внутри ветки {} после {} ключей",
                    root.label, inspected_keys
                ));
                return Err(
                    "Сканирование реестра было прервано из-за превышения времени ожидания"
                        .to_string(),
                );
            }

            inspected_keys += 1;
            let entry = match uninstall_key.open_subkey_with_flags(&subkey_name, root.flags) {
                Ok(key) => key,
                Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                    if access_denied_logs < MAX_ACCESS_DENIED_SUBKEY_LOGS {
                        logger::log_line(&format!(
                            "Реестр: AccessDenied для подключа {}\\{}: {err}",
                            root.label, subkey_name
                        ));
                        access_denied_logs += 1;
                    }
                    continue;
                }
                Err(_) => continue,
            };

            // Фильтруем служебные системные компоненты и дочерние обновления.
            if entry.get_value::<u32, _>("SystemComponent").ok() == Some(1) {
                continue;
            }
            if entry
                .get_value::<String, _>("ParentKeyName")
                .ok()
                .is_some_and(|s| !s.trim().is_empty())
            {
                continue;
            }

            let Ok(raw_name) = entry.get_value::<String, _>("DisplayName") else {
                continue;
            };
            let display_name = raw_name.trim().to_string();
            if display_name.is_empty() {
                continue;
            }

            // СТРОГО: сначала проверяем совпадение с каталогом, и только для совпавших
            // читаем остальные поля и (при необходимости) локальные PE-метаданные.
            let matching_apps: Vec<&AppConfig> = apps
                .iter()
                .filter(|app| app.matches_display_name(&display_name))
                .collect();
            if matching_apps.is_empty() {
                continue;
            }

            let (version_str, version_dword) = read_registry_version_field(&entry);

            let meta = RegistryEntryMeta {
                display_name,
                display_version: clean_optional_string(
                    entry.get_value::<String, _>("DisplayVersion").ok(),
                ),
                version_str,
                version_dword,
                product_version: clean_optional_string(
                    entry.get_value::<String, _>("ProductVersion").ok(),
                ),
                inno_app_version: clean_optional_string(
                    entry.get_value::<String, _>("Inno Setup: App Version").ok(),
                ),
                version_major: entry.get_value::<u32, _>("VersionMajor").ok(),
                version_minor: entry.get_value::<u32, _>("VersionMinor").ok(),
                install_location: entry.get_value::<String, _>("InstallLocation").ok(),
                display_icon: entry.get_value::<String, _>("DisplayIcon").ok(),
                uninstall_string: clean_optional_string(
                    entry.get_value::<String, _>("UninstallString").ok(),
                ),
                quiet_uninstall_string: clean_optional_string(
                    entry.get_value::<String, _>("QuietUninstallString").ok(),
                ),
                windows_installer: entry.get_value::<u32, _>("WindowsInstaller").ok(),
            };

            let safe_install_location = resolve_safe_install_location(&meta);

            for app in matching_apps {
                let (display_version, normalized) = resolve_version_from_entry_cached(
                    &meta,
                    &app.process_name,
                    cancel_flag,
                    &mut drive_type_cache,
                );
                root_matches += 1;

                let candidate = InstalledAppInfo {
                    display_version,
                    normalized,
                    source_hive: root.label,
                    subkey_name: subkey_name.clone(),
                    uninstall_string: meta.uninstall_string.clone(),
                    quiet_uninstall_string: meta.quiet_uninstall_string.clone(),
                    is_windows_installer: meta.windows_installer == Some(1),
                    install_location: safe_install_location.clone(),
                    priority: root.priority,
                };

                let replace = match matches.get(&app.id) {
                    Some(existing) => is_better_candidate(&candidate, existing),
                    None => true,
                };
                if replace {
                    matches.insert(app.id.clone(), candidate);
                }
            }
        }

        logger::log_line(&format!(
            "Реестр: завершена ветка {} — ключей: {}, совпадений: {}, время: {} мс",
            root.label,
            inspected_keys,
            root_matches,
            root_started.elapsed().as_millis()
        ));
    }

    if !opened_any_root {
        if let Some(err) = last_error {
            return Err(err);
        }
        return Err("Не удалось открыть ни одну ветку реестра Uninstall".to_string());
    }

    Ok(matches)
}

fn read_registry_version_field(entry: &RegKey) -> (Option<String>, Option<String>) {
    let Ok(raw) = entry.get_raw_value("Version") else {
        return (None, None);
    };

    match raw.vtype {
        RegType::REG_DWORD if raw.bytes.len() == 4 => {
            let packed = u32::from_le_bytes([raw.bytes[0], raw.bytes[1], raw.bytes[2], raw.bytes[3]]);
            let formatted = decode_msi_packed_version(packed);
            (None, formatted)
        }
        RegType::REG_SZ | RegType::REG_EXPAND_SZ => {
            let s = entry
                .get_value::<String, _>("Version")
                .ok()
                .and_then(|v| clean_optional_string(Some(v)));
            (s, None)
        }
        _ => (None, None),
    }
}

fn decode_msi_packed_version(packed: u32) -> Option<String> {
    let major = (packed >> 24) & 0xFF;
    let minor = (packed >> 16) & 0xFF;
    let build = packed & 0xFFFF;
    if major == 0 && minor == 0 && build == 0 {
        return None;
    }
    Some(format!("{major}.{minor}.{build}"))
}

fn is_zero_version(norm: &NormalizedVersion) -> bool {
    norm.parts.iter().all(|&p| p == 0)
}

fn resolve_safe_install_location(meta: &RegistryEntryMeta) -> Option<PathBuf> {
    clean_install_dir(meta.install_location.as_deref()).or_else(|| extract_uninstall_exe_dir(meta))
}

#[cfg(test)]
fn resolve_version_from_entry(
    meta: &RegistryEntryMeta,
    process_name: &str,
    cancel_flag: &AtomicBool,
) -> (String, Option<NormalizedVersion>) {
    let mut cache = HashMap::new();
    resolve_version_from_entry_cached(meta, process_name, cancel_flag, &mut cache)
}

/// Пытается определить установленную версию в порядке приоритета:
/// 1) `DisplayVersion`, затем `Version` (строка/DWORD), `ProductVersion`, `Inno Setup: App Version` (отсеивая `0.0.0.0`)
/// 2) Глубокий поиск `.exe` на локальном жёстком диске (`DRIVE_FIXED`) и чтение PE-версии (`VS_FIXEDFILEINFO` + `StringFileInfo`)
/// 3) Версия из `DisplayName` (например `BCUninstaller 6.3.0.0`, `LocalSend, версия 1.19.0`)
/// 4) `VersionMajor` / `VersionMinor`
/// 5) Сырое нечисловое строковое поле версии или fallback `"неизвестно"`
fn resolve_version_from_entry_cached(
    meta: &RegistryEntryMeta,
    process_name: &str,
    cancel_flag: &AtomicBool,
    drive_type_cache: &mut HashMap<char, u32>,
) -> (String, Option<NormalizedVersion>) {
    let string_fields = [
        meta.display_version.as_deref(),
        meta.version_str.as_deref(),
        meta.product_version.as_deref(),
        meta.inno_app_version.as_deref(),
        meta.version_dword.as_deref(),
    ];

    for raw_ver in string_fields.into_iter().flatten() {
        let trimmed = raw_ver.trim();
        if !trimmed.is_empty() {
            if let Ok(norm) = normalize_version(trimmed) {
                if !is_zero_version(&norm) {
                    return (norm.clean.clone(), Some(norm));
                }
            }
        }
    }

    if let Some((ver_str, norm)) =
        read_exe_version_deep(meta, process_name, cancel_flag, drive_type_cache)
    {
        return (ver_str, Some(norm));
    }

    if let Some((ver_str, norm)) = extract_version_from_display_name(&meta.display_name) {
        return (ver_str, Some(norm));
    }

    if let Some(major) = meta.version_major {
        let minor = meta.version_minor.unwrap_or(0);
        if major > 0 || minor > 0 {
            let ver_str = format!("{major}.{minor}");
            if let Ok(norm) = normalize_version(&ver_str) {
                return (norm.clean.clone(), Some(norm));
            }
        }
    }

    for raw_ver in string_fields.into_iter().flatten() {
        let trimmed = raw_ver.trim();
        if !trimmed.is_empty() {
            if let Ok(norm) = normalize_version(trimmed) {
                if is_zero_version(&norm) {
                    continue;
                }
            }
            return (trimmed.to_string(), None);
        }
    }

    ("неизвестно".to_string(), None)
}

fn is_version_noise_prev_token(lower: &str) -> bool {
    matches!(
        lower,
        ".net"
            | "net"
            | "dotnet"
            | "sp"
            | "kb"
            | "x64"
            | "x86"
            | "win32"
            | "win64"
            | "framework"
            | "runtime"
            | "sdk"
            | "redistributable"
            | "redist"
            | "visual"
            | "c++"
            | "vc"
            | "directx"
            | "qt"
            | "gtk"
            | "python"
            | "java"
            | "jdk"
            | "jre"
            | "msvc"
    )
}

/// Извлекает токен версии с точкой из `DisplayName` (предпочитая версию ближе к концу строки),
/// игнорируя ложные числа вроде `.NET 4.8`, `x64`, `Win32`, `SP` и корректно обрабатывая `v2-3.4.5`.
fn extract_version_from_display_name(display_name: &str) -> Option<(String, NormalizedVersion)> {
    let mut best: Option<(String, NormalizedVersion)> = None;
    let mut prev_lower = String::new();

    for raw_token in display_name.split(|c: char| {
        c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | ';')
    }) {
        let ctx_clean = raw_token
            .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';'))
            .to_ascii_lowercase();
        if ctx_clean.is_empty() {
            continue;
        }

        let skip_as_noise = is_version_noise_prev_token(&prev_lower);
        let token = raw_token
            .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-' && c != '_')
            .trim_end_matches('.');

        if !skip_as_noise && token.contains('.') {
            if let Some(parsed) = parse_display_name_version_token(token) {
                best = Some(parsed);
            }
        }

        prev_lower = ctx_clean;
    }

    best
}

fn parse_display_name_version_token(token: &str) -> Option<(String, NormalizedVersion)> {
    // Для токенов вида `v2-3.4.5` (где слева от `-` нет точки, а справа есть точка с цифрами)
    // берём настоящую версию после `-`, чтобы не обрезать до `2`.
    if let Some((left, right)) = token.split_once('-') {
        let left_digits = left.trim_start_matches(['v', 'V']);
        let left_has_dot = left.contains('.');
        let right_has_dot = right.contains('.');
        let left_is_short_gen = !left_has_dot
            && !left_digits.is_empty()
            && left_digits.chars().all(|c| c.is_ascii_digit());
        if left_is_short_gen && right_has_dot {
            if let Ok(norm) = normalize_version(right) {
                if !is_zero_version(&norm) {
                    return Some((norm.clean.clone(), norm));
                }
            }
        }
    }

    if let Ok(norm) = normalize_version(token) {
        if !is_zero_version(&norm) {
            return Some((norm.clean.clone(), norm));
        }
    }

    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalExeCheck {
    ValidFile,
    MissingOrDir,
    UnsafeOrRemote,
}

fn normalize_path_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    let without_verbatim = strip_local_verbatim_prefix(trimmed).replace('/', "\\");
    let mut stack: Vec<String> = Vec::new();
    let mut prefix: Option<String> = None;

    for comp in Path::new(&without_verbatim).components() {
        match comp {
            Component::Prefix(p) => {
                prefix = Some(p.as_os_str().to_string_lossy().to_lowercase());
            }
            Component::RootDir => {}
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = stack.pop();
            }
            Component::Normal(part) => {
                let seg = part.to_string_lossy().to_lowercase();
                if !seg.is_empty() {
                    stack.push(seg);
                }
            }
        }
    }

    let mut out = String::new();
    if let Some(p) = prefix {
        out.push_str(&p);
    }
    for seg in stack {
        if !out.is_empty() && !out.ends_with('\\') {
            out.push('\\');
        }
        out.push_str(&seg);
    }

    out.trim_end_matches('\\').to_string()
}

fn strip_local_verbatim_prefix(path: &str) -> &str {
    if path.starts_with(r"\\?\UNC\") || path.starts_with(r"\\?\unc\") {
        return path;
    }
    path.strip_prefix(r"\\?\").unwrap_or(path)
}

fn push_unique_path(list: &mut Vec<PathBuf>, seen: &mut HashSet<String>, path: PathBuf) {
    let key = normalize_path_key(&path);
    if !key.is_empty() && seen.insert(key) {
        list.push(path);
    }
}

fn try_read_safe_pe_version(
    path: &Path,
    drive_type_cache: &mut HashMap<char, u32>,
) -> Option<(String, NormalizedVersion)> {
    match check_local_fixed_exe_path_cached(path, drive_type_cache) {
        LocalExeCheck::ValidFile => {
            if let Some(ver) = read_pe_file_version(path) {
                if let Ok(norm) = normalize_version(&ver) {
                    if !is_zero_version(&norm) {
                        logger::log_line(&format!(
                            "Извлечена PE-версия {} из {}",
                            norm.clean,
                            path.display()
                        ));
                        return Some((norm.clean.clone(), norm));
                    }
                }
            }
            None
        }
        LocalExeCheck::MissingOrDir => None,
        LocalExeCheck::UnsafeOrRemote => {
            logger::log_line(&format!(
                "Пропущено чтение PE-версии для небезопасного/нелокального пути: {}",
                path.display()
            ));
            None
        }
    }
}

/// Раскрывает переменные среды вида `%VAR%` (например, из `REG_EXPAND_SZ`)
/// через Win32 `ExpandEnvironmentStringsW` (с безопасным fallback на не-Windows).
#[cfg(windows)]
pub(crate) fn expand_env_vars(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_string();
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn ExpandEnvironmentStringsW(lpsrc: *const u16, lpdst: *mut u16, nsize: u32) -> u32;
    }

    const MAX_EXPANDED_UTF16: u32 = 65_536;

    let src: Vec<u16> = raw.encode_utf16().chain(std::iter::once(0)).collect();
    let mut cap: u32 = 0;

    for _ in 0..2 {
        // SAFETY: `src` null-terminated; при `lpdst = null` и `nsize = 0` возвращается нужный размер.
        let required = unsafe {
            ExpandEnvironmentStringsW(src.as_ptr(), std::ptr::null_mut(), 0)
        };
        if required == 0 || required > MAX_EXPANDED_UTF16 {
            return raw.to_string();
        }
        cap = cap.max(required);
        let mut buf = vec![0u16; cap as usize];
        // SAFETY: `buf` имеет размер `cap`, достаточный для `ExpandEnvironmentStringsW`.
        let written = unsafe { ExpandEnvironmentStringsW(src.as_ptr(), buf.as_mut_ptr(), cap) };
        if written == 0 {
            return raw.to_string();
        }
        if written <= cap {
            let len = buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or((written as usize).saturating_sub(1));
            return String::from_utf16_lossy(&buf[..len]);
        }
        cap = written;
    }

    raw.to_string()
}

#[cfg(not(windows))]
pub(crate) fn expand_env_vars(raw: &str) -> String {
    expand_env_vars_with(raw, |key| {
        std::env::vars().find_map(|(k, v)| k.eq_ignore_ascii_case(key).then_some(v))
    })
}

#[cfg_attr(windows, allow(dead_code))]
fn expand_env_vars_with<F>(raw: &str, lookup: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    if !raw.contains('%') {
        return raw.to_string();
    }

    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 1..];
        let Some(end) = after_start.find('%') else {
            out.push('%');
            out.push_str(after_start);
            return out;
        };
        let var_name = &after_start[..end];
        let is_valid_name = !var_name.is_empty()
            && !var_name
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '\\' | '/' | '"' | ':'));
        if is_valid_name {
            if let Some(val) = lookup(var_name) {
                out.push_str(&val);
                rest = &after_start[end + 1..];
                continue;
            }
        }
        // Оставляем закрывающий `%` во входном буфере, чтобы не съедать открывающий `%`
        // следующей переменной в строках вроде `"100% %ProgramFiles%"` и `"%UNKNOWN%%ProgramFiles%"`.
        out.push('%');
        out.push_str(var_name);
        rest = &after_start[end..];
    }
    out.push_str(rest);
    out
}

/// Проверяет, что `InstallLocation` указывает на безопасный локальный каталог конкретной программы,
/// а не на корень диска (`C:\`), `C:\Program Files`, `C:\Program Files (x86)`, `C:\Windows` или `ProgramData\Package Cache`.
pub(crate) fn is_safe_install_location(path: &Path) -> bool {
    let Some((_, cleaned)) = parse_local_drive_path(path) else {
        return false;
    };
    let norm = normalize_path_key(Path::new(cleaned));
    if norm.is_empty() {
        return false;
    }

    // Корень диска (`c:`).
    let bytes = norm.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }

    let drive = bytes[0] as char;
    let exact_blocked_static = [
        format!("{drive}:\\windows"),
        format!("{drive}:\\windows\\system32"),
        format!("{drive}:\\windows\\syswow64"),
        format!("{drive}:\\program files"),
        format!("{drive}:\\program files (x86)"),
        format!("{drive}:\\programdata"),
        format!("{drive}:\\users"),
    ];
    if exact_blocked_static.iter().any(|b| norm == *b) {
        return false;
    }

    for var in [
        "SystemRoot",
        "WINDIR",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "ProgramData",
    ] {
        if let Some(val) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let env_norm = normalize_path_key(Path::new(&val));
            if !env_norm.is_empty() && norm == env_norm {
                return false;
            }
            if var == "ProgramData" && !env_norm.is_empty() {
                let pkg_cache = format!("{env_norm}\\package cache");
                if norm == pkg_cache || norm.starts_with(&format!("{pkg_cache}\\")) {
                    return false;
                }
            }
        }
    }

    let pkg_cache_static = format!("{drive}:\\programdata\\package cache");
    if norm == pkg_cache_static || norm.starts_with(&format!("{pkg_cache_static}\\")) {
        return false;
    }

    true
}

fn clean_install_dir(raw: Option<&str>) -> Option<PathBuf> {
    let expanded = raw
        .map(|s| s.trim().trim_matches('"').trim())
        .filter(|s| !s.is_empty())
        .map(expand_env_vars)?;
    let path = PathBuf::from(strip_local_verbatim_prefix(&expanded));
    is_safe_install_location(&path).then_some(path)
}

fn extract_uninstall_exe_dir(meta: &RegistryEntryMeta) -> Option<PathBuf> {
    for raw_cmd in [
        meta.quiet_uninstall_string.as_deref(),
        meta.uninstall_string.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let Ok(parsed) = parse_windows_command_line(raw_cmd) else {
            continue;
        };
        let exe_path = PathBuf::from(expand_env_vars(&parsed.program));
        let exe_name = exe_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(
            exe_name.as_str(),
            "msiexec"
                | "msiexec.exe"
                | "steam.exe"
                | "cmd.exe"
                | "powershell.exe"
                | "pwsh.exe"
                | "rundll32.exe"
                | "explorer.exe"
                | "wscript.exe"
                | "cscript.exe"
        ) {
            continue;
        }
        if let Some(parent) = exe_path.parent() {
            let parent_lower = parent.to_string_lossy().to_ascii_lowercase();
            if parent_lower.contains(r"\windows\system32")
                || parent_lower.contains(r"\windows\syswow64")
            {
                continue;
            }
            if !parent.as_os_str().is_empty() && is_safe_install_location(parent) {
                return Some(parent.to_path_buf());
            }
        }
    }
    None
}

fn lookup_app_paths_exe(process_name: &str) -> Vec<PathBuf> {
    let clean_proc = process_name.trim();
    if clean_proc.is_empty() {
        return Vec::new();
    }

    let roots = [
        (
            HKEY_LOCAL_MACHINE,
            format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{clean_proc}"),
            KEY_READ | KEY_WOW64_64KEY,
        ),
        (
            HKEY_LOCAL_MACHINE,
            format!(r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\App Paths\{clean_proc}"),
            KEY_READ | KEY_WOW64_32KEY,
        ),
        (
            HKEY_CURRENT_USER,
            format!(r"Software\Microsoft\Windows\CurrentVersion\App Paths\{clean_proc}"),
            KEY_READ | KEY_WOW64_64KEY,
        ),
    ];

    let mut out = Vec::new();
    for (hive, subkey, flags) in roots {
        let base = RegKey::predef(hive);
        let Ok(key) = base.open_subkey_with_flags(&subkey, flags) else {
            continue;
        };
        if let Ok(default_val) = key.get_value::<String, _>("") {
            let trimmed = default_val.trim().trim_matches('"');
            if !trimmed.is_empty() {
                out.push(PathBuf::from(expand_env_vars(trimmed)));
            }
        }
        if let Ok(path_dir) = key.get_value::<String, _>("Path") {
            for part in path_dir.split(';') {
                let trimmed_dir = part.trim().trim_matches('"');
                if !trimmed_dir.is_empty() {
                    out.push(PathBuf::from(expand_env_vars(trimmed_dir)).join(clean_proc));
                }
            }
        }
    }
    out
}

#[cfg(test)]
fn find_exe_in_nested_dirs(
    root_dir: &Path,
    process_name: &str,
    cancel_flag: &AtomicBool,
) -> Option<PathBuf> {
    let mut cache = HashMap::new();
    find_exe_in_nested_dirs_cached(root_dir, process_name, cancel_flag, &mut cache)
}

fn find_exe_in_nested_dirs_cached(
    root_dir: &Path,
    process_name: &str,
    cancel_flag: &AtomicBool,
    drive_type_cache: &mut HashMap<char, u32>,
) -> Option<PathBuf> {
    if process_name.trim().is_empty() || cancel_flag.load(Ordering::Relaxed) {
        return None;
    }

    if !is_safe_local_fixed_dir_cached(root_dir, drive_type_cache) {
        return None;
    }

    // 1. Быстрая проверка популярных подпапок (например `bin\64bit\obs64.exe` для Steam OBS Studio).
    for sub in DEEP_SEARCH_COMMON_SUBDIRS {
        if cancel_flag.load(Ordering::Relaxed) {
            return None;
        }
        let candidate = root_dir.join(sub).join(process_name);
        if check_local_fixed_exe_path_cached(&candidate, drive_type_cache)
            == LocalExeCheck::ValidFile
        {
            return Some(candidate);
        }
    }

    // 2. Ограниченный поиск в ширину без обхода симлинков, облачных папок и заведомо служебных подкаталогов.
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
    let mut visited_dirs = 0usize;

    if let Ok(entries) = std::fs::read_dir(root_dir) {
        for entry in entries.flatten() {
            if queue.len() >= DEEP_SEARCH_MAX_DIRS {
                break;
            }
            if is_safe_traversable_subdir(&entry) {
                queue.push_back((entry.path(), 1));
            }
        }
    }

    while let Some((dir, depth)) = queue.pop_front() {
        if cancel_flag.load(Ordering::Relaxed) || visited_dirs >= DEEP_SEARCH_MAX_DIRS {
            break;
        }
        visited_dirs += 1;

        let candidate = dir.join(process_name);
        if check_local_fixed_exe_path_cached(&candidate, drive_type_cache)
            == LocalExeCheck::ValidFile
        {
            return Some(candidate);
        }

        if depth < DEEP_SEARCH_MAX_DEPTH && visited_dirs + queue.len() < DEEP_SEARCH_MAX_DIRS {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    if visited_dirs + queue.len() >= DEEP_SEARCH_MAX_DIRS {
                        break;
                    }
                    if is_safe_traversable_subdir(&entry) {
                        queue.push_back((entry.path(), depth + 1));
                    }
                }
            }
        }
    }

    None
}

fn is_skipped_search_dir_name(name: &std::ffi::OsStr) -> bool {
    let lower = name.to_string_lossy().to_ascii_lowercase();
    SKIPPED_DEEP_SEARCH_DIRS.contains(&lower.as_str())
}

#[cfg(windows)]
fn is_safe_traversable_subdir(entry: &std::fs::DirEntry) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT,
    };

    let Ok(ft) = entry.file_type() else {
        return false;
    };
    if !ft.is_dir() || ft.is_symlink() {
        return false;
    }
    if is_skipped_search_dir_name(&entry.file_name()) {
        return false;
    }

    let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
        return false;
    };
    let attrs = meta.file_attributes();
    let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
    let blocked = FILE_ATTRIBUTE_REPARSE_POINT
        | FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

    is_dir && (attrs & blocked) == 0
}

#[cfg(not(windows))]
fn is_safe_traversable_subdir(entry: &std::fs::DirEntry) -> bool {
    entry.file_type().is_ok_and(|ft| ft.is_dir() && !ft.is_symlink())
        && !is_skipped_search_dir_name(&entry.file_name())
}

fn read_exe_version_deep(
    meta: &RegistryEntryMeta,
    process_name: &str,
    cancel_flag: &AtomicBool,
    drive_type_cache: &mut HashMap<char, u32>,
) -> Option<(String, NormalizedVersion)> {
    let clean_proc = process_name.trim();
    let install_dir = clean_install_dir(meta.install_location.as_deref());
    let uninstall_dir = extract_uninstall_exe_dir(meta);

    let mut direct_candidates = Vec::new();
    let mut seen = HashSet::new();

    if let Some(dir) = &install_dir {
        if !clean_proc.is_empty() {
            push_unique_path(&mut direct_candidates, &mut seen, dir.join(clean_proc));
        }
    }

    if let Some(icon) = meta.display_icon.as_deref() {
        if let Some(icon_exe) = parse_exe_path_from_display_icon(icon) {
            let file_name = icon_exe
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.to_ascii_lowercase())
                .unwrap_or_default();
            if !file_name.starts_with("unins")
                && !matches!(
                    file_name.as_str(),
                    "uninstall.exe"
                        | "steam.exe"
                        | "maintenancetool.exe"
                        | "update.exe"
                        | "setup.exe"
                )
            {
                push_unique_path(&mut direct_candidates, &mut seen, icon_exe);
            }
        }
    }

    if let Some(dir) = &uninstall_dir {
        if !clean_proc.is_empty() {
            push_unique_path(&mut direct_candidates, &mut seen, dir.join(clean_proc));
        }
    }

    if !clean_proc.is_empty() {
        for app_path_exe in lookup_app_paths_exe(clean_proc) {
            push_unique_path(&mut direct_candidates, &mut seen, app_path_exe);
        }
    }

    for candidate in &direct_candidates {
        if let Some(found) = try_read_safe_pe_version(candidate, drive_type_cache) {
            return Some(found);
        }
    }

    if !clean_proc.is_empty() {
        let mut search_dirs = Vec::new();
        let mut seen_dirs = HashSet::new();
        if let Some(dir) = install_dir {
            push_unique_path(&mut search_dirs, &mut seen_dirs, dir);
        }
        if let Some(dir) = uninstall_dir {
            push_unique_path(&mut search_dirs, &mut seen_dirs, dir);
        }

        for root_dir in search_dirs {
            if let Some(nested_exe) =
                find_exe_in_nested_dirs_cached(&root_dir, clean_proc, cancel_flag, drive_type_cache)
            {
                if let Some(found) = try_read_safe_pe_version(&nested_exe, drive_type_cache) {
                    return Some(found);
                }
            }
        }
    }

    None
}

/// Проверяет синтаксическую безопасность пути и (на Windows) что он указывает на локальный
/// жёсткий диск (`DRIVE_FIXED`) и обычный не-облачный файл, исключая UNC/сетевые/съёмные носители
/// и любые reparse points на родительских каталогах.
pub(crate) fn is_safe_local_fixed_exe_path(path: &Path) -> bool {
    check_local_fixed_exe_path(path) == LocalExeCheck::ValidFile
}

pub(crate) fn check_local_fixed_exe_path(path: &Path) -> LocalExeCheck {
    let mut cache = HashMap::new();
    check_local_fixed_exe_path_cached(path, &mut cache)
}

fn check_local_fixed_exe_path_cached(
    path: &Path,
    drive_type_cache: &mut HashMap<char, u32>,
) -> LocalExeCheck {
    let Some((drive_letter, trimmed)) = parse_local_drive_path(path) else {
        return LocalExeCheck::UnsafeOrRemote;
    };
    is_fixed_local_file_status(drive_letter, trimmed, drive_type_cache)
}

fn is_safe_local_fixed_dir_cached(
    path: &Path,
    drive_type_cache: &mut HashMap<char, u32>,
) -> bool {
    let Some((drive_letter, trimmed)) = parse_local_drive_path(path) else {
        return false;
    };
    is_fixed_local_dir(drive_letter, trimmed, drive_type_cache)
}

fn contains_unexpanded_env_var(s: &str) -> bool {
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            return false;
        };
        let var = &after[..end];
        if !var.is_empty()
            && !var
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '\\' | '/' | '"' | ':'))
        {
            return true;
        }
        rest = &after[end..];
    }
    false
}

fn parse_local_drive_path(path: &Path) -> Option<(char, &str)> {
    let raw = path.to_str()?;
    let trimmed_raw = raw.trim();
    if trimmed_raw.is_empty() || trimmed_raw.contains('\0') {
        return None;
    }
    // Поддерживаем verbatim-пути вида `\\?\C:\...`, но строго отвергаем `\\?\UNC\...` и UNC `\\server\...`.
    let trimmed = if trimmed_raw.starts_with(r"\\?\UNC\") || trimmed_raw.starts_with(r"\\?\unc\") {
        return None;
    } else if let Some(stripped) = trimmed_raw.strip_prefix(r"\\?\") {
        stripped
    } else {
        trimmed_raw
    };

    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return None;
    }
    if contains_unexpanded_env_var(trimmed) {
        return None;
    }

    let bytes = trimmed.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        return None;
    }

    Some(((bytes[0] as char).to_ascii_uppercase(), trimmed))
}

#[cfg(windows)]
fn get_drive_type_cached(drive_letter: char, cache: &mut HashMap<char, u32>) -> u32 {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;

    if let Some(&cached) = cache.get(&drive_letter) {
        return cached;
    }
    let root_wide: Vec<u16> = format!("{drive_letter}:\\\0").encode_utf16().collect();
    // SAFETY: `root_wide` валидная UTF-16 строка с завершающим нулем.
    let drive_type = unsafe { GetDriveTypeW(root_wide.as_ptr()) };
    cache.insert(drive_letter, drive_type);
    drive_type
}

#[cfg(windows)]
fn has_blocked_ancestor_attributes(full_path: &str, blocked_flags: u32) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES};

    let mut cur = Path::new(full_path).parent();
    while let Some(dir) = cur {
        let dir_str = dir.to_string_lossy();
        if dir_str.is_empty() {
            break;
        }
        let wide: Vec<u16> = dir_str.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` null-terminated UTF-16 путь на локальном диске DRIVE_FIXED.
        let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
        if attrs == INVALID_FILE_ATTRIBUTES || (attrs & blocked_flags) != 0 {
            return true;
        }
        cur = dir.parent();
    }
    false
}

#[cfg(windows)]
fn is_fixed_local_file_status(
    drive_letter: char,
    full_path: &str,
    drive_type_cache: &mut HashMap<char, u32>,
) -> LocalExeCheck {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
        FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
    };
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;

    if get_drive_type_cached(drive_letter, drive_type_cache) != DRIVE_FIXED {
        return LocalExeCheck::UnsafeOrRemote;
    }

    let path_wide: Vec<u16> = full_path.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `path_wide` валидная UTF-16 строка с завершающим нулем на локальном диске DRIVE_FIXED.
    let attrs = unsafe { GetFileAttributesW(path_wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return LocalExeCheck::MissingOrDir;
    }

    // Отсекаем облачные заглушки и reparse points на самом файле и каждом родительском каталоге.
    let blocked_flags = FILE_ATTRIBUTE_REPARSE_POINT
        | FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    if (attrs & blocked_flags) != 0 {
        return LocalExeCheck::UnsafeOrRemote;
    }
    if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return LocalExeCheck::MissingOrDir;
    }
    if has_blocked_ancestor_attributes(full_path, blocked_flags) {
        return LocalExeCheck::UnsafeOrRemote;
    }

    LocalExeCheck::ValidFile
}

#[cfg(windows)]
fn is_fixed_local_dir(
    drive_letter: char,
    full_path: &str,
    drive_type_cache: &mut HashMap<char, u32>,
) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
        FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
    };
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;

    if get_drive_type_cached(drive_letter, drive_type_cache) != DRIVE_FIXED {
        return false;
    }

    let path_wide: Vec<u16> = full_path.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `path_wide` валидная UTF-16 строка с завершающим нулем на локальном диске DRIVE_FIXED.
    let attrs = unsafe { GetFileAttributesW(path_wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return false;
    }

    let blocked = FILE_ATTRIBUTE_REPARSE_POINT
        | FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

    if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 || (attrs & blocked) != 0 {
        return false;
    }
    !has_blocked_ancestor_attributes(full_path, blocked)
}

#[cfg(not(windows))]
fn is_fixed_local_file_status(
    _drive_letter: char,
    _full_path: &str,
    _drive_type_cache: &mut HashMap<char, u32>,
) -> LocalExeCheck {
    LocalExeCheck::UnsafeOrRemote
}

#[cfg(not(windows))]
fn is_fixed_local_dir(
    _drive_letter: char,
    _full_path: &str,
    _drive_type_cache: &mut HashMap<char, u32>,
) -> bool {
    false
}

fn parse_exe_path_from_display_icon(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Сначала снимаем внешние кавычки, а затем отрезаем суффикс `,N` даже если он оказался внутри кавычек
    // (например `"C:\Program Files\App\app.exe,0"`).
    let inner = if let Some(after_quote) = trimmed.strip_prefix('"') {
        after_quote.split('"').next().unwrap_or("").trim()
    } else {
        trimmed
    };

    let path_str = if let Some((left, right)) = inner.rsplit_once(',') {
        if right.trim().parse::<i32>().is_ok() {
            left.trim()
        } else {
            inner
        }
    } else {
        inner
    };

    let path = PathBuf::from(expand_env_vars(path_str));
    let is_exe = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));

    if is_exe {
        Some(path)
    } else {
        None
    }
}

#[cfg(windows)]
fn read_pe_file_version(path: &Path) -> Option<String> {
    use std::ffi::c_void;
    use std::mem::size_of;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO,
    };

    let wide_path: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mut dummy_handle = 0u32;
    // SAFETY: `wide_path` null-terminated; `dummy_handle` valid stack variable.
    let size = unsafe { GetFileVersionInfoSizeW(wide_path.as_ptr(), &mut dummy_handle) };
    if size == 0 || size > MAX_VERSION_INFO_BYTES {
        return None;
    }

    // Используем `Vec<u32>` для гарантированного 4-байтового выравнивания ресурса версии.
    let mut buffer: Vec<u32> = vec![0u32; (size as usize).div_ceil(4)];
    // SAFETY: `buffer` вмещает минимум `size` байт, что соответствует `GetFileVersionInfoSizeW`.
    let ok = unsafe {
        GetFileVersionInfoW(wide_path.as_ptr(), 0, size, buffer.as_mut_ptr().cast())
    };
    if ok == 0 {
        return None;
    }

    let mut fixed_version: Option<String> = None;
    let root_block: Vec<u16> = "\\\0".encode_utf16().collect();
    let mut info_ptr: *mut c_void = std::ptr::null_mut();
    let mut info_len = 0u32;

    // SAFETY: `buffer` содержит валидный ресурс версии; `info_ptr` указывает внутрь `buffer`.
    let queried = unsafe {
        VerQueryValueW(
            buffer.as_ptr().cast(),
            root_block.as_ptr(),
            &mut info_ptr,
            &mut info_len,
        )
    };

    if queried != 0 && !info_ptr.is_null() && (info_len as usize) >= size_of::<VS_FIXEDFILEINFO>() {
        // SAFETY: длина проверена, `read_unaligned` безопасен при любом выравнивании; `VS_FIXEDFILEINFO` POD.
        let fixed = unsafe { std::ptr::read_unaligned(info_ptr.cast::<VS_FIXEDFILEINFO>()) };
        if fixed.dwSignature == 0xFEEF_04BD {
            let (ms, ls) = if fixed.dwFileVersionMS != 0 || fixed.dwFileVersionLS != 0 {
                (fixed.dwFileVersionMS, fixed.dwFileVersionLS)
            } else {
                (fixed.dwProductVersionMS, fixed.dwProductVersionLS)
            };
            let major = (ms >> 16) & 0xFFFF;
            let minor = ms & 0xFFFF;
            let build = (ls >> 16) & 0xFFFF;
            let revision = ls & 0xFFFF;
            if major != 0 || minor != 0 || build != 0 || revision != 0 {
                fixed_version = Some(if revision == 0 {
                    format!("{major}.{minor}.{build}")
                } else {
                    format!("{major}.{minor}.{build}.{revision}")
                });
            }
        }
    }

    let should_try_string_info = match fixed_version.as_deref() {
        None => true,
        Some("1.0.0") => true,
        Some(_) => false,
    };

    if should_try_string_info {
        if let Some(str_ver) = read_pe_string_file_version(&buffer) {
            if fixed_version.as_deref() != Some("1.0.0") || str_ver != "1.0.0" {
                return Some(str_ver);
            }
        }
    }

    fixed_version
}

#[cfg(windows)]
fn read_pe_string_file_version(buffer: &[u32]) -> Option<String> {
    use std::ffi::c_void;
    use windows_sys::Win32::Storage::FileSystem::VerQueryValueW;

    let mut lang_cps: Vec<(u16, u16)> = Vec::new();
    let trans_block: Vec<u16> = "\\VarFileInfo\\Translation\0".encode_utf16().collect();
    let mut trans_ptr: *mut c_void = std::ptr::null_mut();
    let mut trans_len = 0u32;

    // SAFETY: `buffer` содержит валидный ресурс версии; читаем пары `(u16, u16)` через `read_unaligned`.
    let has_trans = unsafe {
        VerQueryValueW(
            buffer.as_ptr().cast(),
            trans_block.as_ptr(),
            &mut trans_ptr,
            &mut trans_len,
        )
    };
    if has_trans != 0 && !trans_ptr.is_null() && trans_len >= 4 {
        let count = (trans_len as usize) / 4;
        for i in 0..count.min(8) {
            // SAFETY: чтение в пределах `trans_len` байт.
            let pair_ptr = unsafe { trans_ptr.cast::<u8>().add(i * 4) };
            let lang = unsafe { std::ptr::read_unaligned(pair_ptr.cast::<u16>()) };
            let cp = unsafe { std::ptr::read_unaligned(pair_ptr.add(2).cast::<u16>()) };
            lang_cps.push((lang, cp));
        }
    }

    for fallback in [
        (0x0409, 0x04B0),
        (0x0409, 0x04E4),
        (0x0419, 0x04B0),
        (0x0400, 0x04B0),
        (0x0000, 0x04B0),
    ] {
        if !lang_cps.contains(&fallback) {
            lang_cps.push(fallback);
        }
    }

    for (lang, cp) in lang_cps {
        for field in ["ProductVersion", "FileVersion"] {
            let sub_block: Vec<u16> = format!("\\StringFileInfo\\{lang:04X}{cp:04X}\\{field}\0")
                .encode_utf16()
                .collect();
            let mut val_ptr: *mut c_void = std::ptr::null_mut();
            let mut val_len = 0u32;
            // SAFETY: `buffer` валиден; `sub_block` null-terminated.
            let ok = unsafe {
                VerQueryValueW(
                    buffer.as_ptr().cast(),
                    sub_block.as_ptr(),
                    &mut val_ptr,
                    &mut val_len,
                )
            };
            if ok == 0 || val_ptr.is_null() || val_len == 0 {
                continue;
            }
            let u16_count = (val_len as usize).min(256);
            let mut wide = vec![0u16; u16_count];
            // SAFETY: `val_ptr` указывает на `val_len` UTF-16 единиц внутри `buffer`; копирование снимает требования выравнивания.
            unsafe {
                std::ptr::copy_nonoverlapping(val_ptr.cast::<u8>(), wide.as_mut_ptr().cast::<u8>(), u16_count * 2);
            }
            let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
            let candidate = String::from_utf16_lossy(&wide[..end]).trim().to_string();
            if candidate.is_empty() {
                continue;
            }
            if let Ok(norm) = normalize_version(&candidate) {
                if !is_zero_version(&norm) {
                    return Some(norm.clean);
                }
            }
        }
    }

    None
}

#[cfg(not(windows))]
fn read_pe_file_version(_path: &Path) -> Option<String> {
    None
}

fn clean_optional_string(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn is_better_candidate(candidate: &InstalledAppInfo, existing: &InstalledAppInfo) -> bool {
    // Реальная запись с командой удаления всегда приоритетнее подкомпонента без деинсталлятора.
    match (candidate.can_uninstall(), existing.can_uninstall()) {
        (true, false) => return true,
        (false, true) => return false,
        _ => {}
    }

    match (&candidate.normalized, &existing.normalized) {
        (Some(cand_ver), Some(exist_ver)) => match cand_ver.cmp(exist_ver) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => candidate.priority > existing.priority,
        },
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => candidate.priority > existing.priority,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_real_bcu_entry_and_handles_missing_display_version() -> Result<(), String> {
        let app = AppConfig {
            id: "bcuninstaller".to_string(),
            name: "Bulk Crap Uninstaller".to_string(),
            category: "Утилиты".to_string(),
            description: "Описание".to_string(),
            registry_patterns: vec![
                "BCUninstaller*".to_string(),
                "Bulk Crap Uninstaller*".to_string(),
            ],
            registry_pattern: None,
            process_name: "BCUninstaller.exe".to_string(),
            extra_process_names: vec![],
            scoped_process_names: vec![],
            repo: Some("BCUninstaller/Bulk-Crap-Uninstaller".to_string()),
            installer_mask: "BCUninstaller_*_setup.exe".to_string(),
            installer_exclude: vec![],
            silent_args: vec![],
            install_mode: None,
            homepage_url: None,
            source: None,
        };

        let cancel = AtomicBool::new(false);
        assert!(app.matches_display_name("BCUninstaller 6.3.0.0"));
        let real_bcu = RegistryEntryMeta {
            display_name: "BCUninstaller 6.3.0.0".to_string(),
            display_version: Some("6.3.0.0".to_string()),
            version_major: Some(6),
            version_minor: Some(3),
            install_location: Some(r"C:\Program Files\BCUninstaller\".to_string()),
            display_icon: Some(r"C:\Program Files\BCUninstaller\BCUninstaller.exe".to_string()),
            ..Default::default()
        };
        let (ver, norm) = resolve_version_from_entry(&real_bcu, &app.process_name, &cancel);
        assert_eq!(ver, "6.3.0.0");
        assert_eq!(norm, Some(normalize_version("v6.3")?));

        let missing_disp_ver = RegistryEntryMeta {
            display_name: "BCUninstaller 6.3.0.0".to_string(),
            display_version: None,
            version_major: Some(6),
            version_minor: Some(3),
            install_location: None,
            display_icon: None,
            ..Default::default()
        };
        let (ver2, norm2) =
            resolve_version_from_entry(&missing_disp_ver, &app.process_name, &cancel);
        assert_eq!(ver2, "6.3.0.0");
        assert_eq!(norm2, Some(normalize_version("v6.3")?));

        let major_minor_only = RegistryEntryMeta {
            display_name: "Bulk Crap Uninstaller".to_string(),
            display_version: Some("   ".to_string()),
            version_major: Some(6),
            version_minor: Some(3),
            install_location: None,
            display_icon: None,
            ..Default::default()
        };
        let (ver3, norm3) =
            resolve_version_from_entry(&major_minor_only, &app.process_name, &cancel);
        assert_eq!(ver3, "6.3");
        assert_eq!(norm3, Some(normalize_version("v6.3")?));

        let zero_disp_ver = RegistryEntryMeta {
            display_name: "Bulk Crap Uninstaller".to_string(),
            display_version: Some("0.0.0.0".to_string()),
            version_major: Some(6),
            version_minor: Some(3),
            ..Default::default()
        };
        let (ver_zero, norm_zero) =
            resolve_version_from_entry(&zero_disp_ver, &app.process_name, &cancel);
        assert_eq!(ver_zero, "6.3");
        assert_eq!(norm_zero, Some(normalize_version("v6.3")?));

        let no_version_anywhere = RegistryEntryMeta {
            display_name: "Bulk Crap Uninstaller".to_string(),
            display_version: None,
            version_major: None,
            version_minor: None,
            install_location: None,
            display_icon: None,
            ..Default::default()
        };
        let (ver4, norm4) =
            resolve_version_from_entry(&no_version_anywhere, &app.process_name, &cancel);
        assert_eq!(ver4, "неизвестно");
        assert!(norm4.is_none());

        Ok(())
    }

    #[test]
    fn resolves_alternate_registry_version_fields_and_nested_steam_exe() -> Result<(), String> {
        let cancel = AtomicBool::new(false);
        let alt_field = RegistryEntryMeta {
            display_name: "Custom App".to_string(),
            display_version: None,
            version_str: Some("31.0.3".to_string()),
            ..Default::default()
        };
        let (ver, norm) = resolve_version_from_entry(&alt_field, "custom.exe", &cancel);
        assert_eq!(ver, "31.0.3");
        assert_eq!(norm, Some(normalize_version("31.0.3")?));

        assert_eq!(
            decode_msi_packed_version((2 << 24) | (5 << 16) | 123),
            Some("2.5.123".to_string())
        );
        assert_eq!(decode_msi_packed_version(0), None);

        // Имитация структуры OBS Studio из Steam (`<InstallLocation>\bin\64bit\obs64.exe`).
        let temp_root = std::env::temp_dir().join(format!(
            "obnovshik-nested-exe-test-{}",
            std::process::id()
        ));
        let nested_dir = temp_root.join("bin").join("64bit");
        std::fs::create_dir_all(&nested_dir).map_err(|e| e.to_string())?;
        let nested_exe = nested_dir.join("obs64.exe");
        std::fs::write(&nested_exe, b"not-a-real-pe").map_err(|e| e.to_string())?;

        let found = find_exe_in_nested_dirs(&temp_root, "obs64.exe", &cancel);
        let _ = std::fs::remove_dir_all(&temp_root);
        assert_eq!(found, Some(nested_exe));

        Ok(())
    }

    #[test]
    fn rejects_unc_relative_and_unexpanded_paths_before_fs_access() {
        assert_eq!(
            check_local_fixed_exe_path(Path::new(r"\\fileserver\share\app.exe")),
            LocalExeCheck::UnsafeOrRemote
        );
        assert_eq!(
            check_local_fixed_exe_path(Path::new(r"\\?\UNC\fileserver\share\app.exe")),
            LocalExeCheck::UnsafeOrRemote
        );
        assert_eq!(
            check_local_fixed_exe_path(Path::new("//fileserver/share/app.exe")),
            LocalExeCheck::UnsafeOrRemote
        );
        assert_eq!(
            check_local_fixed_exe_path(Path::new(r"%ProgramFiles%\App\app.exe")),
            LocalExeCheck::UnsafeOrRemote
        );
        assert_eq!(
            check_local_fixed_exe_path(Path::new("relative\\app.exe")),
            LocalExeCheck::UnsafeOrRemote
        );
        assert_eq!(
            check_local_fixed_exe_path(Path::new("")),
            LocalExeCheck::UnsafeOrRemote
        );

        let missing_local = std::env::temp_dir().join("obnovshik-nonexistent-exe-12345.exe");
        if missing_local
            .to_str()
            .is_some_and(|s| s.as_bytes().get(1) == Some(&b':'))
        {
            assert_eq!(
                check_local_fixed_exe_path(&missing_local),
                LocalExeCheck::MissingOrDir
            );
            let verbatim = PathBuf::from(format!(r"\\?\{}", missing_local.display()));
            assert_eq!(
                check_local_fixed_exe_path(&verbatim),
                LocalExeCheck::MissingOrDir
            );
        }
        assert!(parse_local_drive_path(Path::new(r"C:\Apps\100%Free\app.exe")).is_some());
    }

    #[test]
    fn stops_immediately_when_cancelled() {
        let cancel = AtomicBool::new(true);
        let result = scan_installed_apps_cancellable(&[], &cancel);
        assert!(result.is_err());
    }

    #[test]
    fn extracts_dotted_version_from_display_name_ignoring_arch_and_noise() {
        assert_eq!(
            extract_version_from_display_name("Notepad++ (64-bit x64)"),
            None
        );
        assert_eq!(
            extract_version_from_display_name("FanControl .NET 4.8"),
            None
        );
        assert_eq!(
            extract_version_from_display_name("App v2-3.4.5").map(|v| v.0),
            Some("3.4.5".to_string())
        );
        assert_eq!(
            extract_version_from_display_name("LocalSend, версия 1.19.0").map(|v| v.0),
            Some("1.19.0".to_string())
        );
        assert_eq!(
            extract_version_from_display_name("7-Zip 26.06 (x64)").map(|v| v.0),
            Some("26.06".to_string())
        );
        assert_eq!(
            extract_version_from_display_name("CopyQ 17.0.0").map(|v| v.0),
            Some("17.0.0".to_string())
        );
        assert_eq!(
            extract_version_from_display_name("App 1.2.3.").map(|v| v.0),
            Some("1.2.3".to_string())
        );
    }

    #[test]
    fn expands_reg_expand_sz_env_vars_without_eating_next_percent() {
        let lookup = |key: &str| {
            key.eq_ignore_ascii_case("ProgramFiles")
                .then(|| r"C:\Program Files".to_string())
        };
        assert_eq!(
            expand_env_vars_with(r"%programfiles%\App\app.exe", lookup),
            r"C:\Program Files\App\app.exe"
        );
        assert_eq!(
            expand_env_vars_with(r"%UNKNOWN_VAR%\app.exe", |_| None),
            r"%UNKNOWN_VAR%\app.exe"
        );
        assert_eq!(
            expand_env_vars_with(r"100% %ProgramFiles%\App", lookup),
            r"100% C:\Program Files\App"
        );
        assert_eq!(
            expand_env_vars_with(r"%UNKNOWN%%ProgramFiles%\App", lookup),
            r"%UNKNOWN%C:\Program Files\App"
        );
    }

    #[test]
    fn parses_display_icon_exe_paths_including_index_inside_quotes() {
        assert_eq!(
            parse_exe_path_from_display_icon(r#""C:\Program Files\App\app.exe",0"#),
            Some(PathBuf::from(r"C:\Program Files\App\app.exe"))
        );
        assert_eq!(
            parse_exe_path_from_display_icon(r#""C:\Program Files\App\app.exe,0""#),
            Some(PathBuf::from(r"C:\Program Files\App\app.exe"))
        );
        assert_eq!(
            parse_exe_path_from_display_icon(r"C:\Program Files\7-Zip\7zFM.exe"),
            Some(PathBuf::from(r"C:\Program Files\7-Zip\7zFM.exe"))
        );
        assert_eq!(
            parse_exe_path_from_display_icon(r#""C:\App\app.ico",0"#),
            None
        );
    }

    #[test]
    fn prefers_uninstallable_entry_over_higher_version_subcomponent() -> Result<(), String> {
        let real_entry = InstalledAppInfo {
            display_version: "1.0.0".to_string(),
            source_hive: "HKLM (64-bit)",
            subkey_name: "RealApp".to_string(),
            uninstall_string: Some(r#""C:\Program Files\RealApp\unins000.exe""#.to_string()),
            quiet_uninstall_string: None,
            is_windows_installer: false,
            install_location: Some(PathBuf::from(r"C:\Program Files\RealApp")),
            priority: 2,
            normalized: Some(normalize_version("1.0.0")?),
        };
        let subcomponent = InstalledAppInfo {
            display_version: "9.9.9".to_string(),
            source_hive: "HKLM (64-bit)",
            subkey_name: "RealAppHelper".to_string(),
            uninstall_string: None,
            quiet_uninstall_string: None,
            is_windows_installer: false,
            install_location: None,
            priority: 3,
            normalized: Some(normalize_version("9.9.9")?),
        };

        assert!(is_better_candidate(&real_entry, &subcomponent));
        assert!(!is_better_candidate(&subcomponent, &real_entry));
        Ok(())
    }

    #[test]
    fn rejects_system_root_install_locations() {
        for bad in [
            r"C:\",
            r"C:\Program Files",
            r"C:\Program Files\",
            r"C:\Program Files (x86)",
            r"C:\Windows",
            r"C:\Windows\System32",
            r"C:\ProgramData\Package Cache",
            r"C:\ProgramData\Package Cache\{12345678-1234-1234-1234-1234567890AB}",
        ] {
            assert!(
                !is_safe_install_location(Path::new(bad)),
                "expected unsafe install location: {bad}"
            );
        }

        assert!(is_safe_install_location(Path::new(
            r"C:\Program Files\Git"
        )));
        assert!(is_safe_install_location(Path::new(
            r"C:\Users\Пользователь\AppData\Local\Programs\MyApp"
        )));
    }
}
