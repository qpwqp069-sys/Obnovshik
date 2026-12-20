use crate::config::{AppConfig, InstallMode};
use crate::logger;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static STATE_MUTEX: Mutex<()> = Mutex::new(());

/// Информация о портативном файле, скачанном в папку пользователя «Загрузки».
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct DownloadedAppRecord {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub file_path: String,
    pub filename: String,
    pub downloaded_at_unix: u64,
}

/// Возвращает путь к файлу `%LOCALAPPDATA%\Obnovshik\downloads_state.json`.
pub fn downloads_state_path() -> PathBuf {
    logger::app_data_dir().join("downloads_state.json")
}

/// Определяет папку пользователя «Загрузки» (`FOLDERID_Downloads` с fallback на `%USERPROFILE%\Downloads`).
pub fn resolve_downloads_dir() -> Result<PathBuf, String> {
    let dir = resolve_known_downloads_dir().or_else(fallback_userprofile_downloads).ok_or_else(|| {
        "Не удалось определить папку пользователя «Загрузки» (Downloads)".to_string()
    })?;

    if !dir.exists() {
        std::fs::create_dir_all(&dir).map_err(|err| {
            format!(
                "Не удалось создать папку «Загрузки» ({}): {err}",
                dir.display()
            )
        })?;
    }

    Ok(dir)
}

#[cfg(windows)]
fn resolve_known_downloads_dir() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::ptr;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath};

    let mut raw_ptr: *mut u16 = ptr::null_mut();
    // SAFETY: `FOLDERID_Downloads` — валидный статический GUID, `raw_ptr` освобождается ниже через `CoTaskMemFree`.
    let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_Downloads, 0, ptr::null_mut(), &mut raw_ptr) };
    if raw_ptr.is_null() {
        return None;
    }

    let result = if hr == 0 {
        // SAFETY: `SHGetKnownFolderPath` при S_OK возвращает null-terminated UTF-16 строку.
        let mut len = 0usize;
        while len < 32768 {
            // SAFETY: чтение в пределах строки до завершающего нуля.
            let ch = unsafe { *raw_ptr.add(len) };
            if ch == 0 {
                break;
            }
            len += 1;
        }
        if len > 0 {
            // SAFETY: срез длины `len` валиден и выровнен.
            let slice = unsafe { std::slice::from_raw_parts(raw_ptr, len) };
            Some(PathBuf::from(OsString::from_wide(slice)))
        } else {
            None
        }
    } else {
        None
    };

    // SAFETY: память выделена Windows через CoTaskMemAlloc для SHGetKnownFolderPath.
    unsafe {
        CoTaskMemFree(raw_ptr.cast());
    }

    result
}

#[cfg(not(windows))]
fn resolve_known_downloads_dir() -> Option<PathBuf> {
    None
}

fn fallback_userprofile_downloads() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|val| !val.is_empty())
        .map(|home| PathBuf::from(home).join("Downloads"))
}

/// Проверяет и очищает имя файла для безопасной записи в папку «Загрузки».
pub fn sanitize_download_filename(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Сервер не передал имя файла для скачивания".to_string());
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains('\0') {
        return Err(format!("Недопустимые разделители пути в имени файла: \"{trimmed}\""));
    }
    if trimmed == "." || trimmed == ".." || trimmed.ends_with('.') || trimmed.ends_with(' ') {
        return Err(format!("Недопустимое имя файла: \"{trimmed}\""));
    }

    let forbidden = ['<', '>', ':', '"', '|', '?', '*'];
    if trimmed
        .chars()
        .any(|c| c.is_control() || forbidden.contains(&c))
    {
        return Err(format!("Недопустимые символы Windows в имени файла: \"{trimmed}\""));
    }

    Ok(trimmed.to_string())
}

/// Проверяет состояние всех программ режима `download` по `downloads_state.json`
/// и наличию файлов на диске; удалённые вручную файлы автоматически очищаются из состояния.
pub fn scan_downloaded_apps(apps: &[AppConfig]) -> Result<HashMap<String, DownloadedAppRecord>, String> {
    scan_downloaded_apps_at(apps, &downloads_state_path())
}

fn scan_downloaded_apps_at(
    apps: &[AppConfig],
    state_path: &Path,
) -> Result<HashMap<String, DownloadedAppRecord>, String> {
    let _guard = STATE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut state = load_state_from_path(state_path)?;
    let mut dirty = false;
    let mut active = HashMap::new();

    for app in apps {
        if app.effective_install_mode() != InstallMode::Download {
            continue;
        }
        let Some(record) = state.get(&app.id).cloned() else {
            continue;
        };

        let path = Path::new(&record.file_path);
        if is_existing_local_file(path) {
            active.insert(app.id.clone(), record);
        } else {
            logger::log_line(&format!(
                "Режим download: файл для \"{}\" больше не найден ({}), статус сброшен",
                app.id, record.file_path
            ));
            state.remove(&app.id);
            dirty = true;
        }
    }

    if dirty {
        save_state_to_path(state_path, &state)?;
    }

    Ok(active)
}

