use crate::logger;
use std::path::PathBuf;
use std::sync::OnceLock;

const APP_USER_MODEL_ID: &str = "com.obnovshik.updater";
const APP_DISPLAY_NAME: &str = "Обновщик";
const EMBEDDED_APP_ICON_PNG: &[u8] = include_bytes!("../icons/128x128.png");

static REGISTRY_INIT: OnceLock<()> = OnceLock::new();

/// Однократно подготавливает локальную PNG-иконку и регистрацию `AppUserModelId` в реестре,
/// чтобы нативные уведомления Windows 10/11 отображались от имени «Обновщик».
pub fn ensure_registered() {
    REGISTRY_INIT.get_or_init(|| {
        if let Err(err) = register_aumid_in_hkcu() {
            logger::log_line(&format!(
                "Предупреждение: не удалось зарегистрировать AppUserModelId для уведомлений Windows: {err}"
            ));
        }
    });
}

#[cfg(windows)]
fn ensure_notification_icon_file() -> Option<PathBuf> {
    let icon_path = logger::app_data_dir().join("app-icon.png");
    let up_to_date = std::fs::metadata(&icon_path)
        .map(|meta| meta.len() == EMBEDDED_APP_ICON_PNG.len() as u64)
        .unwrap_or(false);
    if up_to_date {
        return Some(icon_path);
    }

    if let Some(parent) = icon_path.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    std::fs::write(&icon_path, EMBEDDED_APP_ICON_PNG).ok()?;
    Some(icon_path)
}

#[cfg(windows)]
fn register_aumid_in_hkcu() -> Result<(), String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let subkey = format!(r"Software\Classes\AppUserModelId\{APP_USER_MODEL_ID}");
    let (key, _) = hkcu
        .create_subkey(&subkey)
        .map_err(|err| format!("не удалось открыть/создать ключ {subkey}: {err}"))?;

    key.set_value("DisplayName", &APP_DISPLAY_NAME)
        .map_err(|err| format!("не удалось записать DisplayName: {err}"))?;
    let _ = key.set_value("ShowInSettings", &1u32);

    if let Some(icon_path) = ensure_notification_icon_file() {
        let icon_uri = icon_path.to_string_lossy().into_owned();
        let _ = key.set_value("IconUri", &icon_uri);
    }

    Ok(())
}

#[cfg(not(windows))]
fn register_aumid_in_hkcu() -> Result<(), String> {
    Ok(())
}

/// Асинхронно отправляет нативное уведомление Windows без блокировки вызывающего потока.
pub fn notify_async(title: impl Into<String>, body: impl Into<String>) {
    let title = title.into();
    let body = body.into();
    if let Err(err) = std::thread::Builder::new()
        .name("obnovshik-toast".to_string())
        .spawn(move || notify_sync(&title, &body))
    {
        logger::log_line(&format!(
            "Не удалось запустить поток системного уведомления: {err}"
        ));
    }
}

/// Синхронно отправляет нативное WinRT-уведомление Windows в отдельном потоке с чистой COM-инициализацией
/// (используется перед автовыходом, чтобы Toast успел уйти в Центр уведомлений); ошибки пишутся в лог.
pub fn notify_sync(title: &str, body: &str) {
    ensure_registered();

    let title_owned = title.to_string();
    let body_owned = body.to_string();
    let handle = std::thread::Builder::new()
        .name("obnovshik-winrt-toast".to_string())
        .spawn(move || {
            if let Err(err) = show_winrt_toast_on_fresh_thread(&title_owned, &body_owned) {
                logger::log_line(&format!(
                    "Не удалось показать уведомление Windows (fallback в лог): [{title_owned}] {body_owned} ({err})"
                ));
            }
        });

    match handle {
        Ok(join) => {
            let _ = join.join();
        }
        Err(err) => {
            logger::log_line(&format!(
                "Не удалось создать поток WinRT-уведомления: {err}"
            ));
        }
    }
}

#[cfg(windows)]
fn show_winrt_toast_on_fresh_thread(title: &str, body: &str) -> Result<(), String> {
    use windows::core::HSTRING;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    struct ComScope(bool);
    impl Drop for ComScope {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: `CoInitializeEx` вернул успех (`S_OK` или `S_FALSE`), поэтому парный `CoUninitialize` обязателен.
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    // SAFETY: инициализация COM в выделенном вспомогательном потоке с обязательным освобождением через `ComScope`.
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let _com_scope = ComScope(hr.is_ok());

    let xml_payload = build_toast_xml(title, body);
    let doc = XmlDocument::new().map_err(|e| format!("XmlDocument::new: {e}"))?;
    doc.LoadXml(&HSTRING::from(xml_payload))
        .map_err(|e| format!("XmlDocument::LoadXml: {e}"))?;

    let toast = ToastNotification::CreateToastNotification(&doc)
        .map_err(|e| format!("CreateToastNotification: {e}"))?;
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(
        APP_USER_MODEL_ID,
    ))
    .map_err(|e| format!("CreateToastNotifierWithId: {e}"))?;

    notifier
        .Show(&toast)
        .map_err(|e| format!("ToastNotifier::Show: {e}"))?;

    Ok(())
}

#[cfg(not(windows))]
fn show_winrt_toast_on_fresh_thread(_title: &str, _body: &str) -> Result<(), String> {
    Err("Уведомления WinRT поддерживаются только в Windows".to_string())
}

pub fn build_toast_xml(title: &str, body: &str) -> String {
    let safe_title = escape_xml_text(title);
    let safe_body = escape_xml_text(body);
    format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{safe_title}</text><text>{safe_body}</text></binding></visual></toast>"
    )
}

fn escape_xml_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c < '\u{20}' && c != '\n' && c != '\r' && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_escaped_toast_xml() {
        let xml = build_toast_xml("Обновщик <v1.4>", "Готово: 7-Zip & \"Git\"\0");
        assert!(xml.contains("&lt;v1.4&gt;"));
        assert!(xml.contains("7-Zip &amp; &quot;Git&quot;"));
        assert!(!xml.contains('\0'));
    }
}
