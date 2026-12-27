use crate::downloads_state::resolve_downloads_dir;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, TryLockError};
use std::time::Instant;

const APP_DIR_NAME: &str = "Obnovshik";
const LEGACY_APP_DIR_NAME: &str = "Обновщик";
const DOWNLOADS_STATE_FILE: &str = "downloads_state.json";
const LOG_FILE_NAME: &str = "obnovshik.log";
const LOG_BACKUP_FILE_NAME: &str = "obnovshik.log.old";
const MAX_LOG_BYTES: u64 = 1024 * 1024;
const MAX_READ_LOG_BYTES: usize = 200 * 1024;
const MAX_EXPORT_LOG_BYTES: usize = 2 * 1024 * 1024;

static LOG_MUTEX: Mutex<()> = Mutex::new(());
static START_TIME: OnceLock<Instant> = OnceLock::new();

/// Результат экспорта диагностического лога в папку «Загрузки».
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct ExportedLogFile {
    pub file_name: String,
    pub file_path: String,
}

fn resolve_base_data_dir_with_flag() -> (PathBuf, bool) {
    match std::env::var_os("LOCALAPPDATA").filter(|val| !val.is_empty()) {
        Some(val) => (PathBuf::from(val), false),
        None => (std::env::temp_dir(), true),
    }
}

fn resolve_base_data_dir() -> PathBuf {
    resolve_base_data_dir_with_flag().0
}

/// Возвращает путь к директории данных приложения `%LOCALAPPDATA%\Obnovshik` (или `%TEMP%\Obnovshik`).
pub fn app_data_dir() -> PathBuf {
    resolve_base_data_dir().join(APP_DIR_NAME)
}

/// Возвращает устаревший путь к директории данных `%LOCALAPPDATA%\Обновщик` для миграции.
pub fn legacy_app_data_dir() -> PathBuf {
    resolve_base_data_dir().join(LEGACY_APP_DIR_NAME)
}

/// Возвращает путь к диагностическому логу в `%LOCALAPPDATA%\Obnovshik\obnovshik.log`.
pub fn log_file_path() -> PathBuf {
    app_data_dir().join(LOG_FILE_NAME)
}

/// Возвращает строковое представление пути к лог-файлу для показа в сообщениях об ошибках.
pub fn log_path_display() -> String {
    log_file_path().display().to_string()
}

