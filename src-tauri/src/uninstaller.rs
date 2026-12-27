use crate::config::{AppConfig, InstallMode};
use crate::github::{emit_progress, InstallProgressEvent, InstallStage};
use crate::installer::{resolve_msiexec_path, run_process_with_raw_args, ProcessOutcome};
use crate::logger;
use crate::registry::{expand_env_vars, is_safe_local_fixed_exe_path, InstalledAppInfo};
use regex::Regex;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;
use tauri::AppHandle;

const NSIS_MAGIC: &[u8] = b"\xef\xbe\xad\xdeNullsoftInst";
const INNO_MAGIC_ASCII: &[u8] = b"Inno Setup";
const INNO_MAGIC_UTF16LE: &[u8] = b"I\0n\0n\0o\0 \0S\0e\0t\0u\0p\0";
const MARKER_SCAN_CHUNK_BYTES: usize = 64 * 1024;
const MAX_MARKER_SCAN_BYTES: usize = 4 * 1024 * 1024;

/// Разобранная командная строка Windows-деинсталлятора.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommandLine {
    pub program: String,
    pub args: Vec<String>,
}

/// Подготовленный план запуска деинсталлятора.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallPlan {
    pub program: String,
    pub args: Vec<String>,
    pub raw_args: Vec<String>,
    pub is_interactive: bool,
    pub is_nsis_self_copying: bool,
}

/// Результат выполнения деинсталлятора из реестра Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UninstallRunOutcome {
    pub is_interactive: bool,
    pub reboot_required: bool,
    pub is_nsis_self_copying: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UninstallerKind {
    Msi,
    InnoSetup,
    Nsis,
    Unknown,
}

static GUID_REGEX: OnceLock<Option<Regex>> = OnceLock::new();

fn guid_regex() -> Option<&'static Regex> {
    GUID_REGEX
        .get_or_init(|| {
            Regex::new(r"\{[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}\}")
                .ok()
        })
        .as_ref()
}

/// Выполняет удаление программы, установленной через реестр Windows.
pub async fn run_registry_uninstall(
    app: &AppConfig,
    info: &InstalledAppInfo,
    app_handle: &AppHandle,
) -> Result<UninstallRunOutcome, String> {
    let plan = build_uninstall_plan_async(app, info).await?;

    logger::log_line(&format!(
        "Удаление «{}» [{}]: program={}, args={:?}, raw_args={:?}, interactive={}, nsis_self_copying={}",
        app.name,
        info.source_hive,
        plan.program,
        plan.args,
        plan.raw_args,
        plan.is_interactive,
        plan.is_nsis_self_copying
    ));

    let status_message = if plan.is_interactive {
        "Открыт мастер удаления…".to_string()
    } else {
        "Удаление…".to_string()
    };

    emit_progress(
        app_handle,
        InstallProgressEvent {
            app_id: app.id.clone(),
            stage: InstallStage::Uninstalling,
            downloaded_bytes: 0,
            total_bytes: None,
            percent: None,
            message: Some(status_message),
            fallback_tag: None,
            fallback_version: None,
        },
    );

    let outcome = run_process_with_raw_args(
        Path::new(&plan.program),
        &plan.args,
        &plan.raw_args,
        plan.is_interactive,
        &app.name,
        "Деинсталлятор",
    )
    .await?;

    if outcome == ProcessOutcome::CancelledByUser {
        return Err(format!("Удаление «{}» отменено пользователем", app.name));
    }

    Ok(UninstallRunOutcome {
        is_interactive: plan.is_interactive,
        reboot_required: outcome == ProcessOutcome::RebootRequired,
        is_nsis_self_copying: plan.is_nsis_self_copying,
    })
}

async fn build_uninstall_plan_async(
    app: &AppConfig,
    info: &InstalledAppInfo,
) -> Result<UninstallPlan, String> {
    let app_cloned = app.clone();
    let info_cloned = info.clone();
    tokio::task::spawn_blocking(move || build_uninstall_plan(&app_cloned, &info_cloned))
        .await
        .map_err(|err| format!("Сбой подготовки команды удаления для «{}»: {err}", app.name))?
}

