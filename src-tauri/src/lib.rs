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

use commands::{HttpClients, PendingRebootApps, ReleaseNotesCache};
use github::DownloadCancelRegistry;
use installer::InstallLock;
use self_update::{SelfUpdateCache, SelfUpdateLock};
use settings::SettingsState;
use std::sync::Mutex as StdMutex;
use translate::TranslationCache;
use tray::TrayRuntimeState;

const APP_MUTEX_NAME: &str = "ObnovshikAppMutex";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutexAcquireStatus {
    Acquired,
    AlreadyExists,
    Failed,
}

/// Управляемый держатель мьютекса приложения: позволяет безопасно освободить `ObnovshikAppMutex`
/// прямо перед запуском установщика самообновления или выходом из трея.
pub struct ManagedAppMutex {
    #[cfg(windows)]
    inner: StdMutex<Option<app_mutex::WindowsAppMutex>>,
}

impl ManagedAppMutex {
    pub fn acquire_default() -> (Self, MutexAcquireStatus) {
        #[cfg(windows)]
        {
            match app_mutex::WindowsAppMutex::acquire(APP_MUTEX_NAME) {
                app_mutex::AcquireResult::Acquired(mutex) => (
                    Self {
                        inner: StdMutex::new(Some(mutex)),
                    },
                    MutexAcquireStatus::Acquired,
                ),
                app_mutex::AcquireResult::AlreadyExists => (
                    Self {
                        inner: StdMutex::new(None),
                    },
                    MutexAcquireStatus::AlreadyExists,
                ),
                app_mutex::AcquireResult::Failed(code) => {
                    logger::log_line(&format!(
                        "Предупреждение: не удалось создать именованный мьютекс {APP_MUTEX_NAME} (ошибка Win32 {code})"
                    ));
                    (
                        Self {
                            inner: StdMutex::new(None),
                        },
                        MutexAcquireStatus::Failed,
                    )
                }
            }
        }
        #[cfg(not(windows))]
        {
            (Self {}, MutexAcquireStatus::Acquired)
        }
    }

    pub fn release(&self) {
        #[cfg(windows)]
        if let Ok(mut guard) = self.inner.lock() {
            let _ = guard.take();
        }
    }

    pub fn reacquire(&self) -> bool {
        #[cfg(windows)]
        {
            let Ok(mut guard) = self.inner.lock() else {
                return false;
            };
            if guard.is_some() {
                return true;
            }
            match app_mutex::WindowsAppMutex::acquire(APP_MUTEX_NAME) {
                app_mutex::AcquireResult::Acquired(mutex) => {
                    *guard = Some(mutex);
                    true
                }
                app_mutex::AcquireResult::AlreadyExists => {
                    logger::log_line(
                        "Предупреждение: не удалось повторно захватить мьютекс — уже запущен другой экземпляр",
                    );
                    false
                }
                app_mutex::AcquireResult::Failed(code) => {
                    logger::log_line(&format!(
                        "Предупреждение: не удалось повторно захватить мьютекс {APP_MUTEX_NAME} (ошибка Win32 {code})"
                    ));
                    false
                }
            }
        }
        #[cfg(not(windows))]
        {
            true
        }
    }
}