fn current_exe_display() -> String {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|err| format!("<не удалось определить: {err}>"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RotateOutcome {
    NotNeeded,
    Rotated,
    Truncated,
}

/// Ротирует лог в `obnovshik.log.old` при достижении `max_bytes`.
/// При сбое `rename` сначала пробует удалить старый `.old` и повторить перенос,
/// а если и это не удалось — усекает текущий лог, исключая бесконечный рост файла.
fn rotate_log_if_needed(path: &Path, max_bytes: u64) -> RotateOutcome {
    let too_large = std::fs::metadata(path)
        .map(|meta| meta.len() >= max_bytes)
        .unwrap_or(false);
    if !too_large {
        return RotateOutcome::NotNeeded;
    }

    let backup_path = path.with_file_name(LOG_BACKUP_FILE_NAME);
    if std::fs::rename(path, &backup_path).is_ok() {
        return RotateOutcome::Rotated;
    }

    let _ = std::fs::remove_file(&backup_path);
    if std::fs::rename(path, &backup_path).is_ok() {
        return RotateOutcome::Rotated;
    }

    if OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .is_ok()
    {
        return RotateOutcome::Truncated;
    }

    RotateOutcome::NotNeeded
}

fn write_rotate_marker(file: &mut std::fs::File, outcome: RotateOutcome) {
    match outcome {
        RotateOutcome::NotNeeded => {}
        RotateOutcome::Rotated => {
            let _ = writeln!(
                file,
                "--- Предыдущий лог (≥ 1 МБ) перенесён в {LOG_BACKUP_FILE_NAME} ---"
            );
        }
        RotateOutcome::Truncated => {
            let _ = writeln!(
                file,
                "--- Предыдущий лог (≥ 1 МБ) усечён: не удалось перенести его в {LOG_BACKUP_FILE_NAME} ---"
            );
        }
    }
}

/// Инициализирует сессию логирования на старте приложения, при необходимости ротирует файл в `.old`
/// и запускает безопасную одноразовую миграцию `downloads_state.json`.
pub fn init_session() {
    let _ = START_TIME.set(Instant::now());
    let (base_dir, used_temp_fallback) = resolve_base_data_dir_with_flag();
    let data_dir = base_dir.join(APP_DIR_NAME);
    let path = data_dir.join(LOG_FILE_NAME);
    let exe_display = current_exe_display();
    let wall_ts = current_local_timestamp_for_log();

    {
        let _guard = LOG_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let rotated = rotate_log_if_needed(&path, MAX_LOG_BYTES);

        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            write_rotate_marker(&mut file, rotated);
            if used_temp_fallback {
                let _ = writeln!(
                    file,
                    "[{wall_ts}] [+0мс] ПРЕДУПРЕЖДЕНИЕ: переменная LOCALAPPDATA не задана или пуста; используется временный каталог {}",
                    data_dir.display()
                );
                eprintln!(
                    "Обновщик: LOCALAPPDATA не задана или пуста; данные и лог пишутся в {}",
                    data_dir.display()
                );
            }
            let _ = writeln!(
                file,
                "[{wall_ts}] === Запуск Обновщик v{} (PID {}) ===",
                env!("CARGO_PKG_VERSION"),
                std::process::id()
            );
            let _ = writeln!(
                file,
                "[{wall_ts}] Окружение: version={}, exe={}, app_data_dir={}",
                env!("CARGO_PKG_VERSION"),
                exe_display,
                data_dir.display()
            );
        }
    }

    migrate_legacy_downloads_state();
}

/// Одноразово переносит `downloads_state.json` из `%LOCALAPPDATA%\Обновщик` в `%LOCALAPPDATA%\Obnovshik`,
/// если целевой файл ещё отсутствует. Ошибки не прерывают запуск и фиксируются в логе.
pub fn migrate_legacy_downloads_state() {
    let legacy_dir = legacy_app_data_dir();
    let new_dir = app_data_dir();

    match migrate_downloads_state_between_dirs(&legacy_dir, &new_dir) {
        Ok(true) => log_line(&format!(
            "Выполнена миграция {DOWNLOADS_STATE_FILE} из {} в {}",
            legacy_dir.display(),
            new_dir.display()
        )),
        Ok(false) => {}
        Err(err) => log_line(&format!("Ошибка миграции {DOWNLOADS_STATE_FILE}: {err}")),
    }
}

fn migrate_downloads_state_between_dirs(legacy_dir: &Path, new_dir: &Path) -> Result<bool, String> {
    let legacy_file = legacy_dir.join(DOWNLOADS_STATE_FILE);
    let new_file = new_dir.join(DOWNLOADS_STATE_FILE);

    match new_file.try_exists() {
        Ok(true) => return Ok(false),
        Ok(false) => {}
        Err(err) => {
            return Err(format!(
                "не удалось проверить целевой файл {}: {err}",
                new_file.display()
            ));
        }
    }

    match legacy_file.try_exists() {
        Ok(false) => return Ok(false),
        Ok(true) => {}
        Err(err) => {
            return Err(format!(
                "не удалось проверить старый файл {}: {err}",
                legacy_file.display()
            ));
        }
    }

    std::fs::create_dir_all(new_dir).map_err(|err| {
        format!(
            "не удалось создать директорию {}: {err}",
            new_dir.display()
        )
    })?;

    let temp_file = new_dir.join(format!("{DOWNLOADS_STATE_FILE}.migrate.tmp"));
    if let Err(err) = std::fs::copy(&legacy_file, &temp_file) {
        let _ = std::fs::remove_file(&temp_file);
        return Err(format!(
            "не удалось скопировать {} во временный файл {}: {err}",
            legacy_file.display(),
            temp_file.display()
        ));
    }

    if let Err(err) = std::fs::rename(&temp_file, &new_file) {
        let _ = std::fs::remove_file(&temp_file);
        return Err(format!(
            "не удалось завершить перенос во {} : {err}",
            new_file.display()
        ));
    }

    Ok(true)
}

/// Добавляет диагностическую строку в лог-файл с локальным временем и смещением от запуска процесса.
pub fn log_line(message: &str) {
    let path = log_file_path();
    let elapsed_ms = START_TIME
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis();
    let wall_ts = current_local_timestamp_for_log();

    let _guard = LOG_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let rotated = rotate_log_if_needed(&path, MAX_LOG_BYTES);

    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        write_rotate_marker(&mut file, rotated);
        let _ = writeln!(file, "[{wall_ts}] [+{elapsed_ms}мс] {message}");
    }
}

