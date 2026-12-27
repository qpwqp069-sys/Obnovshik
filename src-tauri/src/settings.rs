use crate::logger;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

const SETTINGS_FILE_NAME: &str = "settings.json";
const RENAME_RETRY_DELAYS_MS: &[u64] = &[25, 50, 100];

static SETTINGS_FILE_MUTEX: Mutex<()> = Mutex::new(());
static TEMP_FILE_NONCE: AtomicU64 = AtomicU64::new(0);

fn default_auto_check_updates() -> bool {
    true
}

/// Поведение при нажатии на кнопку закрытия окна (`X`), когда активных задач нет.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CloseBehavior {
    #[default]
    Exit,
    MinimizeToTray,
}

/// Действие после завершения всех фоновых задач, когда окно свёрнуто в трей.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum TrayCompletionBehavior {
    #[default]
    NotifyOnly,
    NotifyAndExit,
}

/// Пользовательские настройки приложения, хранимые в `%LOCALAPPDATA%\Obnovshik\settings.json`.
/// Намеренно без `deny_unknown_fields`, чтобы старые файлы настроек (например, с полями
/// удалённой акции промокодов) читались без сброса пользовательских параметров.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppSettings {
    #[serde(default = "default_auto_check_updates")]
    pub auto_check_updates: bool,
    #[serde(default)]
    pub close_behavior: CloseBehavior,
    #[serde(default)]
    pub tray_completion_behavior: TrayCompletionBehavior,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            auto_check_updates: default_auto_check_updates(),
            close_behavior: CloseBehavior::Exit,
            tray_completion_behavior: TrayCompletionBehavior::NotifyOnly,
        }
    }
}

/// Управляемое состояние настроек с мгновенным неблокирующим чтением (в т.ч. в обработчиках событий окна).
/// Дисковый I/O выполняется вне `RwLock::write()` и вне async-потоков Tokio.
pub struct SettingsState {
    inner: Arc<RwLock<AppSettings>>,
}

impl SettingsState {
    pub fn load_or_default() -> Self {
        let loaded = load_settings();
        Self {
            inner: Arc::new(RwLock::new(loaded)),
        }
    }

    pub fn snapshot(&self) -> AppSettings {
        self.inner
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    pub async fn save_and_update(&self, next: AppSettings) -> Result<AppSettings, String> {
        let updated = AppSettings {
            auto_check_updates: next.auto_check_updates,
            close_behavior: next.close_behavior,
            tray_completion_behavior: next.tray_completion_behavior,
        };
        let inner = Arc::clone(&self.inner);
        let path = settings_file_path();

        tokio::task::spawn_blocking(move || {
            let _file_guard = SETTINGS_FILE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
            save_settings_to_path_unlocked(&path, &updated)?;
            let mut guard = inner.write().unwrap_or_else(|e| e.into_inner());
            *guard = updated.clone();
            Ok(updated)
        })
        .await
        .map_err(|err| format!("Сбой фонового сохранения настроек: {err}"))?
    }
}

/// Возвращает путь к `%LOCALAPPDATA%\Obnovshik\settings.json`.
pub fn settings_file_path() -> PathBuf {
    logger::app_data_dir().join(SETTINGS_FILE_NAME)
}

/// Загружает настройки с диска; при отсутствии или повреждении файла возвращает значения по умолчанию.
pub fn load_settings() -> AppSettings {
    load_settings_from_path(&settings_file_path())
}

fn parse_settings_tolerant(raw: &str, path: &Path) -> AppSettings {
    let value: Value = match serde_json::from_str(raw) {
        Ok(val) => val,
        Err(err) => {
            logger::log_line(&format!(
                "Файл настроек {} повреждён или имеет неверный формат ({err}); применены настройки по умолчанию",
                path.display()
            ));
            return AppSettings::default();
        }
    };

    let Some(obj) = value.as_object() else {
        logger::log_line(&format!(
            "Файл настроек {} не является JSON-объектом; применены настройки по умолчанию",
            path.display()
        ));
        return AppSettings::default();
    };

    let mut settings = AppSettings::default();

    if let Some(val) = obj.get("auto_check_updates") {
        if let Some(flag) = val.as_bool() {
            settings.auto_check_updates = flag;
        } else {
            logger::log_line(&format!(
                "Некорректное значение поля auto_check_updates в {}; применено значение по умолчанию",
                path.display()
            ));
        }
    }

    if let Some(val) = obj.get("close_behavior") {
        match serde_json::from_value::<CloseBehavior>(val.clone()) {
            Ok(parsed) => settings.close_behavior = parsed,
            Err(err) => logger::log_line(&format!(
                "Неизвестное значение close_behavior в {} ({err}); поле сброшено к значению по умолчанию",
                path.display()
            )),
        }
    }

    if let Some(val) = obj.get("tray_completion_behavior") {
        match serde_json::from_value::<TrayCompletionBehavior>(val.clone()) {
            Ok(parsed) => settings.tray_completion_behavior = parsed,
            Err(err) => logger::log_line(&format!(
                "Неизвестное значение tray_completion_behavior в {} ({err}); поле сброшено к значению по умолчанию",
                path.display()
            )),
        }
    }

    settings
}

fn load_settings_from_path(path: &Path) -> AppSettings {
    let _guard = SETTINGS_FILE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            if raw.trim().is_empty() {
                return AppSettings::default();
            }
            parse_settings_tolerant(&raw, path)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => AppSettings::default(),
        Err(err) => {
            logger::log_line(&format!(
                "Не удалось прочитать настройки {}: {err}; применены настройки по умолчанию",
                path.display()
            ));
            AppSettings::default()
        }
    }
}