/// Возвращает сохранённый путь к скачанному файлу для программы, если он записан в состоянии.
pub fn get_recorded_file_path(app_id: &str) -> Result<Option<PathBuf>, String> {
    let state_path = downloads_state_path();
    let _guard = STATE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let state = load_state_from_path(&state_path)?;
    Ok(state
        .get(app_id)
        .filter(|rec| !rec.file_path.trim().is_empty())
        .map(|rec| PathBuf::from(&rec.file_path)))
}

/// Сохраняет запись о новом скачанном файле и только после этого удаляет предыдущий файл
/// в «Загрузках», если имя файла изменилось (например, `rufus-4.16.exe` -> `rufus-4.17.exe`).
pub fn save_download_record_and_cleanup_old(
    app_id: &str,
    version: String,
    tag: String,
    new_path: &Path,
    filename: String,
    old_path: Option<&Path>,
    downloads_dir: &Path,
) -> Result<(), String> {
    let state_path = downloads_state_path();
    let new_path_str = new_path.to_string_lossy().into_owned();
    let record = DownloadedAppRecord {
        version,
        tag: Some(tag),
        file_path: new_path_str,
        filename,
        downloaded_at_unix: current_unix_timestamp(),
    };

    {
        let _guard = STATE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = load_state_from_path(&state_path)?;
        state.insert(app_id.to_string(), record);
        save_state_to_path(&state_path, &state)?;
    }

    if let Some(prev_path) = old_path {
        cleanup_previous_download_file(prev_path, new_path, downloads_dir, app_id);
    }

    Ok(())
}

fn cleanup_previous_download_file(
    prev_path: &Path,
    new_path: &Path,
    downloads_dir: &Path,
    app_id: &str,
) {
    if paths_match(prev_path, new_path) {
        return;
    }
    if !is_path_inside_dir(prev_path, downloads_dir) {
        logger::log_line(&format!(
            "Пропущено удаление старого файла вне папки Загрузки для \"{app_id}\": {}",
            prev_path.display()
        ));
        return;
    }

    match std::fs::remove_file(prev_path) {
        Ok(()) => logger::log_line(&format!(
            "Удалён устаревший файл для \"{app_id}\": {}",
            prev_path.display()
        )),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => logger::log_line(&format!(
            "Не удалось удалить предыдущий файл для \"{app_id}\" ({}): {err}",
            prev_path.display()
        )),
    }
}

/// Удаляет сохранённый файл из папки «Загрузки» (если существует) и очищает запись в `downloads_state.json`.
pub fn remove_downloaded_app(app_id: &str) -> Result<(), String> {
    let downloads_dir = resolve_downloads_dir()?;
    remove_downloaded_app_at(app_id, &downloads_state_path(), &downloads_dir)
}

fn remove_downloaded_app_at(
    app_id: &str,
    state_path: &Path,
    downloads_dir: &Path,
) -> Result<(), String> {
    let _guard = STATE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut state = load_state_from_path(state_path)?;
    let Some(record) = state.remove(app_id) else {
        return Err("Скачанный файл не найден в журнале загрузок".to_string());
    };

    let target_path = PathBuf::from(&record.file_path);
    if !is_path_inside_dir(&target_path, downloads_dir) {
        return Err("Путь к удаляемому файлу находится вне папки «Загрузки»".to_string());
    }

    match std::fs::remove_file(&target_path) {
        Ok(()) => logger::log_line(&format!(
            "Режим download: удалён файл {} для \"{app_id}\"",
            target_path.display()
        )),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            logger::log_line(&format!(
                "Режим download: файл {} уже отсутствует на диске, очищаем запись для \"{app_id}\"",
                target_path.display()
            ));
        }
        Err(err) => {
            return Err(format!(
                "Не удалось удалить файл «{}» (возможно, программа сейчас запущена): {err}",
                record.filename
            ));
        }
    }

    save_state_to_path(state_path, &state)?;
    Ok(())
}

