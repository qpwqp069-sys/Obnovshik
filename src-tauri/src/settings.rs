use crate::logger;
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

const SETTINGS_FILE_NAME: &str = "settings.json";
pub const PROMO_1K_VIEWS: &str = "1кпросмотров";

static SETTINGS_FILE_MUTEX: Mutex<()> = Mutex::new(());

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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppSettings {
    #[serde(default = "default_auto_check_updates")]
    pub auto_check_updates: bool,
    #[serde(default)]
    pub close_behavior: CloseBehavior,
    #[serde(default)]
    pub tray_completion_behavior: TrayCompletionBehavior,
    #[serde(default)]
    pub activated_promos: Vec<String>,
    #[serde(default)]
    pub secret_notice_seen: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            auto_check_updates: default_auto_check_updates(),
            close_behavior: CloseBehavior::Exit,
            tray_completion_behavior: TrayCompletionBehavior::NotifyOnly,
            activated_promos: Vec::new(),
            secret_notice_seen: false,
        }
    }
}

impl AppSettings {
    pub fn has_promo(&self, normalized_code: &str) -> bool {
        self.activated_promos
            .iter()
            .any(|item| normalize_promo_code(item) == normalized_code)
    }

    pub fn is_secret_unlocked(&self) -> bool {
        self.has_promo(PROMO_1K_VIEWS)
    }
}

/// Статус результата активации промокода.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PromoRedeemStatus {
    Activated,
    AlreadyActivated,
    Invalid,
}

/// Ответ команды `redeem_promo_code`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PromoRedeemResult {
    pub status: PromoRedeemStatus,
    pub message: String,
    pub settings: AppSettings,
}

/// Приводит введённый промокод к каноническому виду (обрезка пробелов + полный Unicode lowercase без ASCII-подмен).
pub fn normalize_promo_code(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// Управляемое состояние настроек с мгновенным неблокирующим чтением (в т.ч. в обработчиках событий окна).
pub struct SettingsState {
    inner: RwLock<AppSettings>,
}

impl SettingsState {
    pub fn load_or_default() -> Self {
        let loaded = load_settings();
        Self {
            inner: RwLock::new(loaded),
        }
    }

    pub fn snapshot(&self) -> AppSettings {
        self.inner
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    pub fn is_secret_unlocked(&self) -> bool {
        self.snapshot().is_secret_unlocked()
    }

    pub fn save_and_update(&self, next: AppSettings) -> Result<AppSettings, String> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let mut updated = guard.clone();
        updated.auto_check_updates = next.auto_check_updates;
        updated.close_behavior = next.close_behavior;
        updated.tray_completion_behavior = next.tray_completion_behavior;
        save_settings_to_path(&settings_file_path(), &updated)?;
        *guard = updated.clone();
        Ok(updated)
    }

    pub fn redeem_promo(&self, raw_code: &str) -> Result<PromoRedeemResult, String> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        redeem_promo_in_memory(&mut guard, &settings_file_path(), raw_code)
    }

    pub fn mark_secret_notice_seen(&self) -> Result<AppSettings, String> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if !guard.secret_notice_seen {
            let mut candidate = guard.clone();
            candidate.secret_notice_seen = true;
            save_settings_to_path(&settings_file_path(), &candidate)?;
            *guard = candidate;
        }
        Ok(guard.clone())
    }
}

fn redeem_promo_in_memory(
    current: &mut AppSettings,
    path: &Path,
    raw_code: &str,
) -> Result<PromoRedeemResult, String> {
    let normalized = normalize_promo_code(raw_code);
    if normalized != PROMO_1K_VIEWS {
        return Ok(PromoRedeemResult {
            status: PromoRedeemStatus::Invalid,
            message: "Промокод неверен или не найден".to_string(),
            settings: current.clone(),
        });
    }

    if current.has_promo(PROMO_1K_VIEWS) {
        return Ok(PromoRedeemResult {
            status: PromoRedeemStatus::AlreadyActivated,
            message: "Промокод уже был активирован ранее".to_string(),
            settings: current.clone(),
        });
    }

    let mut candidate = current.clone();
    candidate.activated_promos.push(PROMO_1K_VIEWS.to_string());
    save_settings_to_path(path, &candidate)?;
    *current = candidate.clone();

    Ok(PromoRedeemResult {
        status: PromoRedeemStatus::Activated,
        message: "Промокод успешно активирован! Проверьте главный экран".to_string(),
        settings: candidate,
    })
}