/// Неблокирующая запись строки для panic-хука: если `LOG_MUTEX` уже удерживается текущим
/// или другим потоком, пишет в `stderr`, исключая deadlock при панике под блокировкой лога.
pub fn log_line_try_lock(message: &str) {
    let path = log_file_path();
    let elapsed_ms = START_TIME
        .get()
        .map(|started| started.elapsed().as_millis())
        .unwrap_or(0);
    let wall_ts = current_local_timestamp_for_log();

    if !write_log_line_try_lock(&LOG_MUTEX, &path, &wall_ts, elapsed_ms, message) {
        eprintln!("[{wall_ts}] [+{elapsed_ms}мс] {message}");
    }
}

fn write_log_line_try_lock(
    mutex: &Mutex<()>,
    path: &Path,
    wall_ts: &str,
    elapsed_ms: u128,
    message: &str,
) -> bool {
    let _guard = match mutex.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(TryLockError::WouldBlock) => return false,
    };

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{wall_ts}] [+{elapsed_ms}мс] {message}");
    }
    true
}

/// Безопасно читает диагностический лог (последние ~200 КБ) для просмотра в интерфейсе.
pub fn read_app_log() -> Result<String, String> {
    let path = log_file_path();
    let _guard = LOG_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    read_app_log_from_path(&path, MAX_READ_LOG_BYTES)
}

fn format_empty_log_notice(path: &Path, status_note: &str) -> String {
    format!(
        "Обновщик v{}\nИсполняемый файл: {}\nПуть к логу: {}\n\n{status_note}",
        env!("CARGO_PKG_VERSION"),
        current_exe_display(),
        path.display()
    )
}

fn decode_log_tail_utf8(raw: &[u8]) -> String {
    let mut start = 0usize;
    while start < raw.len() && (raw[start] & 0xC0) == 0x80 {
        start += 1;
    }

    let aligned = &raw[start..];
    if let Some(nl_pos) = aligned.iter().position(|&b| b == b'\n') {
        if nl_pos <= 4096 && nl_pos + 1 < aligned.len() {
            return String::from_utf8_lossy(&aligned[nl_pos + 1..]).into_owned();
        }
    }

    String::from_utf8_lossy(aligned).into_owned()
}

fn read_tail_bytes(path: &Path, max_bytes: usize) -> Result<Option<(Vec<u8>, bool)>, String> {
    let mut file = match OpenOptions::new().read(true).open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "Не удалось открыть файл лога {}: {err}",
                path.display()
            ));
        }
    };

    let len = file
        .metadata()
        .map_err(|err| format!("Не удалось получить размер лога {}: {err}", path.display()))?
        .len();

    if len == 0 {
        return Ok(Some((Vec::new(), false)));
    }

    let truncated = len > max_bytes as u64;
    if truncated {
        let offset = len.saturating_sub(max_bytes as u64);
        file.seek(SeekFrom::Start(offset))
            .map_err(|err| format!("Не удалось перейти к концу лога {}: {err}", path.display()))?;
    }

    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer)
        .map_err(|err| format!("Не удалось прочитать файл лога {}: {err}", path.display()))?;

    Ok(Some((buffer, truncated)))
}