#[cfg(windows)]
mod app_mutex {
    use std::ptr;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM,
    };
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
        MessageBoxW, SetForegroundWindow, ShowWindow, MB_ICONINFORMATION, MB_OK,
        MB_SETFOREGROUND, SW_RESTORE,
    };

    pub enum AcquireResult {
        Acquired(WindowsAppMutex),
        AlreadyExists,
        Failed(u32),
    }

    /// Удерживает именованный мьютекс ОС, пока запущено приложение, чтобы Inno Setup
    /// обнаруживал активный экземпляр через `AppMutex`, а второй запуск не дублировал окно.
    pub struct WindowsAppMutex(HANDLE);

    // SAFETY: HANDLE именованного мьютекса передаётся/закрывается под защитой `StdMutex`.
    unsafe impl Send for WindowsAppMutex {}
    unsafe impl Sync for WindowsAppMutex {}

    impl WindowsAppMutex {
        pub fn acquire(name: &str) -> AcquireResult {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            // SAFETY: указатель `wide` валиден и завершается нулем; возвращаемый HANDLE
            // проверяется на null и `ERROR_ALREADY_EXISTS`, чужой хендл закрывается немедленно.
            let handle = unsafe { CreateMutexW(ptr::null(), 0, wide.as_ptr()) };
            if handle.is_null() {
                // SAFETY: вызывается сразу после сбоя `CreateMutexW` в том же потоке.
                let err = unsafe { GetLastError() };
                return AcquireResult::Failed(err);
            }

            // SAFETY: вызывается сразу после `CreateMutexW` в том же потоке для проверки дубликата.
            let last_err = unsafe { GetLastError() };
            if last_err == ERROR_ALREADY_EXISTS {
                // SAFETY: `handle` валиден и закрывается ровно один раз, чтобы не удерживать чужой мьютекс.
                unsafe {
                    CloseHandle(handle);
                }
                return AcquireResult::AlreadyExists;
            }

            AcquireResult::Acquired(Self(handle))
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

    /// Ищет видимое окно уже запущенного экземпляра и выводит его на передний план;
    /// если оно свёрнуто в трей, показывает информационное сообщение.
    pub fn activate_existing_window(target_title: &str) -> bool {
        struct SearchCtx {
            target_utf16: Vec<u16>,
            current_pid: u32,
            found_hwnd: HWND,
        }

        unsafe extern "system" fn enum_proc(
            hwnd: HWND,
            lparam: LPARAM,
        ) -> windows_sys::core::BOOL {
            // SAFETY: `lparam` указывает на живой `SearchCtx` на стеке `activate_existing_window`.
            let ctx = unsafe { &mut *(lparam as *mut SearchCtx) };
            let mut pid: u32 = 0;
            // SAFETY: `pid` — валидный мутабельный указатель.
            unsafe {
                GetWindowThreadProcessId(hwnd, &mut pid);
            }
            if pid == 0 || pid == ctx.current_pid {
                return 1;
            }
            // Пропускаем скрытые окна (в т.ч. служебные WebView2 и свёрнутый в трей экземпляр),
            // чтобы не рассинхронизировать внутреннее состояние трея первого процесса.
            if unsafe { IsWindowVisible(hwnd) } == 0 {
                return 1;
            }
            let mut buf = [0u16; 256];
            // SAFETY: `buf` имеет размер 256 элементов UTF-16.
            let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
            if len > 0 && &buf[..len as usize] == ctx.target_utf16.as_slice() {
                ctx.found_hwnd = hwnd;
                return 0;
            }
            1
        }

        let mut ctx = SearchCtx {
            target_utf16: target_title.encode_utf16().collect(),
            current_pid: std::process::id(),
            found_hwnd: ptr::null_mut(),
        };

        // SAFETY: `enum_proc` соответствует `WNDENUMPROC`, `&mut ctx` валиден на весь вызов.
        unsafe {
            EnumWindows(Some(enum_proc), (&mut ctx as *mut SearchCtx) as LPARAM);
        }

        if !ctx.found_hwnd.is_null() {
            // SAFETY: `ctx.found_hwnd` получен из `EnumWindows`.
            unsafe {
                if IsIconic(ctx.found_hwnd) != 0 {
                    ShowWindow(ctx.found_hwnd, SW_RESTORE);
                }
                SetForegroundWindow(ctx.found_hwnd);
            }
            return true;
        }

        let text: Vec<u16> =
            "Обновщик уже запущен. Проверьте область уведомлений (системный трей).\0"
                .encode_utf16()
                .collect();
        let caption: Vec<u16> = "Обновщик\0".encode_utf16().collect();
        // SAFETY: обе строки завершаются нулём и валидны на время вызова.
        unsafe {
            MessageBoxW(
                ptr::null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
            );
        }
        false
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

        logger::log_line_try_lock(&format!("PANIC [{location}]: {payload}"));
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

    let (managed_mutex, mutex_status) = ManagedAppMutex::acquire_default();
    if mutex_status == MutexAcquireStatus::AlreadyExists {
        logger::log_line(
            "Обнаружен уже запущенный экземпляр «Обновщика»; второй запуск завершается",
        );
        #[cfg(windows)]
        {
            let _ = app_mutex::activate_existing_window("Обновщик");
        }
        std::process::exit(0);
    }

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
        .manage(PendingRebootApps::new())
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
