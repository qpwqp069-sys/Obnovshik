mod commands;
mod config;
mod downloads_state;
mod github;
mod installer;
mod logger;
mod process;
mod registry;
mod sources;
mod uninstaller;
mod version;

use commands::{HttpClients, ReleaseNotesCache};
use installer::InstallLock;

#[cfg(windows)]
mod app_mutex {
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    /// Удерживает именованный мьютекс ОС, пока запущено приложение, чтобы Inno Setup
    /// обнаруживал активный экземпляр через `AppMutex`.
    pub struct WindowsAppMutex(HANDLE);

    impl WindowsAppMutex {
        pub fn acquire(name: &str) -> Option<Self> {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            // SAFETY: указатель `wide` валиден и завершается нулем; возвращаемый HANDLE
            // проверяется на null и освобождается в `Drop`.
            let handle = unsafe { CreateMutexW(ptr::null(), 0, wide.as_ptr()) };
            if handle.is_null() {
                None
            } else {
                Some(Self(handle))
            }
        }
    }

    impl Drop for WindowsAppMutex {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` был успешно создан через `CreateMutexW` и закрывается один раз.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }
}

fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<неизвестная причина паники>".to_string()
        };

        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "<неизвестно>".to_string());

        logger::log_line(&format!("PANIC [{location}]: {payload}"));
        default_hook(info);
    }));
}

/// Точка запуска Tauri-приложения.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    logger::init_session();
    install_panic_hook();

    let head = match github::create_http_client() {
        Ok(client) => client,
        Err(err) => {
            logger::log_line(&err);
            eprintln!("{err}");
            std::process::exit(1);
        }
    };

    let download = match github::create_download_client() {
        Ok(client) => client,
        Err(err) => {
            logger::log_line(&err);
            eprintln!("{err}");
            std::process::exit(1);
        }
    };

    #[cfg(windows)]
    let app_mutex = app_mutex::WindowsAppMutex::acquire("ObnovshikAppMutex");
    logger::log_line("HTTP-клиенты и мьютекс инициализированы, запуск окна Tauri");

    let app_result = tauri::Builder::default()
        .manage(HttpClients { head, download })
        .manage(ReleaseNotesCache::new())
        .manage(InstallLock::new())
        .invoke_handler(tauri::generate_handler![
            commands::get_apps_status,
            commands::check_updates,
            commands::check_process_running,
            commands::close_process,
            commands::install_or_update_app,
            commands::uninstall_app,
            commands::open_in_folder,
            commands::open_external_url,
            commands::read_app_log,
            commands::export_log_to_downloads,
            commands::get_release_notes
        ])
        .run(tauri::generate_context!());

    #[cfg(windows)]
    drop(app_mutex);

    if let Err(err) = app_result {
        logger::log_line(&format!("Ошибка запуска Tauri-приложения: {err}"));
        eprintln!("Ошибка запуска Tauri-приложения: {err}");
        std::process::exit(1);
    }

    logger::log_line("Приложение завершило работу штатно");
}