/// Строит безопасный план запуска деинсталляции с учётом `install_mode`,
/// `QuietUninstallString` (для подтверждённого Inno Setup заменяя `/SILENT` на `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART`),
/// `UninstallString` и распознавания движка по реальным сигнатурам (MSI / Inno Setup / NSIS / неизвестный).
pub fn build_uninstall_plan(
    app: &AppConfig,
    info: &InstalledAppInfo,
) -> Result<UninstallPlan, String> {
    let mode = app.effective_install_mode();
    if mode == InstallMode::Interactive {
        let raw_uninstall = info.uninstall_string.as_deref().ok_or_else(|| {
            format!(
                "В реестре Windows отсутствует команда UninstallString для «{}»",
                app.name
            )
        })?;
        let parsed = parse_windows_command_line(raw_uninstall)?;
        return Ok(normalize_interactive_plan(parsed, info));
    }

    if let Some(raw_quiet) = info.quiet_uninstall_string.as_deref() {
        let parsed = parse_windows_command_line(raw_quiet)?;
        return Ok(plan_from_quiet_string(parsed, info));
    }

    let raw_uninstall = info.uninstall_string.as_deref().ok_or_else(|| {
        format!(
            "В реестре Windows отсутствуют UninstallString и QuietUninstallString для «{}»",
            app.name
        )
    })?;
    let parsed = parse_windows_command_line(raw_uninstall)?;
    plan_from_uninstall_string(parsed, info)
}

fn resolve_msiexec_program() -> String {
    resolve_msiexec_path().to_string_lossy().into_owned()
}

fn normalize_interactive_plan(parsed: ParsedCommandLine, info: &InstalledAppInfo) -> UninstallPlan {
    if is_msi_command(info, &parsed) {
        if let Some(guid) = extract_msi_guid(&parsed.args, &info.subkey_name) {
            return UninstallPlan {
                program: resolve_msiexec_program(),
                args: build_msi_uninstall_args(&parsed.args, &guid, true),
                raw_args: Vec::new(),
                is_interactive: true,
                is_nsis_self_copying: false,
            };
        }
    }

    let is_nsis = is_nsis_uninstaller(&parsed.program);
    let (args, raw_args) = if is_nsis {
        split_nsis_raw_args(parsed.args)
    } else {
        (parsed.args, Vec::new())
    };

    UninstallPlan {
        program: parsed.program,
        args,
        raw_args,
        is_interactive: true,
        is_nsis_self_copying: is_nsis,
    }
}

fn plan_from_quiet_string(parsed: ParsedCommandLine, info: &InstalledAppInfo) -> UninstallPlan {
    if is_inno_uninstaller(&info.subkey_name, &parsed.program, &parsed.args) {
        return UninstallPlan {
            program: parsed.program,
            args: ensure_inno_verysilent_args(&parsed.args),
            raw_args: Vec::new(),
            is_interactive: false,
            is_nsis_self_copying: false,
        };
    }

    if is_msi_command(info, &parsed) {
        if let Some(guid) = extract_msi_guid(&parsed.args, &info.subkey_name) {
            return UninstallPlan {
                program: resolve_msiexec_program(),
                args: build_msi_uninstall_args(&parsed.args, &guid, false),
                raw_args: Vec::new(),
                is_interactive: false,
                is_nsis_self_copying: false,
            };
        }
    }

    let is_nsis = is_nsis_uninstaller(&parsed.program);
    let (args, raw_args) = if is_nsis {
        split_nsis_raw_args(parsed.args)
    } else {
        (parsed.args, Vec::new())
    };

    UninstallPlan {
        program: parsed.program,
        args,
        raw_args,
        is_interactive: false,
        is_nsis_self_copying: is_nsis,
    }
}