fn read_combined_tail_bytes(
    log_path: &Path,
    max_bytes: usize,
) -> Result<Option<(Vec<u8>, bool)>, String> {
    let backup_path = log_path.with_file_name(LOG_BACKUP_FILE_NAME);
    let current_len = match std::fs::metadata(log_path) {
        Ok(meta) => Some(meta.len()),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => {
            return Err(format!(
                "Не удалось получить размер лога {}: {err}",
                log_path.display()
            ));
        }
    };
    let backup_len = match std::fs::metadata(&backup_path) {
        Ok(meta) => Some(meta.len()),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => {
            return Err(format!(
                "Не удалось получить размер архивного лога {}: {err}",
                backup_path.display()
            ));
        }
    };

    if current_len.is_none() && backup_len.is_none() {
        return Ok(None);
    }

    if current_len.unwrap_or(0) >= max_bytes as u64 {
        let current = read_tail_bytes(log_path, max_bytes)?;
        return Ok(current.map(|(bytes, cur_truncated)| {
            (bytes, cur_truncated || backup_len.unwrap_or(0) > 0)
        }));
    }

    let current_part = if current_len.is_some() {
        read_tail_bytes(log_path, max_bytes)?.unwrap_or((Vec::new(), false))
    } else {
        (Vec::new(), false)
    };

    let remaining = max_bytes.saturating_sub(current_part.0.len());
    let backup_part = if backup_len.unwrap_or(0) > 0 && remaining > 0 {
        read_tail_bytes(&backup_path, remaining)?.unwrap_or((Vec::new(), false))
    } else {
        (Vec::new(), backup_len.unwrap_or(0) > 0)
    };

    if backup_part.0.is_empty() && current_part.0.is_empty() {
        return Ok(Some((Vec::new(), false)));
    }
    if backup_part.0.is_empty() {
        return Ok(Some((current_part.0, current_part.1 || backup_part.1)));
    }
    if current_part.0.is_empty() {
        return Ok(Some((backup_part.0, backup_part.1)));
    }

    let needs_nl = !backup_part.0.ends_with(b"\n");
    let mut combined =
        Vec::with_capacity(backup_part.0.len() + usize::from(needs_nl) + current_part.0.len());
    combined.extend_from_slice(&backup_part.0);
    if needs_nl {
        combined.push(b'\n');
    }
    combined.extend_from_slice(&current_part.0);

    let mut truncated = backup_part.1 || current_part.1;
    if combined.len() > max_bytes {
        let drop_len = combined.len() - max_bytes;
        combined.drain(..drop_len);
        truncated = true;
    }

    Ok(Some((combined, truncated)))
}

fn read_app_log_from_path(log_path: &Path, max_bytes: usize) -> Result<String, String> {
    match read_combined_tail_bytes(log_path, max_bytes)? {
        None => Ok(format_empty_log_notice(
            log_path,
            "Файл диагностического лога пока отсутствует и не содержит записей.",
        )),
        Some((bytes, _)) if bytes.is_empty() => Ok(format_empty_log_notice(
            log_path,
            "Файл диагностического лога пока пуст.",
        )),
        Some((bytes, truncated)) => {
            let text = if truncated {
                let tail = decode_log_tail_utf8(&bytes);
                let approx_kb = max_bytes / 1024;
                format!("[... показаны последние ~{approx_kb} КБ лога ...]\n{tail}")
            } else {
                String::from_utf8_lossy(&bytes).into_owned()
            };

            if text.trim().is_empty() {
                return Ok(format_empty_log_notice(
                    log_path,
                    "Файл диагностического лога пока пуст.",
                ));
            }

            Ok(text)
        }
    }
}

#[cfg(windows)]
fn get_local_system_time() -> windows_sys::Win32::Foundation::SYSTEMTIME {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;

    let mut st = SYSTEMTIME {
        wYear: 0,
        wMonth: 0,
        wDayOfWeek: 0,
        wDay: 0,
        wHour: 0,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    };
    // SAFETY: `st` — инициализированная структура `SYSTEMTIME`, передаваемая по валидному мутабельному указателю.
    unsafe {
        GetLocalTime(&mut st);
    }
    st
}

#[cfg(windows)]
fn current_local_timestamp_for_log() -> String {
    let st = get_local_system_time();
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
    )
}

