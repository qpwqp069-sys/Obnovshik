mod commands;
mod config;
mod downloads_state;
mod github;
mod installer;
mod logger;
mod notifications;
mod process;
mod registry;
mod self_update;
mod settings;
mod sources;
mod translate;
mod tray;
mod uninstaller;
mod version;

use commands::{HttpClients, ReleaseNotesCache};
use github::DownloadCancelRegistry;
use installer::InstallLock;
use self_update::{SelfUpdateCache, SelfUpdateLock};
use settings::SettingsState;
use std::sync::Mutex as StdMutex;
use translate::TranslationCache;
use tray::TrayRuntimeState;

const APP_MUTEX_NAME: &str = "ObnovshikAppMutex";

/// Управляемый держатель мьютекса приложения: позволяет безопасно освободить `ObnovshikAppMutex`
/// прямо перед запуском установщика самообновления или выходом из трея.
pub struct ManagedAppMutex {
    #[cfg(windows)]
    inner: StdMutex<Option<app_mutex::WindowsAppMutex>>,
}

impl ManagedAppMutex {
    pub fn acquire_default() -> Self {
        #[cfg(windows)]
        {
            Self {
                inner: StdMutex::new(app_mutex::WindowsAppMutex::acquire(APP_MUTEX_NAME)),
            }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }

    pub fn release(&self) {
        #[cfg(windows)]
        if let Ok(mut guard) = self.inner.lock() {
            let _ = guard.take();
        }
    }

    pub fn reacquire(&self) {
        #[cfg(windows)]
        if let Ok(mut guard) = self.inner.lock() {
            if guard.is_none() {
                *guard = app_mutex::WindowsAppMutex::acquire(APP_MUTEX_NAME);
            }
        }
    }
}

#[cfg(windows)]
mod app_mutex {
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    /// Удерживает именованный мьютекс ОС, пока запущено приложение, чтобы Inno Setup
    /// обнаруживал активный экземпляр через `AppMutex`.
    pub struct WindowsAppMutex(HANDLE);

    // SAFETY: HANDLE именованного мьютекса передаётся/закрывается под защитой `StdMutex`.
    unsafe impl Send for WindowsAppMutex {}
    unsafe impl Sync for WindowsAppMutex {}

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

    let translate = match translate::create_translate_client() {
        Ok(client) => client,
        Err(err) => {
            logger::log_line(&err);
            eprintln!("{err}");
            std::process::exit(1);
        }
    };

    let managed_mutex = ManagedAppMutex::acquire_default();
    let settings_state = SettingsState::load_or_default();
    logger::log_line("HTTP-клиенты, настройки и мьютекс инициализированы, запуск окна Tauri");

    let app_result = tauri::Builder::default()
        .manage(HttpClients {
            head,
            download,
            translate,
        })
        .manage(ReleaseNotesCache::new())
        .manage(TranslationCache::new())
        .manage(InstallLock::new())
        .manage(DownloadCancelRegistry::new())
        .manage(settings_state)
        .manage(SelfUpdateLock::new())
        .manage(SelfUpdateCache::new())
        .manage(TrayRuntimeState::new())
        .manage(managed_mutex)
        .setup(|app| {
            tray::setup_tray(app)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err))?;
            notifications::ensure_registered();
            Ok(())
        })
        .on_window_event(tray::handle_window_event)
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
            commands::get_release_notes,
            commands::translate_release_notes,
            commands::cancel_download,
            commands::cancel_all_downloads,
            commands::begin_task_batch,
            commands::finish_task_batch,
            commands::get_app_settings,
            commands::save_app_settings,
            commands::check_self_update,
            commands::start_self_update,
            commands::cancel_self_update
        ])
        .run(tauri::generate_context!());

    if let Err(err) = app_result {
        logger::log_line(&format!("Ошибка запуска Tauri-приложения: {err}"));
        eprintln!("Ошибка запуска Tauri-приложения: {err}");
        std::process::exit(1);
    }

    logger::log_line("Приложение завершило работу штатно");
}