/// Открывает Проводник Windows и выделяет скачанный файл указанной программы.
pub fn open_app_download_in_folder(app_id: &str) -> Result<(), String> {
    let downloads_dir = resolve_downloads_dir()?;
    let state_path = downloads_state_path();

    let record_path = {
        let _guard = STATE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = load_state_from_path(&state_path)?;
        let Some(record) = state.get(app_id).cloned() else {
            return Err("Скачанный файл для этой программы не найден в журнале загрузок".to_string());
        };
        let path = PathBuf::from(&record.file_path);
        if !is_existing_local_file(&path) {
            state.remove(app_id);
            let _ = save_state_to_path(&state_path, &state);
            return Err("Файл больше не найден в папке «Загрузки». Нажмите «Проверить обновления» или скачайте программу заново.".to_string());
        }
        path
    };

    if !is_path_inside_dir(&record_path, &downloads_dir) {
        return Err("Путь к файлу находится вне папки «Загрузки»".to_string());
    }

    launch_explorer_select(&record_path)
}

#[cfg(windows)]
fn launch_explorer_select(file_path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    let raw_display = file_path.to_string_lossy();
    let display_path = strip_verbatim_prefix(&raw_display);
    if display_path.contains('"') {
        return Err("Недопустимый символ кавычки в пути файла".to_string());
    }

    Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{display_path}\""))
        .spawn()
        .map_err(|err| format!("Не удалось открыть Проводник для файла {display_path}: {err}"))?;

    Ok(())
}

#[cfg(not(windows))]
fn launch_explorer_select(_file_path: &Path) -> Result<(), String> {
    Err("Открытие в Проводнике поддерживается только в Windows".to_string())
}

#[cfg(windows)]
fn strip_verbatim_prefix(path: &str) -> &str {
    path.strip_prefix(r"\\?\").unwrap_or(path)
}

fn load_state_from_path(path: &Path) -> Result<HashMap<String, DownloadedAppRecord>, String> {
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            if raw.trim().is_empty() {
                return Ok(HashMap::new());
            }
            serde_json::from_str(&raw).map_err(|err| {
                format!(
                    "Не удалось разобрать журнал загрузок {}: {err}",
                    path.display()
                )
            })
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(HashMap::new()),
        Err(err) => Err(format!(
            "Не удалось прочитать журнал загрузок {}: {err}",
            path.display()
        )),
    }
}

fn save_state_to_path(
    path: &Path,
    state: &HashMap<String, DownloadedAppRecord>,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            format!(
                "Не удалось создать директорию данных {}: {err}",
                parent.display()
            )
        })?;
    }

    let serialized = serde_json::to_string_pretty(state)
        .map_err(|err| format!("Не удалось сериализовать журнал загрузок: {err}"))?;

    let tmp_path = path.with_extension(format!("tmp.{}", std::process::id()));
    {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)
            .map_err(|err| {
                format!(
                    "Не удалось создать временный файл состояния {}: {err}",
                    tmp_path.display()
                )
            })?;
        file.write_all(serialized.as_bytes()).map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("Ошибка записи временного файла состояния: {err}")
        })?;
        file.flush().map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("Ошибка сохранения временного файла состояния: {err}")
        })?;
    }

    std::fs::rename(&tmp_path, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp_path);
        format!(
            "Не удалось обновить файл состояния {}: {err}",
            path.display()
        )
    })
}

fn is_existing_local_file(path: &Path) -> bool {
    let Some(raw) = path.to_str() else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return false;
    }
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

fn is_path_inside_dir(candidate: &Path, dir: &Path) -> bool {
    if let (Ok(canon_cand), Ok(canon_dir)) = (std::fs::canonicalize(candidate), std::fs::canonicalize(dir)) {
        return canon_cand.starts_with(&canon_dir);
    }
    let norm_cand = normalize_for_compare(candidate);
    let norm_dir = normalize_for_compare(dir);
    !norm_cand.is_empty() && norm_cand != norm_dir && norm_cand.starts_with(&format!("{norm_dir}\\"))
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    normalize_for_compare(a) == normalize_for_compare(b)
}