#[cfg(windows)]
fn current_local_timestamp_for_filename() -> String {
    let st = get_local_system_time();
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

#[cfg(not(windows))]
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[cfg(not(windows))]
fn current_local_timestamp_for_log() -> String {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let days = total_secs.div_euclid(86_400);
    let sod = total_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;
    let millis = dur.subsec_millis();
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}.{millis:03} UTC")
}

#[cfg(not(windows))]
fn current_local_timestamp_for_filename() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix-{secs}")
}

/// Экспортирует склеенные `obnovshik.log.old` + `obnovshik.log` (хвост до 2 МБ) в папку «Загрузки» как `.txt`,
/// добавляя в конец версию приложения и (при наличии) текст ошибки фронтенда.
pub fn export_log_to_downloads(frontend_error: Option<String>) -> Result<ExportedLogFile, String> {
    let downloads_dir = resolve_downloads_dir()?;
    let log_path = log_file_path();

    let snapshot = {
        let _guard = LOG_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        read_combined_tail_bytes(&log_path, MAX_EXPORT_LOG_BYTES)?
    };

    let timestamp = current_local_timestamp_for_filename();
    let exported = export_log_snapshot_to_dir(
        snapshot.as_ref(),
        &log_path,
        &downloads_dir,
        &timestamp,
        frontend_error.as_deref(),
    )?;

    log_line(&format!(
        "Диагностический лог сохранён в Загрузки: {}",
        exported.file_path
    ));

    Ok(exported)
}

fn open_unique_export_file(
    downloads_dir: &Path,
    timestamp: &str,
) -> Result<(String, PathBuf, std::fs::File), String> {
    if !downloads_dir.exists() {
        std::fs::create_dir_all(downloads_dir).map_err(|err| {
            format!(
                "Не удалось создать папку для экспорта ({}): {err}",
                downloads_dir.display()
            )
        })?;
    }

    for suffix in 0usize..100 {
        let file_name = if suffix == 0 {
            format!("obnovshik-log-{timestamp}.txt")
        } else {
            format!("obnovshik-log-{timestamp}-{suffix}.txt")
        };
        let candidate = downloads_dir.join(&file_name);
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => return Ok((file_name, candidate, file)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "Не удалось создать файл лога {}: {err}",
                    candidate.display()
                ));
            }
        }
    }

    Err(format!(
        "Не удалось подобрать уникальное имя файла для лога в {}",
        downloads_dir.display()
    ))
}