fn plan_from_uninstall_string(
    parsed: ParsedCommandLine,
    info: &InstalledAppInfo,
) -> Result<UninstallPlan, String> {
    let kind = detect_uninstaller_kind(info, &parsed);
    match kind {
        UninstallerKind::Msi => {
            let guid = extract_msi_guid(&parsed.args, &info.subkey_name).ok_or_else(|| {
                "Не удалось извлечь GUID MSI-пакета из UninstallString".to_string()
            })?;
            Ok(UninstallPlan {
                program: resolve_msiexec_program(),
                args: build_msi_uninstall_args(&parsed.args, &guid, false),
                raw_args: Vec::new(),
                is_interactive: false,
                is_nsis_self_copying: false,
            })
        }
        UninstallerKind::InnoSetup => Ok(UninstallPlan {
            program: parsed.program,
            args: ensure_inno_verysilent_args(&parsed.args),
            raw_args: Vec::new(),
            is_interactive: false,
            is_nsis_self_copying: false,
        }),
        UninstallerKind::Nsis => {
            let (mut args, raw_args) = split_nsis_raw_args(parsed.args);
            if !args.iter().any(|arg| arg == "/S") {
                args.push("/S".to_string());
            }
            Ok(UninstallPlan {
                program: parsed.program,
                args,
                raw_args,
                is_interactive: false,
                is_nsis_self_copying: true,
            })
        }
        UninstallerKind::Unknown => Ok(UninstallPlan {
            program: parsed.program,
            args: parsed.args,
            raw_args: Vec::new(),
            is_interactive: true,
            is_nsis_self_copying: false,
        }),
    }
}

fn build_msi_uninstall_args(parsed_args: &[String], guid: &str, is_interactive: bool) -> Vec<String> {
    let mut result = vec!["/x".to_string(), guid.to_string()];
    let guid_lower = guid.to_ascii_lowercase();

    for arg in parsed_args {
        let trimmed = arg.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "/i" | "/x"
                | "/quiet"
                | "/qn"
                | "/qb"
                | "/qf"
                | "/qr"
                | "/passive"
                | "/norestart"
                | "/forcerestart"
                | "/promptrestart"
        ) {
            continue;
        }
        if lower == guid_lower
            || lower == format!("/i{guid_lower}")
            || lower == format!("/x{guid_lower}")
        {
            continue;
        }
        result.push(trimmed.to_string());
    }

    if !is_interactive {
        result.push("/qn".to_string());
        if !result
            .iter()
            .any(|arg| arg.trim().eq_ignore_ascii_case("/norestart"))
        {
            result.push("/norestart".to_string());
        }
    }

    result
}

/// Выносит аргумент `/D=...` (NSIS) в `raw_args`, чтобы `Command::arg` не оборачивал путь в кавычки.
fn split_nsis_raw_args(args: Vec<String>) -> (Vec<String>, Vec<String>) {
    let mut normal = Vec::new();
    let mut raw = Vec::new();

    for arg in args {
        if let Some(dir_val) = arg.strip_prefix("/D=") {
            let unquoted = dir_val.trim().trim_matches('"');
            raw.push(format!("/D={unquoted}"));
        } else {
            normal.push(arg);
        }
    }

    (normal, raw)
}

fn detect_uninstaller_kind(info: &InstalledAppInfo, parsed: &ParsedCommandLine) -> UninstallerKind {
    if is_msi_command(info, parsed) {
        return UninstallerKind::Msi;
    }
    if is_inno_uninstaller(&info.subkey_name, &parsed.program, &parsed.args) {
        return UninstallerKind::InnoSetup;
    }
    if is_nsis_uninstaller(&parsed.program) {
        return UninstallerKind::Nsis;
    }
    UninstallerKind::Unknown
}

fn is_msi_command(info: &InstalledAppInfo, parsed: &ParsedCommandLine) -> bool {
    if info.is_windows_installer {
        return true;
    }
    let exe = exe_basename_lower(&parsed.program);
    exe == "msiexec" || exe == "msiexec.exe"
}

/// Определяет Inno Setup без ложного переписывания `/silent` у сторонних деинсталляторов:
/// если файл существует локально на `DRIVE_FIXED`, требуется реальная сигнатура `"Inno Setup"`;
/// если файла нет (например, в синтетическом тесте), принимается только явный ключ `_is1`.
fn is_inno_uninstaller(subkey_name: &str, program: &str, _args: &[String]) -> bool {
    let path = Path::new(program);
    if is_safe_local_fixed_exe_path(path) {
        return file_contains_inno_marker(path);
    }

    subkey_name.trim().to_ascii_lowercase().ends_with("_is1")
}

/// Определяет NSIS строго по сигнатуре `\xef\xbe\xad\xdeNullsoftInst` внутри файла,
/// чтобы не передавать `/S` чужому `uninstall.exe` под `CREATE_NO_WINDOW`.
fn is_nsis_uninstaller(program: &str) -> bool {
    let path = Path::new(program);
    if is_safe_local_fixed_exe_path(path) {
        return file_contains_nsis_marker(path);
    }
    false
}