/// Атомарно сохраняет настройки на диск через уникальный временный файл, `sync_all` и `rename` с повторами.
#[cfg(test)]
fn save_settings_to_path(path: &Path, settings: &AppSettings) -> Result<(), String> {
    let _guard = SETTINGS_FILE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    save_settings_to_path_unlocked(path, settings)
}

fn save_settings_to_path_unlocked(path: &Path, settings: &AppSettings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            format!(
                "Не удалось создать каталог для настроек {}: {err}",
                parent.display()
            )
        })?;
    }

    let serialized = serde_json::to_string_pretty(settings)
        .map_err(|err| format!("Не удалось сериализовать настройки: {err}"))?;

    let nonce = TEMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("json.tmp.{}.{}", std::process::id(), nonce));
    {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)
            .map_err(|err| {
                format!(
                    "Не удалось создать временный файл настроек {}: {err}",
                    tmp_path.display()
                )
            })?;

        file.write_all(serialized.as_bytes()).map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("Ошибка записи временного файла настроек: {err}")
        })?;

        file.flush().map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("Ошибка сброса буфера файла настроек: {err}")
        })?;

        file.sync_all().map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("Ошибка синхронизации файла настроек с диском: {err}")
        })?;
    }

    let mut last_err = None;
    for attempt in 0..=RENAME_RETRY_DELAYS_MS.len() {
        match std::fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if let Some(&delay_ms) = RENAME_RETRY_DELAYS_MS.get(attempt) {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                }
            }
        }
    }

    let _ = std::fs::remove_file(&tmp_path);
    let err_msg = last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "неизвестная ошибка переименования".to_string());
    Err(format!(
        "Не удалось сохранить файл настроек {}: {err_msg}",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_corrupt_settings_fall_back_to_defaults() {
        let base = std::env::temp_dir().join(format!("obnovshik-settings-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("create temp settings dir");

        let missing = base.join("missing.json");
        assert_eq!(load_settings_from_path(&missing), AppSettings::default());

        let corrupt = base.join("corrupt.json");
        std::fs::write(&corrupt, "{broken json!!!").expect("write corrupt file");
        assert_eq!(load_settings_from_path(&corrupt), AppSettings::default());

        let partial = base.join("partial.json");
        std::fs::write(&partial, r#"{"auto_check_updates": false}"#).expect("write partial json");
        let parsed_partial = load_settings_from_path(&partial);
        assert!(!parsed_partial.auto_check_updates);
        assert_eq!(parsed_partial.close_behavior, CloseBehavior::Exit);
        assert_eq!(
            parsed_partial.tray_completion_behavior,
            TrayCompletionBehavior::NotifyOnly
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn saves_and_reloads_settings_atomically() -> Result<(), String> {
        let base =
            std::env::temp_dir().join(format!("obnovshik-settings-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = base.join("nested").join("settings.json");

        let custom = AppSettings {
            auto_check_updates: false,
            close_behavior: CloseBehavior::MinimizeToTray,
            tray_completion_behavior: TrayCompletionBehavior::NotifyAndExit,
        };

        save_settings_to_path(&target, &custom)?;
        assert_eq!(load_settings_from_path(&target), custom);

        let leftovers: Vec<_> = std::fs::read_dir(base.join("nested"))
            .expect("read nested dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty());

        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn unknown_enum_value_resets_only_invalid_field_and_preserves_others() {
        let base = std::env::temp_dir().join(format!(
            "obnovshik-settings-enum-fallback-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("create temp dir");

        let path = base.join("settings.json");
        std::fs::write(
            &path,
            r#"{
                "auto_check_updates": false,
                "close_behavior": "minimize_to_tray",
                "tray_completion_behavior": "some_future_mode"
            }"#,
        )
        .expect("write settings with unknown enum");

        let parsed = load_settings_from_path(&path);
        assert_eq!(
            parsed,
            AppSettings {
                auto_check_updates: false,
                close_behavior: CloseBehavior::MinimizeToTray,
                tray_completion_behavior: TrayCompletionBehavior::NotifyOnly,
            }
        );

        let path2 = base.join("settings2.json");
        std::fs::write(
            &path2,
            r#"{
                "auto_check_updates": false,
                "close_behavior": "unknown_close",
                "tray_completion_behavior": "notify_and_exit"
            }"#,
        )
        .expect("write settings with unknown close_behavior");

        let parsed2 = load_settings_from_path(&path2);
        assert_eq!(
            parsed2,
            AppSettings {
                auto_check_updates: false,
                close_behavior: CloseBehavior::Exit,
                tray_completion_behavior: TrayCompletionBehavior::NotifyAndExit,
            }
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn loads_legacy_settings_json_with_removed_promo_fields() {
        let base =
            std::env::temp_dir().join(format!("obnovshik-settings-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("create temp legacy dir");

        let legacy_path = base.join("settings.json");
        let legacy_json = r#"{
            "auto_check_updates": false,
            "close_behavior": "minimize_to_tray",
            "tray_completion_behavior": "notify_and_exit",
            "activated_promos": ["1кпросмотров"],
            "secret_notice_seen": true
        }"#;
        std::fs::write(&legacy_path, legacy_json).expect("write legacy settings");

        let parsed = load_settings_from_path(&legacy_path);
        assert_eq!(
            parsed,
            AppSettings {
                auto_check_updates: false,
                close_behavior: CloseBehavior::MinimizeToTray,
                tray_completion_behavior: TrayCompletionBehavior::NotifyAndExit,
            }
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