fn export_log_snapshot_to_dir(
    snapshot: Option<&(Vec<u8>, bool)>,
    log_path: &Path,
    downloads_dir: &Path,
    timestamp: &str,
    frontend_error: Option<&str>,
) -> Result<ExportedLogFile, String> {
    let (file_name, candidate_path, mut out_file) =
        open_unique_export_file(downloads_dir, timestamp)?;

    let write_res: std::io::Result<()> = (|| {
        let ended_with_newline = match snapshot {
            Some((bytes, truncated)) if !bytes.is_empty() => {
                if *truncated {
                    let approx_kb = MAX_EXPORT_LOG_BYTES / 1024;
                    writeln!(out_file, "[... показаны последние ~{approx_kb} КБ лога ...]")?;
                    let body = decode_log_tail_utf8(bytes);
                    out_file.write_all(body.as_bytes())?;
                    body.ends_with('\n')
                } else {
                    out_file.write_all(bytes)?;
                    bytes.ends_with(b"\n")
                }
            }
            _ => {
                writeln!(
                    out_file,
                    "--- Файл диагностического лога ({LOG_FILE_NAME}) пока отсутствует или пуст ---"
                )?;
                true
            }
        };

        if !ended_with_newline {
            writeln!(out_file)?;
        }

        writeln!(out_file)?;
        writeln!(out_file, "--- Диагностическая информация (Обновщик) ---")?;
        writeln!(
            out_file,
            "Версия приложения: Обновщик v{}",
            env!("CARGO_PKG_VERSION")
        )?;
        writeln!(out_file, "Исполняемый файл: {}", current_exe_display())?;
        writeln!(
            out_file,
            "Каталог данных: {}",
            log_path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| app_data_dir().display().to_string())
        )?;

        if let Some(err_text) = frontend_error.map(str::trim).filter(|s| !s.is_empty()) {
            writeln!(out_file, "Ошибка интерфейса (Frontend): {err_text}")?;
        }

        out_file.flush()
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&candidate_path);
        return Err(format!(
            "Не удалось записать экспортированный лог {}: {err}",
            candidate_path.display()
        ));
    }

    Ok(ExportedLogFile {
        file_name,
        file_path: candidate_path.display().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(prefix: &str) -> Self {
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "obnovshik-logger-test-{prefix}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn migrates_legacy_downloads_state_only_when_missing() {
        let root = TempTestDir::new("migrate-copy");
        let legacy_dir = root.0.join("Обновщик");
        let new_dir = root.0.join("Obnovshik");
        std::fs::create_dir_all(&legacy_dir).expect("create legacy dir");

        let legacy_state = legacy_dir.join(DOWNLOADS_STATE_FILE);
        let payload = r#"{"rufus":{"version":"4.6","file_path":"C:\\Downloads\\rufus.exe"}}"#;
        std::fs::write(&legacy_state, payload).expect("write legacy downloads_state");

        let migrated =
            migrate_downloads_state_between_dirs(&legacy_dir, &new_dir).expect("migrate succeeds");
        assert!(migrated);

        let new_state = new_dir.join(DOWNLOADS_STATE_FILE);
        assert_eq!(
            std::fs::read_to_string(&new_state).expect("read migrated file"),
            payload
        );
        assert!(legacy_state.exists(), "legacy copy must remain as backup");
        assert!(!new_dir
            .join(format!("{DOWNLOADS_STATE_FILE}.migrate.tmp"))
            .exists());
    }

    #[test]
    fn does_not_overwrite_existing_downloads_state_on_migration() {
        let root = TempTestDir::new("migrate-no-overwrite");
        let legacy_dir = root.0.join("Обновщик");
        let new_dir = root.0.join("Obnovshik");
        std::fs::create_dir_all(&legacy_dir).expect("create legacy dir");
        std::fs::create_dir_all(&new_dir).expect("create new dir");

        std::fs::write(legacy_dir.join(DOWNLOADS_STATE_FILE), r#"{"old":1}"#)
            .expect("write legacy state");
        std::fs::write(new_dir.join(DOWNLOADS_STATE_FILE), r#"{"new":2}"#)
            .expect("write new state");

        let migrated =
            migrate_downloads_state_between_dirs(&legacy_dir, &new_dir).expect("migrate skipped");
        assert!(!migrated);
        assert_eq!(
            std::fs::read_to_string(new_dir.join(DOWNLOADS_STATE_FILE)).expect("read new state"),
            r#"{"new":2}"#
        );
    }

    #[test]
    fn skips_migration_when_legacy_downloads_state_absent() {
        let root = TempTestDir::new("migrate-missing");
        let legacy_dir = root.0.join("Обновщик");
        let new_dir = root.0.join("Obnovshik");

        let migrated =
            migrate_downloads_state_between_dirs(&legacy_dir, &new_dir).expect("no-op succeeds");
        assert!(!migrated);
        assert!(!new_dir.exists());
    }

    #[test]
    fn migration_returns_error_instead_of_panicking_when_target_is_file() {
        let root = TempTestDir::new("migrate-error");
        let legacy_dir = root.0.join("Обновщик");
        let blocked_new_dir = root.0.join("Obnovshik");
        std::fs::create_dir_all(&legacy_dir).expect("create legacy dir");
        std::fs::write(legacy_dir.join(DOWNLOADS_STATE_FILE), "{}").expect("write legacy");
        std::fs::write(&blocked_new_dir, "blocking-file").expect("create blocking file");

        let result = migrate_downloads_state_between_dirs(&legacy_dir, &blocked_new_dir);
        assert!(result.is_err());
    }

    #[test]
    fn reads_missing_and_empty_log_with_version_notice() {
        let root = TempTestDir::new("read-empty");
        let missing_path = root.0.join(LOG_FILE_NAME);

        let missing_text =
            read_app_log_from_path(&missing_path, MAX_READ_LOG_BYTES).expect("read missing");
        assert!(missing_text.contains(env!("CARGO_PKG_VERSION")));
        assert!(missing_text.contains("отсутствует"));

        std::fs::write(&missing_path, "").expect("write empty file");
        let empty_text =
            read_app_log_from_path(&missing_path, MAX_READ_LOG_BYTES).expect("read empty");
        assert!(empty_text.contains(env!("CARGO_PKG_VERSION")));
        assert!(empty_text.contains("пуст"));
    }

    #[test]
    fn reads_small_log_in_full_and_truncates_large_utf8_log_to_tail() {
        let root = TempTestDir::new("read-tail");
        let log_path = root.0.join(LOG_FILE_NAME);

        let small = "=== Запуск Обновщик ===\n[+10мс] Первая запись\n";
        std::fs::write(&log_path, small).expect("write small log");
        let read_small =
            read_app_log_from_path(&log_path, MAX_READ_LOG_BYTES).expect("read small");
        assert_eq!(read_small, small);

        // Формируем файл > 220 КБ с многобайтовыми кириллическими строками.
        let mut big = String::with_capacity(230 * 1024);
        big.push_str("=== Старая строка самого начала ===\n");
        for idx in 0..4500 {
            big.push_str(&format!(
                "[+{idx}мс] Проверка кириллицы на границе буфера: обновление пакета №{idx}\n"
            ));
        }
        big.push_str("[+999999мс] ФИНАЛЬНАЯ СТРОКА ХВОСТА\n");
        std::fs::write(&log_path, &big).expect("write big log");

        let tail = read_app_log_from_path(&log_path, MAX_READ_LOG_BYTES).expect("read tail");
        assert!(tail.starts_with("[... показаны последние ~200 КБ лога ...]"));
        assert!(tail.contains("[+999999мс] ФИНАЛЬНАЯ СТРОКА ХВОСТА"));
        assert!(!tail.contains("=== Старая строка самого начала ==="));
        assert!(!tail.contains('\u{FFFD}'));
    }

    #[test]
    fn exports_log_with_optional_frontend_error_and_unique_names() {
        let root = TempTestDir::new("export-log");
        let data_dir = root.0.join("Obnovshik");
        let downloads_dir = root.0.join("Downloads");
        let log_path = data_dir.join(LOG_FILE_NAME);
        std::fs::create_dir_all(&data_dir).expect("create data dir");

        let log_body = "=== Запуск Обновщик ===\n[+12мс] Сканирование завершено";
        std::fs::write(&log_path, log_body).expect("write log");
        let snapshot = read_tail_bytes(&log_path, MAX_EXPORT_LOG_BYTES)
            .expect("read snapshot")
            .expect("snapshot present");

        let first = export_log_snapshot_to_dir(
            Some(&snapshot),
            &log_path,
            &downloads_dir,
            "2026-12-06_22-40-00",
            Some("Таймаут 15 сек на фронтенде"),
        )
        .expect("export with frontend error");

        assert_eq!(first.file_name, "obnovshik-log-2026-12-06_22-40-00.txt");
        let first_content =
            std::fs::read_to_string(&first.file_path).expect("read exported first file");
        assert!(first_content.contains("[+12мс] Сканирование завершено"));
        assert!(first_content.contains(&format!("Версия приложения: Обновщик v{}", env!("CARGO_PKG_VERSION"))));
        assert!(first_content.contains("Ошибка интерфейса (Frontend): Таймаут 15 сек на фронтенде"));

        // Повторный экспорт в ту же секунду без ошибки интерфейса и без исходного лога.
        let second = export_log_snapshot_to_dir(
            None,
            &log_path,
            &downloads_dir,
            "2026-12-06_22-40-00",
            None,
        )
        .expect("export second without collision");

        assert_eq!(second.file_name, "obnovshik-log-2026-12-06_22-40-00-1.txt");
        let second_content =
            std::fs::read_to_string(&second.file_path).expect("read exported second file");
        assert!(second_content.contains("отсутствует или пуст"));
        assert!(second_content.contains(&format!("Версия приложения: Обновщик v{}", env!("CARGO_PKG_VERSION"))));
        assert!(!second_content.contains("Ошибка интерфейса"));
    }

    #[test]
    fn rotates_log_to_old_backup_instead_of_discarding_history() {
        let root = TempTestDir::new("rotate-log");
        let log_path = root.0.join(LOG_FILE_NAME);
        let backup_path = root.0.join(LOG_BACKUP_FILE_NAME);

        let initial = "x".repeat(200);
        std::fs::write(&log_path, &initial).expect("write initial log");

        assert_eq!(rotate_log_if_needed(&log_path, 500), RotateOutcome::NotNeeded);
        assert!(log_path.exists());
        assert!(!backup_path.exists());

        assert_eq!(rotate_log_if_needed(&log_path, 100), RotateOutcome::Rotated);
        assert!(!log_path.exists());
        assert_eq!(
            std::fs::read_to_string(&backup_path).expect("read rotated backup"),
            initial
        );
    }

    #[test]
    fn rotates_replaces_existing_old_and_truncates_when_rename_impossible() {
        let root = TempTestDir::new("rotate-fallback");
        let log_path = root.0.join(LOG_FILE_NAME);
        let backup_path = root.0.join(LOG_BACKUP_FILE_NAME);

        std::fs::write(&backup_path, "stale-old").expect("write stale backup");
        let fresh = "y".repeat(200);
        std::fs::write(&log_path, &fresh).expect("write current log");
        assert_eq!(rotate_log_if_needed(&log_path, 100), RotateOutcome::Rotated);
        assert_eq!(
            std::fs::read_to_string(&backup_path).expect("read replaced backup"),
            fresh
        );

        // Делаем backup_path непустым каталогом, чтобы и rename, и remove_file гарантированно не прошли.
        let _ = std::fs::remove_file(&backup_path);
        std::fs::create_dir_all(backup_path.join("lock-entry")).expect("create blocking dir");
        std::fs::write(&log_path, "z".repeat(250)).expect("write oversized log");
        assert_eq!(rotate_log_if_needed(&log_path, 100), RotateOutcome::Truncated);
        assert_eq!(
            std::fs::metadata(&log_path).expect("metadata after truncate").len(),
            0
        );
    }

    #[test]
    fn reads_combined_old_and_current_log_tail() {
        let root = TempTestDir::new("read-combined");
        let log_path = root.0.join(LOG_FILE_NAME);
        let backup_path = root.0.join(LOG_BACKUP_FILE_NAME);

        std::fs::write(&backup_path, "строка-из-старого-лога-1\nстрока-из-старого-лога-2")
            .expect("write backup log");
        std::fs::write(&log_path, "строка-из-текущего-лога\n").expect("write current log");

        let full = read_app_log_from_path(&log_path, 4096).expect("read combined");
        assert!(full.contains("строка-из-старого-лога-1"));
        assert!(full.contains("строка-из-старого-лога-2"));
        assert!(full.contains("строка-из-текущего-лога"));
        assert!(!full.contains('\u{FFFD}'));

        let limited = read_combined_tail_bytes(&log_path, 55)
            .expect("read limited combined")
            .expect("present");
        assert!(limited.1, "combined tail must report truncated=true");
        let text = String::from_utf8_lossy(&limited.0);
        assert!(text.contains("строка-из-текущего-лога"));
    }

    #[test]
    fn try_lock_skips_write_when_mutex_is_held_and_writes_when_free() {
        let root = TempTestDir::new("try-lock");
        let log_path = root.0.join(LOG_FILE_NAME);
        let mutex = Mutex::new(());

        {
            let _held = mutex.lock().expect("hold local mutex");
            let wrote = write_log_line_try_lock(
                &mutex,
                &log_path,
                "2026-12-27 12:00:00.000",
                15,
                "PANIC while held",
            );
            assert!(!wrote);
        }
        assert!(!log_path.exists());

        let wrote = write_log_line_try_lock(
            &mutex,
            &log_path,
            "2026-12-27 12:00:01.000",
            25,
            "PANIC when free",
        );
        assert!(wrote);
        let content = std::fs::read_to_string(&log_path).expect("read try_lock output");
        assert!(content.contains("[2026-12-27 12:00:01.000] [+25мс] PANIC when free"));
    }
}