fn file_contains_any_marker(path: &Path, needles: &[&[u8]]) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let max_needle = needles.iter().map(|n| n.len()).max().unwrap_or(0);
    if max_needle == 0 {
        return false;
    }
    let overlap = max_needle.saturating_sub(1);

    let mut chunk = vec![0u8; MARKER_SCAN_CHUNK_BYTES];
    let mut window_buf: Vec<u8> = Vec::with_capacity(MARKER_SCAN_CHUNK_BYTES + overlap);
    let mut scanned = 0usize;

    while scanned < MAX_MARKER_SCAN_BYTES {
        let to_read = chunk.len().min(MAX_MARKER_SCAN_BYTES - scanned);
        let Ok(read_len) = file.read(&mut chunk[..to_read]) else {
            return false;
        };
        if read_len == 0 {
            break;
        }
        scanned += read_len;
        window_buf.extend_from_slice(&chunk[..read_len]);

        if needles
            .iter()
            .any(|needle| window_buf.windows(needle.len()).any(|w| w == *needle))
        {
            return true;
        }

        if overlap > 0 && window_buf.len() > overlap {
            let keep_from = window_buf.len() - overlap;
            window_buf.drain(..keep_from);
        } else if overlap == 0 {
            window_buf.clear();
        }
    }

    false
}

fn file_contains_nsis_marker(path: &Path) -> bool {
    file_contains_any_marker(path, &[NSIS_MAGIC])
}

fn file_contains_inno_marker(path: &Path) -> bool {
    file_contains_any_marker(path, &[INNO_MAGIC_ASCII, INNO_MAGIC_UTF16LE])
}

fn ensure_inno_verysilent_args(existing: &[String]) -> Vec<String> {
    let mut result: Vec<String> = existing
        .iter()
        .filter(|arg| !arg.trim().eq_ignore_ascii_case("/silent"))
        .cloned()
        .collect();

    for required in ["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"] {
        if !result
            .iter()
            .any(|arg| arg.trim().eq_ignore_ascii_case(required))
        {
            result.push(required.to_string());
        }
    }

    result
}

fn extract_msi_guid(args: &[String], subkey_name: &str) -> Option<String> {
    let re = guid_regex()?;
    for arg in args {
        if let Some(m) = re.find(arg) {
            return Some(m.as_str().to_string());
        }
    }
    if let Some(m) = re.find(subkey_name) {
        return Some(m.as_str().to_string());
    }
    None
}