/// Возвращает путь к `%LOCALAPPDATA%\Obnovshik\settings.json`.
pub fn settings_file_path() -> PathBuf {
    logger::app_data_dir().join(SETTINGS_FILE_NAME)
}

/// Загружает настройки с диска; при отсутствии или повреждении файла возвращает значения по умолчанию.
pub fn load_settings() -> AppSettings {
    load_settings_from_path(&settings_file_path())
}

fn load_settings_from_path(path: &Path) -> AppSettings {
    let _guard = SETTINGS_FILE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            if raw.trim().is_empty() {
                return AppSettings::default();
            }
            match serde_json::from_str::<AppSettings>(&raw) {
                Ok(parsed) => parsed,
                Err(err) => {
                    logger::log_line(&format!(
                        "Файл настроек {} повреждён или имеет неверный формат ({err}); применены настройки по умолчанию",
                        path.display()
                    ));
                    AppSettings::default()
                }
            }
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

/// Атомарно сохраняет настройки на диск через временный файл и `rename`.
fn save_settings_to_path(path: &Path, settings: &AppSettings) -> Result<(), String> {
    let _guard = SETTINGS_FILE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());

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

    let tmp_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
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
    }

    std::fs::rename(&tmp_path, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp_path);
        format!(
            "Не удалось сохранить файл настроек {}: {err}",
            path.display()
        )
    })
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
            activated_promos: vec![PROMO_1K_VIEWS.to_string()],
            secret_notice_seen: true,
        };

        save_settings_to_path(&target, &custom)?;
        assert_eq!(load_settings_from_path(&target), custom);

        let tmp_leftover = target.with_extension(format!("json.tmp.{}", std::process::id()));
        assert!(!tmp_leftover.exists());

        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn promo_validation_handles_unicode_cyrillic_rejects_latin_and_persists() -> Result<(), String> {
        let base =
            std::env::temp_dir().join(format!("obnovshik-promo-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = base.join("settings.json");

        let mut settings = AppSettings::default();

        // Латинская `K` или смешанная латинская `O` должны отклоняться.
        for bad in ["1KПРОСМОТРОВ", "1kпросмотров", "1КПРOСМОТРОВ", "", "   ", "1кпросмотр"] {
            let res = redeem_promo_in_memory(&mut settings, &target, bad)?;
            assert_eq!(res.status, PromoRedeemStatus::Invalid, "must reject {bad:?}");
            assert_eq!(res.message, "Промокод неверен или не найден");
            assert!(!settings.is_secret_unlocked());
        }

        // Кириллический код с пробелами и смешанным регистром активируется.
        let ok = redeem_promo_in_memory(&mut settings, &target, "  1КпРоСмОтРоВ \t ")?;
        assert_eq!(ok.status, PromoRedeemStatus::Activated);
        assert_eq!(
            ok.message,
            "Промокод успешно активирован! Проверьте главный экран"
        );
        assert!(settings.is_secret_unlocked());
        assert_eq!(settings.activated_promos, vec!["1кпросмотров".to_string()]);

        // Повторный ввод (в том числе в нижнем регистре) возвращает already_activated без дубля.
        let dup = redeem_promo_in_memory(&mut settings, &target, "1кпросмотров")?;
        assert_eq!(dup.status, PromoRedeemStatus::AlreadyActivated);
        assert_eq!(dup.message, "Промокод уже был активирован ранее");
        assert_eq!(settings.activated_promos.len(), 1);

        // Проверяем реальное сохранение на диск.
        let reloaded = load_settings_from_path(&target);
        assert!(reloaded.is_secret_unlocked());
        assert!(!reloaded.secret_notice_seen);

        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }
}