fn normalize_for_compare(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn current_unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_download_filenames_strictly() {
        assert_eq!(
            sanitize_download_filename("rufus-4.16.exe").ok(),
            Some("rufus-4.16.exe".to_string())
        );
        assert!(sanitize_download_filename("").is_err());
        assert!(sanitize_download_filename("../evil.exe").is_err());
        assert!(sanitize_download_filename(r"sub\evil.exe").is_err());
        assert!(sanitize_download_filename("bad:name.exe").is_err());
        assert!(sanitize_download_filename("trailingdot.").is_err());
    }

    #[test]
    fn saves_loads_cleans_missing_and_removes_old_file_after_upgrade() -> Result<(), String> {
        let base = std::env::temp_dir().join(format!("obnovshik-dl-test-{}", std::process::id()));
        let downloads_dir = base.join("Downloads");
        std::fs::create_dir_all(&downloads_dir).map_err(|e| e.to_string())?;

        let old_file = downloads_dir.join("rufus-4.15.exe");
        let new_file = downloads_dir.join("rufus-4.16.exe");
        std::fs::write(&old_file, b"old-binary").map_err(|e| e.to_string())?;
        std::fs::write(&new_file, b"new-binary").map_err(|e| e.to_string())?;

        let state_file = base.join("downloads_state.json");
        let mut state = HashMap::new();
        state.insert(
            "rufus".to_string(),
            DownloadedAppRecord {
                version: "4.16".to_string(),
                tag: Some("v4.16".to_string()),
                file_path: new_file.to_string_lossy().into_owned(),
                filename: "rufus-4.16.exe".to_string(),
                downloaded_at_unix: 100,
            },
        );
        save_state_to_path(&state_file, &state)?;

        cleanup_previous_download_file(&old_file, &new_file, &downloads_dir, "rufus");
        assert!(!old_file.exists());
        assert!(new_file.exists());

        // Повторная очистка уже удалённого файла не падает.
        cleanup_previous_download_file(&old_file, &new_file, &downloads_dir, "rufus");

        let loaded = load_state_from_path(&state_file)?;
        assert_eq!(loaded.get("rufus").map(|r| r.version.as_str()), Some("4.16"));

        let missing_file = downloads_dir.join("deleted.exe");
        let mut stale_state = loaded;
        stale_state.insert(
            "missing-app".to_string(),
            DownloadedAppRecord {
                version: "1.0.0".to_string(),
                tag: Some("v1.0.0".to_string()),
                file_path: missing_file.to_string_lossy().into_owned(),
                filename: "deleted.exe".to_string(),
                downloaded_at_unix: 101,
            },
        );
        save_state_to_path(&state_file, &stale_state)?;

        let apps = vec![
            AppConfig {
                id: "rufus".to_string(),
                name: "Rufus".to_string(),
                category: "Утилиты".to_string(),
                description: "USB".to_string(),
                registry_patterns: vec![],
                registry_pattern: None,
                process_name: String::new(),
                extra_process_names: vec![],
                repo: Some("pbatard/rufus".to_string()),
                installer_mask: "rufus-*.exe".to_string(),
                installer_exclude: vec![],
                silent_args: vec![],
                install_mode: Some(InstallMode::Download),
                homepage_url: None,
                source: None,
            },
            AppConfig {
                id: "missing-app".to_string(),
                name: "Missing".to_string(),
                category: "Утилиты".to_string(),
                description: "Missing".to_string(),
                registry_patterns: vec![],
                registry_pattern: None,
                process_name: String::new(),
                extra_process_names: vec![],
                repo: Some("o/m".to_string()),
                installer_mask: "deleted.exe".to_string(),
                installer_exclude: vec![],
                silent_args: vec![],
                install_mode: Some(InstallMode::Download),
                homepage_url: None,
                source: None,
            },
        ];

        let scanned = scan_downloaded_apps_at(&apps, &state_file)?;
        assert!(scanned.contains_key("rufus"));
        assert!(!scanned.contains_key("missing-app"));
        let after_cleanup = load_state_from_path(&state_file)?;
        assert!(!after_cleanup.contains_key("missing-app"));

        let outside_file = base.join("outside.exe");
        std::fs::write(&outside_file, b"keep").map_err(|e| e.to_string())?;
        let mut outside_state = after_cleanup.clone();
        outside_state.insert(
            "outside".to_string(),
            DownloadedAppRecord {
                version: "1.0".to_string(),
                tag: None,
                file_path: outside_file.to_string_lossy().into_owned(),
                filename: "outside.exe".to_string(),
                downloaded_at_unix: 102,
            },
        );
        save_state_to_path(&state_file, &outside_state)?;
        assert!(remove_downloaded_app_at("outside", &state_file, &downloads_dir).is_err());
        assert!(outside_file.exists());

        remove_downloaded_app_at("rufus", &state_file, &downloads_dir)?;
        assert!(!new_file.exists());
        let after_remove = load_state_from_path(&state_file)?;
        assert!(!after_remove.contains_key("rufus"));

        let missing_dl = downloads_dir.join("already-gone.exe");
        let mut missing_state = after_remove;
        missing_state.insert(
            "gone".to_string(),
            DownloadedAppRecord {
                version: "2.0".to_string(),
                tag: None,
                file_path: missing_dl.to_string_lossy().into_owned(),
                filename: "already-gone.exe".to_string(),
                downloaded_at_unix: 103,
            },
        );
        save_state_to_path(&state_file, &missing_state)?;
        remove_downloaded_app_at("gone", &state_file, &downloads_dir)?;
        assert!(!load_state_from_path(&state_file)?.contains_key("gone"));

        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }
}