fn exe_basename_lower(program: &str) -> String {
    Path::new(program.trim())
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Разбирает Windows-команду из реестра (`UninstallString` / `QuietUninstallString`)
/// с раскрытием переменных среды (`REG_EXPAND_SZ`), поддержкой путей в кавычках,
/// пробелов/кириллицы, необрамлённых `.exe`-путей и экранированных аргументов.
pub fn parse_windows_command_line(raw: &str) -> Result<ParsedCommandLine, String> {
    let trimmed_raw = raw.trim();
    if trimmed_raw.is_empty()
        || trimmed_raw.contains('\0')
        || trimmed_raw.contains('\r')
        || trimmed_raw.contains('\n')
    {
        return Err("Пустая или некорректная команда деинсталлятора в реестре".to_string());
    }

    let expanded = expand_env_vars(trimmed_raw);
    let trimmed = expanded.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains('\r')
        || trimmed.contains('\n')
    {
        return Err("Пустая или некорректная команда деинсталлятора после раскрытия переменных".to_string());
    }

    let (program, rest) = if let Some(after_open_quote) = trimmed.strip_prefix('"') {
        let Some(close_idx) = after_open_quote.find('"') else {
            return Err(format!("Незакрытая кавычка в команде удаления: {trimmed}"));
        };
        let exe_part = after_open_quote[..close_idx].trim();
        let tail = after_open_quote[close_idx + 1..].trim();
        (exe_part.to_string(), tail)
    } else if let Some((exe_part, tail)) = split_unquoted_exe_prefix(trimmed) {
        (exe_part, tail)
    } else {
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let exe_part = parts.next().unwrap_or("").trim();
        let tail = parts.next().unwrap_or("").trim();
        (exe_part.to_string(), tail)
    };

    if program.is_empty() {
        return Err(format!(
            "Не удалось выделить исполняемый файл из команды: {trimmed}"
        ));
    }

    let args = tokenize_windows_args(rest)?;
    Ok(ParsedCommandLine { program, args })
}

fn split_unquoted_exe_prefix(input: &str) -> Option<(String, &str)> {
    let lower = input.to_ascii_lowercase();
    let mut candidates: Vec<(String, &str)> = Vec::new();
    let mut search_from = 0usize;

    while let Some(rel_idx) = lower[search_from..].find(".exe") {
        let end_idx = search_from + rel_idx + 4;
        let is_boundary = input.len() == end_idx
            || input[end_idx..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace);
        if is_boundary {
            let exe = input[..end_idx].trim();
            if !exe.is_empty() {
                candidates.push((exe.to_string(), input[end_idx..].trim()));
            }
        }
        search_from = end_idx;
    }

    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return candidates.into_iter().next();
    }

    // 1. Сначала предпочитаем реально существующий безопасный локальный файл,
    // чтобы не разрезать путь, если `.exe` встречается в названии папки.
    for (exe, tail) in &candidates {
        if is_safe_local_fixed_exe_path(Path::new(exe)) {
            return Some((exe.clone(), *tail));
        }
    }

    // 2. Если файлов на диске нет, берём кандидата, после которого конец строки или флаг.
    for (exe, tail) in &candidates {
        if tail.is_empty()
            || tail
                .chars()
                .next()
                .is_some_and(|c| matches!(c, '/' | '-' | '"'))
        {
            return Some((exe.clone(), *tail));
        }
    }

    // 3. В крайнем случае — самый длинный кандидат (последнее вхождение `.exe`).
    candidates.pop()
}

