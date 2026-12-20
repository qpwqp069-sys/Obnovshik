use crate::config::{AppConfig, InstallMode};
use crate::github::{emit_progress, InstallProgressEvent, InstallStage};
use crate::installer::{run_process_with_output, ProcessOutcome};
use crate::logger;
use crate::registry::{is_safe_local_fixed_exe_path, InstalledAppInfo};
use regex::Regex;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;
use tauri::AppHandle;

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
    pub is_interactive: bool,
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
        .get_or_init(|| Regex::new(r"\{[0-9A-Fa-f]{8}-[0-9A-Fa-f-]+\}").ok())
        .as_ref()
}

/// Выполняет удаление программы, установленной через реестр Windows.
pub async fn run_registry_uninstall(
    app: &AppConfig,
    info: &InstalledAppInfo,
    app_handle: &AppHandle,
) -> Result<bool, String> {
    let plan = build_uninstall_plan(app, info)?;

    logger::log_line(&format!(
        "Удаление «{}»: program={}, args={:?}, interactive={}",
        app.name, plan.program, plan.args, plan.is_interactive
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

    let outcome = run_process_with_output(
        Path::new(&plan.program),
        &plan.args,
        plan.is_interactive,
        &app.name,
        "Деинсталлятор",
    )
    .await?;

    if outcome == ProcessOutcome::CancelledByUser {
        return Err(format!("Удаление «{}» отменено пользователем", app.name));
    }

    Ok(plan.is_interactive)
}

/// Строит безопасный план запуска деинсталляции с учётом `install_mode`,
/// `QuietUninstallString` (для Inno Setup заменяя `/SILENT` на `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART`),
/// `UninstallString` и распознавания движка (MSI / Inno Setup / NSIS / неизвестный).
pub fn build_uninstall_plan(app: &AppConfig, info: &InstalledAppInfo) -> Result<UninstallPlan, String> {
    let mode = app.effective_install_mode();
    if mode == InstallMode::Interactive {
        let raw_uninstall = info.uninstall_string.as_deref().ok_or_else(|| {
            format!("В реестре Windows отсутствует команда UninstallString для «{}»", app.name)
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

fn normalize_interactive_plan(parsed: ParsedCommandLine, info: &InstalledAppInfo) -> UninstallPlan {
    if is_msi_command(info, &parsed) {
        if let Some(guid) = extract_msi_guid(&parsed.args, &info.subkey_name) {
            return UninstallPlan {
                program: "msiexec".to_string(),
                args: vec!["/x".to_string(), guid],
                is_interactive: true,
            };
        }
    }

    UninstallPlan {
        program: parsed.program,
        args: parsed.args,
        is_interactive: true,
    }
}

fn plan_from_quiet_string(parsed: ParsedCommandLine, info: &InstalledAppInfo) -> UninstallPlan {
    if is_inno_uninstaller(&info.subkey_name, &parsed.program, &parsed.args) {
        return UninstallPlan {
            program: parsed.program,
            args: ensure_inno_verysilent_args(&parsed.args),
            is_interactive: false,
        };
    }

    if is_msi_command(info, &parsed) {
        if let Some(guid) = extract_msi_guid(&parsed.args, &info.subkey_name) {
            return UninstallPlan {
                program: "msiexec".to_string(),
                args: vec![
                    "/x".to_string(),
                    guid,
                    "/qn".to_string(),
                    "/norestart".to_string(),
                ],
                is_interactive: false,
            };
        }
    }

    UninstallPlan {
        program: parsed.program,
        args: parsed.args,
        is_interactive: false,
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
                program: "msiexec".to_string(),
                args: vec![
                    "/x".to_string(),
                    guid,
                    "/qn".to_string(),
                    "/norestart".to_string(),
                ],
                is_interactive: false,
            })
        }
        UninstallerKind::InnoSetup => Ok(UninstallPlan {
            program: parsed.program,
            args: ensure_inno_verysilent_args(&parsed.args),
            is_interactive: false,
        }),
        UninstallerKind::Nsis => {
            let mut args = parsed.args;
            if !args.iter().any(|arg| arg == "/S") {
                args.push("/S".to_string());
            }
            Ok(UninstallPlan {
                program: parsed.program,
                args,
                is_interactive: false,
            })
        }
        UninstallerKind::Unknown => Ok(UninstallPlan {
            program: parsed.program,
            args: parsed.args,
            is_interactive: true,
        }),
    }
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

fn is_inno_uninstaller(subkey_name: &str, program: &str, args: &[String]) -> bool {
    if subkey_name.trim().to_ascii_lowercase().ends_with("_is1") {
        return true;
    }
    let exe = exe_basename_lower(program);
    // У Inno Setup деинсталлятор называется `unins000.exe`, `unins001.exe` и т.д. (не путать с NSIS `uninst.exe` / `uninstall.exe`).
    if exe.starts_with("unins") && exe.ends_with(".exe") && exe.len() > 9 {
        let digits = &exe[5..exe.len() - 4];
        if digits.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    args.iter().any(|arg| {
        let lower = arg.trim().to_ascii_lowercase();
        lower == "/silent" || lower == "/verysilent"
    })
}

fn is_nsis_uninstaller(program: &str) -> bool {
    let exe = exe_basename_lower(program);
    if matches!(
        exe.as_str(),
        "uninstall.exe" | "uninst.exe" | "uninstaller.exe"
    ) {
        return true;
    }

    let path = Path::new(program);
    if is_safe_local_fixed_exe_path(path) {
        return file_contains_nsis_marker(path);
    }

    false
}

fn file_contains_nsis_marker(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = vec![0u8; 512 * 1024];
    let Ok(read_len) = file.read(&mut buf) else {
        return false;
    };
    buf[..read_len]
        .windows(b"NullsoftInst".len())
        .any(|window| window == b"NullsoftInst")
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
/// с поддержкой путей в кавычках, пробелов/кириллицы, необрамлённых `.exe`-путей и аргументов.
pub fn parse_windows_command_line(raw: &str) -> Result<ParsedCommandLine, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.contains('\r') || trimmed.contains('\n')
    {
        return Err("Пустая или некорректная команда деинсталлятора в реестре".to_string());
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
        return Err(format!("Не удалось выделить исполняемый файл из команды: {trimmed}"));
    }

    let args = tokenize_windows_args(rest)?;
    Ok(ParsedCommandLine { program, args })
}

fn split_unquoted_exe_prefix(input: &str) -> Option<(String, &str)> {
    let lower = input.to_ascii_lowercase();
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
                return Some((exe.to_string(), input[end_idx..].trim()));
            }
        }
        search_from = end_idx;
    }
    None
}

fn tokenize_windows_args(raw: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                args.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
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

    #[test]
    fn parses_quoted_cyrillic_and_unquoted_paths_with_spaces() -> Result<(), String> {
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
    fn upgrades_inno_quiet_silent_to_verysilent_and_preserves_other_quiet_strings() -> Result<(), String> {
        let silent_app = dummy_app(InstallMode::Silent);

        // Inno Setup: QuietUninstallString с /SILENT заменяется на /VERYSILENT /SUPPRESSMSGBOXES /NORESTART
        let inno_info = dummy_info(
            "{7B4D92A1-4F3E-4C8B-9A12-6E5D8F1C3A90}_is1",
            Some(r#""C:\Users\Пользователь\AppData\Local\Programs\RustArch\unins000.exe""#),
            Some(r#""C:\Users\Пользователь\AppData\Local\Programs\RustArch\unins000.exe" /SILENT"#),
            false,
        );
        let inno_plan = build_uninstall_plan(&silent_app, &inno_info)?;
        assert_eq!(
            inno_plan,
            UninstallPlan {
                program: r"C:\Users\Пользователь\AppData\Local\Programs\RustArch\unins000.exe"
                    .to_string(),
                args: vec![
                    "/VERYSILENT".to_string(),
                    "/SUPPRESSMSGBOXES".to_string(),
                    "/NORESTART".to_string()
                ],
                is_interactive: false,
            }
        );

        // 7-Zip / прочие QuietUninstallString сохраняются как есть
        let sevenzip_info = dummy_info(
            "7-Zip",
            Some(r#""C:\Program Files\7-Zip\Uninstall.exe""#),
            Some(r#""C:\Program Files\7-Zip\Uninstall.exe" /S"#),
            false,
        );
        let sz_plan = build_uninstall_plan(&silent_app, &sevenzip_info)?;
        assert_eq!(
            sz_plan,
            UninstallPlan {
                program: r"C:\Program Files\7-Zip\Uninstall.exe".to_string(),
                args: vec!["/S".to_string()],
                is_interactive: false,
            }
        );

        Ok(())
    }

    #[test]
    fn builds_silent_plans_from_uninstall_string_for_msi_inno_nsis_and_interactive() -> Result<(), String> {
        let silent_app = dummy_app(InstallMode::Silent);

        // MSI (/I{GUID} без QuietUninstallString)
        let msi_info = dummy_info(
            "{B5F500BB-4625-445D-A2E7-E7FE5E1E7E85}",
            Some("MsiExec.exe /I{B5F500BB-4625-445D-A2E7-E7FE5E1E7E85}"),
            None,
            true,
        );
        let msi_plan = build_uninstall_plan(&silent_app, &msi_info)?;
        assert_eq!(
            msi_plan,
            UninstallPlan {
                program: "msiexec".to_string(),
                args: vec![
                    "/x".to_string(),
                    "{B5F500BB-4625-445D-A2E7-E7FE5E1E7E85}".to_string(),
                    "/qn".to_string(),
                    "/norestart".to_string(),
                ],
                is_interactive: false,
            }
        );

        // NSIS (qBittorrent / VLC без QuietUninstallString)
        let qbt_info = dummy_info(
            "qBittorrent",
            Some(r#""C:\Program Files\qBittorrent\uninst.exe""#),
            None,
            false,
        );
        let qbt_plan = build_uninstall_plan(&silent_app, &qbt_info)?;
        assert_eq!(qbt_plan.args, vec!["/S".to_string()]);
        assert!(!qbt_plan.is_interactive);

        let vlc_info = dummy_info(
            "VLC media player",
            Some(r#""C:\Program Files\VideoLAN\VLC\uninstall.exe""#),
            None,
            false,
        );
        let vlc_plan = build_uninstall_plan(&silent_app, &vlc_info)?;
        assert_eq!(vlc_plan.args, vec!["/S".to_string()]);
        assert!(!vlc_plan.is_interactive);

        // Inno Setup (без _is1, распознавание по unins000.exe без ложного совпадения с uninst.exe)
        let inno_by_exe = dummy_info(
            "SomeInnoApp",
            Some(r#""C:\Program Files\SomeInno\unins000.exe""#),
            None,
            false,
        );
        let inno_exe_plan = build_uninstall_plan(&silent_app, &inno_by_exe)?;
        assert_eq!(
            inno_exe_plan.args,
            vec![
                "/VERYSILENT".to_string(),
                "/SUPPRESSMSGBOXES".to_string(),
                "/NORESTART".to_string(),
            ]
        );
        assert!(!inno_exe_plan.is_interactive);

        // Неизвестный деинсталлятор в silent-режиме падает в интерактивный штатный запуск
        let custom_info = dummy_info(
            "CustomTool",
            Some(r#""C:\Program Files\Custom\remover.exe" --gui"#),
            None,
            false,
        );
        let custom_plan = build_uninstall_plan(&silent_app, &custom_info)?;
        assert_eq!(custom_plan.args, vec!["--gui".to_string()]);
        assert!(custom_plan.is_interactive);

        // Интерактивный режим (AmneziaVPN)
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
                is_interactive: true,
            }
        );

        Ok(())
    }
}