fn tokenize_windows_args(raw: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut backslashes = 0usize;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\\' {
            backslashes += 1;
            continue;
        }

        if ch == '"' {
            // Правила `CommandLineToArgvW`: 2n слэшей перед `"` -> n слэшей и переключение кавычек;
            // 2n+1 слэшей перед `"` -> n слэшей и литеральная кавычка `"`.
            for _ in 0..(backslashes / 2) {
                current.push('\\');
            }
            if (backslashes % 2) == 1 {
                current.push('"');
            } else if in_quotes && chars.peek() == Some(&'"') {
                chars.next();
                current.push('"');
            } else {
                in_quotes = !in_quotes;
            }
            backslashes = 0;
            continue;
        }

        if backslashes > 0 {
            for _ in 0..backslashes {
                current.push('\\');
            }
            backslashes = 0;
        }

        if !in_quotes && ch.is_whitespace() {
            if !current.is_empty() {
                args.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }

    if backslashes > 0 {
        for _ in 0..backslashes {
            current.push('\\');
        }
    }

    if in_quotes {
        return Err(format!("Незакрытая кавычка в аргументах команды: {raw}"));
    }
    if !current.is_empty() {
        args.push(current);
    }

    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn dummy_app(mode: InstallMode) -> AppConfig {
        AppConfig {
            id: "test".to_string(),
            name: "Test".to_string(),
            category: "Утилиты".to_string(),
            description: "Описание".to_string(),
            registry_patterns: vec!["Test*".to_string()],
            registry_pattern: None,
            process_name: "test.exe".to_string(),
            extra_process_names: vec![],
            scoped_process_names: vec![],
            repo: Some("owner/test".to_string()),
            installer_mask: "test-*.exe".to_string(),
            installer_exclude: vec![],
            silent_args: match mode {
                InstallMode::Silent => vec!["/S".to_string()],
                InstallMode::Interactive | InstallMode::Download => vec![],
            },
            install_mode: Some(mode),
            homepage_url: None,
            source: None,
        }
    }

    fn dummy_info(
        subkey: &str,
        uninstall: Option<&str>,
        quiet: Option<&str>,
        msi: bool,
    ) -> InstalledAppInfo {
        InstalledAppInfo::for_uninstall_test(subkey, uninstall, quiet, msi)
    }

    fn write_temp_exe(name: &str, contents: &[u8]) -> Result<std::path::PathBuf, String> {
        let dir = std::env::temp_dir().join(format!("obnovshik-uninst-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).map_err(|e| e.to_string())?;
        f.write_all(contents).map_err(|e| e.to_string())?;
        Ok(path)
    }

    #[test]
    fn parses_quoted_cyrillic_escaped_quotes_env_vars_and_exe_in_folder() -> Result<(), String> {
        let inno_quiet = parse_windows_command_line(
            r#""C:\Users\Пользователь\AppData\Local\Programs\RustArch\unins000.exe" /SILENT"#,
        )?;
        assert_eq!(
            inno_quiet.program,
            r"C:\Users\Пользователь\AppData\Local\Programs\RustArch\unins000.exe"
        );
        assert_eq!(inno_quiet.args, vec!["/SILENT"]);

        let unquoted = parse_windows_command_line(
            r#"C:\Program Files (x86)\My App\uninst.exe /S /D="C:\Program Files (x86)\My App""#,
        )?;
        assert_eq!(unquoted.program, r"C:\Program Files (x86)\My App\uninst.exe");
        assert_eq!(
            unquoted.args,
            vec!["/S", r"/D=C:\Program Files (x86)\My App"]
        );

        let exe_in_dir = parse_windows_command_line(
            r"C:\Apps\foo.exe dir\uninstall.exe /S",
        )?;
        assert_eq!(exe_in_dir.program, r"C:\Apps\foo.exe dir\uninstall.exe");
        assert_eq!(exe_in_dir.args, vec!["/S"]);

        let escaped = tokenize_windows_args(r#"--msg="say \"hello\"" /S"#)?;
        assert_eq!(escaped, vec![r#"--msg=say "hello""#, "/S"]);

        let (normal, raw) = split_nsis_raw_args(vec![
            "/S".to_string(),
            r"/D=C:\Program Files (x86)\My App".to_string(),
        ]);
        assert_eq!(normal, vec!["/S"]);
        assert_eq!(raw, vec![r"/D=C:\Program Files (x86)\My App"]);

        // Раскрытие переменных среды (REG_EXPAND_SZ) для ProgramFiles.
        if let Ok(pf) = std::env::var("ProgramFiles") {
            let expanded = parse_windows_command_line(r#""%ProgramFiles%\App\uninst.exe" /S"#)?;
            assert_eq!(expanded.program, format!(r"{pf}\App\uninst.exe"));
        }

        let msi = parse_windows_command_line(
            "MsiExec.exe /I{B5F500BB-4625-445D-A2E7-E7FE5E1E7E85}",
        )?;
        assert_eq!(msi.program, "MsiExec.exe");
        assert_eq!(msi.args, vec!["/I{B5F500BB-4625-445D-A2E7-E7FE5E1E7E85}"]);

        assert!(parse_windows_command_line("").is_err());
        assert!(parse_windows_command_line("\"C:\\unclosed\\app.exe").is_err());
        Ok(())
    }

    #[test]
    fn enforces_strict_msi_guid_regex_and_preserves_msi_properties() -> Result<(), String> {
        let re = guid_regex().ok_or_else(|| "GUID_REGEX не скомпилировался".to_string())?;
        assert!(re.is_match("{B5F500BB-4625-445D-A2E7-E7FE5E1E7E85}"));
        assert!(!re.is_match("{B5F500BB-4625-445D-A2E7}"));
        assert!(!re.is_match("{B5F500BB-4625-445D-A2E7-E7FE5E1E7E850}"));

        let silent_app = dummy_app(InstallMode::Silent);
        let msi_info = dummy_info(
            "{B5F500BB-4625-445D-A2E7-E7FE5E1E7E85}",
            Some("MsiExec.exe /I{B5F500BB-4625-445D-A2E7-E7FE5E1E7E85}"),
            Some(
                "MsiExec.exe /X{B5F500BB-4625-445D-A2E7-E7FE5E1E7E85} ALLUSERS=1 REBOOT=ReallySuppress /qb",
            ),
            true,
        );
        let plan = build_uninstall_plan(&silent_app, &msi_info)?;
        assert_eq!(
            plan.args,
            vec![
                "/x",
                "{B5F500BB-4625-445D-A2E7-E7FE5E1E7E85}",
                "ALLUSERS=1",
                "REBOOT=ReallySuppress",
                "/qn",
                "/norestart"
            ]
        );
        assert!(!plan.is_interactive);
        Ok(())
    }

    #[test]
    fn verifies_inno_and_nsis_signatures_before_adding_silent_flags() -> Result<(), String> {
        let silent_app = dummy_app(InstallMode::Silent);

        // 1. Файл `uninstall.exe` БЕЗ сигнатуры NSIS не должен получать `/S` вслепую.
        let fake_uninst = write_temp_exe("uninstall.exe", b"custom non-nsis binary")?;
        let fake_cmd = format!("\"{}\"", fake_uninst.display());
        let fake_info = dummy_info("CustomApp", Some(&fake_cmd), None, false);
        let fake_plan = build_uninstall_plan(&silent_app, &fake_info)?;
        assert!(fake_plan.is_interactive);
        assert!(fake_plan.args.is_empty());
        assert!(!fake_plan.is_nsis_self_copying);

        // 2. Файл с сигнатурой NSIS глубже 512 КБ (на смещении 700 КБ) определяется корректно.
        let mut deep_nsis = vec![0u8; 700 * 1024];
        deep_nsis.extend_from_slice(NSIS_MAGIC);
        let real_nsis = write_temp_exe("real-nsis.exe", &deep_nsis)?;
        assert!(file_contains_nsis_marker(&real_nsis));

        let nsis_cmd = format!(
            "\"{}\" /D=\"C:\\Program Files (x86)\\My App\"",
            real_nsis.display()
        );
        let nsis_info = dummy_info("NsisApp", Some(&nsis_cmd), None, false);
        let nsis_plan = build_uninstall_plan(&silent_app, &nsis_info)?;
        assert!(!nsis_plan.is_interactive);
        assert!(nsis_plan.is_nsis_self_copying);
        assert_eq!(nsis_plan.args, vec!["/S"]);
        assert_eq!(
            nsis_plan.raw_args,
            vec![r"/D=C:\Program Files (x86)\My App"]
        );

        // 3. Не-Inno деинсталлятор с `/SILENT` и БЕЗ сигнатуры Inno Setup не переписывается.
        let fake_inno = write_temp_exe("unins000.exe", b"not inno setup at all")?;
        let fake_inno_quiet = format!("\"{}\" /SILENT", fake_inno.display());
        assert!(!is_inno_uninstaller(
            "FakeInno",
            &fake_inno.to_string_lossy(),
            &["/SILENT".to_string()]
        ));
        let fake_inno_info = dummy_info("FakeInno", None, Some(&fake_inno_quiet), false);
        let fake_inno_plan = build_uninstall_plan(&silent_app, &fake_inno_info)?;
        assert_eq!(fake_inno_plan.args, vec!["/SILENT"]);

        // 4. Настоящий Inno Setup с сигнатурой апгрейдит `/SILENT` -> `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART`.
        let real_inno = write_temp_exe("unins001.exe", b"header Inno Setup footer")?;
        let real_inno_quiet = format!("\"{}\" /SILENT", real_inno.display());
        let real_inno_info = dummy_info("RealInno_is1", None, Some(&real_inno_quiet), false);
        let real_inno_plan = build_uninstall_plan(&silent_app, &real_inno_info)?;
        assert_eq!(
            real_inno_plan.args,
            vec!["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"]
        );

        let _ = std::fs::remove_dir_all(
            std::env::temp_dir().join(format!("obnovshik-uninst-test-{}", std::process::id())),
        );
        Ok(())
    }

    #[test]
    fn builds_interactive_plan_for_custom_app() -> Result<(), String> {
        let interactive_app = dummy_app(InstallMode::Interactive);
        let amnezia_info = dummy_info(
            "{a07c77ae-6bd7-42df-9901-205291d9b899}",
            Some(r#""C:\Program Files\AmneziaVPN\maintenancetool.exe" --start-uninstaller"#),
            None,
            false,
        );
        let amnezia_plan = build_uninstall_plan(&interactive_app, &amnezia_info)?;
        assert_eq!(
            amnezia_plan,
            UninstallPlan {
                program: r"C:\Program Files\AmneziaVPN\maintenancetool.exe".to_string(),
                args: vec!["--start-uninstaller".to_string()],
                raw_args: Vec::new(),
                is_interactive: true,
                is_nsis_self_copying: false,
            }
        );
        Ok(())
    }
}
