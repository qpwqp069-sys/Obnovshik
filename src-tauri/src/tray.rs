use crate::github::DownloadCancelRegistry;
use crate::logger;
use crate::notifications;
use crate::settings::{CloseBehavior, SettingsState, TrayCompletionBehavior};
use crate::ManagedAppMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{App, AppHandle, Manager, WindowEvent};

const TRAY_ICON_ID: &str = "obnovshik-main-tray";
const MENU_OPEN_ID: &str = "tray-open";
const MENU_QUIT_ID: &str = "tray-quit";
const EXIT_CANCEL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
struct BackgroundBatchState {
    active: bool,
    had_tray_work: bool,
    succeeded: usize,
    failed: usize,
    cancelled: usize,
    last_app_name: Option<String>,
    last_action_label: Option<String>,
}

/// Управляет иконкой системного трея, состоянием сворачивания, активными задачами и автовыходом.
pub struct TrayRuntimeState {
    tray_icon: Mutex<Option<TrayIcon>>,
    hidden_to_tray: AtomicBool,
    is_exiting: AtomicBool,
    active_backend_ops: AtomicUsize,
    batch: Mutex<BackgroundBatchState>,
    self_update_version: Mutex<Option<String>>,
    activity_tooltip: Mutex<Option<String>>,
}

impl TrayRuntimeState {
    pub fn new() -> Self {
        Self {
            tray_icon: Mutex::new(None),
            hidden_to_tray: AtomicBool::new(false),
            is_exiting: AtomicBool::new(false),
            active_backend_ops: AtomicUsize::new(0),
            batch: Mutex::new(BackgroundBatchState::default()),
            self_update_version: Mutex::new(None),
            activity_tooltip: Mutex::new(None),
        }
    }

    pub fn set_tray_icon(&self, icon: TrayIcon) {
        if let Ok(mut guard) = self.tray_icon.lock() {
            *guard = Some(icon);
        }
    }

    pub fn is_exiting(&self) -> bool {
        self.is_exiting.load(Ordering::SeqCst)
    }

    pub fn mark_exiting(&self) {
        self.is_exiting.store(true, Ordering::SeqCst);
    }

    pub fn is_hidden_to_tray(&self) -> bool {
        self.hidden_to_tray.load(Ordering::SeqCst)
    }

    pub fn has_active_work(&self) -> bool {
        if self.active_backend_ops.load(Ordering::SeqCst) > 0 {
            return true;
        }
        self.batch.lock().map(|b| b.active).unwrap_or(false)
    }

    pub fn begin_backend_op(&self) {
        self.active_backend_ops.fetch_add(1, Ordering::SeqCst);
    }

    pub fn end_backend_op(&self) -> usize {
        let prev = self.active_backend_ops.fetch_sub(1, Ordering::SeqCst);
        prev.saturating_sub(1)
    }

    pub fn begin_task_batch(&self) {
        if let Ok(mut guard) = self.batch.lock() {
            guard.active = true;
            guard.succeeded = 0;
            guard.failed = 0;
            guard.cancelled = 0;
            guard.last_app_name = None;
            guard.last_action_label = None;
            guard.had_tray_work = self.hidden_to_tray.load(Ordering::SeqCst);
        }
    }

    pub fn finish_task_batch(&self) {
        if let Ok(mut guard) = self.batch.lock() {
            guard.active = false;
        }
    }

    pub fn record_task_outcome(
        &self,
        app_name: &str,
        succeeded: bool,
        cancelled: bool,
        action_summary: Option<String>,
    ) {
        if let Ok(mut guard) = self.batch.lock() {
            if self.hidden_to_tray.load(Ordering::SeqCst) {
                guard.had_tray_work = true;
            }
            if cancelled {
                guard.cancelled += 1;
            } else if succeeded {
                guard.succeeded += 1;
                guard.last_app_name = Some(app_name.to_string());
                guard.last_action_label = action_summary;
            } else {
                guard.failed += 1;
                guard.last_app_name = Some(app_name.to_string());
            }
        }
    }

    pub fn mark_tray_work_in_progress(&self) {
        if let Ok(mut guard) = self.batch.lock() {
            guard.had_tray_work = true;
        }
    }

    pub fn set_self_update_version(&self, version: Option<String>) {
        if let Ok(mut guard) = self.self_update_version.lock() {
            *guard = version;
        }
        self.refresh_tooltip();
    }

    pub fn set_activity_tooltip(&self, status: Option<String>) {
        if let Ok(mut guard) = self.activity_tooltip.lock() {
            *guard = status;
        }
        self.refresh_tooltip();
    }

    fn refresh_tooltip(&self) {
        let activity = self
            .activity_tooltip
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let update_ver = self
            .self_update_version
            .lock()
            .ok()
            .and_then(|g| g.clone());

        let text = match (activity, update_ver) {
            (Some(act), _) => format!("Обновщик — {act}"),
            (None, Some(ver)) => format!("Обновщик — доступно обновление {ver}"),
            (None, None) => "Обновщик".to_string(),
        };

        // Ограничиваем длину подсказки по лимиту Win32 NOTIFYICONDATAW.szTip (128 символов).
        let truncated: String = text.chars().take(120).collect();

        if let Ok(guard) = self.tray_icon.lock() {
            if let Some(icon) = guard.as_ref() {
                let _ = icon.set_tooltip(Some(truncated));
            }
        }
    }

    pub fn cleanup_tray_icon(&self) {
        if let Ok(mut guard) = self.tray_icon.lock() {
            if let Some(icon) = guard.take() {
                let _ = icon.set_visible(false);
                drop(icon);
            }
        }
    }

    fn take_completion_notification(&self) -> Option<String> {
        if !self.hidden_to_tray.load(Ordering::SeqCst) {
            return None;
        }
        if self.has_active_work() {
            return None;
        }

        let mut guard = self.batch.lock().ok()?;
        if !guard.had_tray_work {
            return None;
        }

        let succeeded = guard.succeeded;
        let failed = guard.failed;
        let cancelled = guard.cancelled;
        let single_label = guard
            .last_action_label
            .take()
            .or_else(|| guard.last_app_name.take());

        guard.had_tray_work = false;
        guard.succeeded = 0;
        guard.failed = 0;
        guard.cancelled = 0;

        if succeeded == 0 && failed == 0 && cancelled == 0 {
            return None;
        }

        Some(format_completion_summary(
            succeeded,
            failed,
            cancelled,
            single_label.as_deref(),
        ))
    }
}

pub(crate) fn format_completion_summary(
    succeeded: usize,
    failed: usize,
    cancelled: usize,
    single_label: Option<&str>,
) -> String {
    if succeeded == 1 && failed == 0 && cancelled == 0 {
        return match single_label {
            Some(label) if label.starts_with("удаление ") => {
                let app_name = label.trim_start_matches("удаление ").trim();
                format!("Удаление завершено: {app_name}")
            }
            Some(label) => format!("Обновление завершено: {label}"),
            None => "Операция с программой завершена".to_string(),
        };
    }

    if succeeded > 0 && failed == 0 && cancelled == 0 {
        return format!("Обновление завершено: успешно обработано программ — {succeeded}");
    }

    if succeeded > 0 && failed == 0 && cancelled > 0 {
        return format!(
            "Фоновые задачи завершены: успешно {succeeded}, отменено {cancelled}"
        );
    }

    if succeeded > 0 && failed > 0 && cancelled > 0 {
        return format!(
            "Фоновые задачи завершены: успешно {succeeded}, ошибок {failed}, отменено {cancelled}"
        );
    }

    if succeeded > 0 && failed > 0 {
        return format!("Фоновые задачи завершены: успешно {succeeded}, ошибок {failed}");
    }

    if failed > 0 && cancelled > 0 {
        return format!(
            "Фоновые задачи завершены: ошибок {failed}, отменено {cancelled}"
        );
    }

    if failed > 0 {
        return format!("Не удалось завершить задачи в фоне (ошибок: {failed})");
    }

    "Скачивание в фоне отменено".to_string()
}

/// RAII-счётчик активной операции на бэкенде; при освобождении проверяет завершение фоновых задач в трее.
pub struct ActiveOpGuard<'a> {
    app_handle: &'a AppHandle,
    tray_state: &'a TrayRuntimeState,
    auto_finish: bool,
}

impl<'a> ActiveOpGuard<'a> {
    pub fn start(app_handle: &'a AppHandle, tray_state: &'a TrayRuntimeState) -> Self {
        tray_state.begin_backend_op();
        Self {
            app_handle,
            tray_state,
            auto_finish: true,
        }
    }

    /// Отключает авто-уведомление при Drop (например, при ручной проверке после явного сброса tooltip).
    pub fn suppress_completion_check(&mut self) {
        self.auto_finish = false;
    }
}

impl Drop for ActiveOpGuard<'_> {
    fn drop(&mut self) {
        let remaining = self.tray_state.end_backend_op();
        if remaining == 0 {
            self.tray_state.set_activity_tooltip(None);
            if self.auto_finish {
                let app_handle = self.app_handle.clone();
                tauri::async_runtime::spawn(async move {
                    maybe_handle_tray_completion(&app_handle).await;
                });
            }
        }
    }
}

/// Инициализирует иконку и контекстное меню системного трея на старте Tauri.
pub fn setup_tray(app: &App) -> Result<(), String> {
    let open_item = MenuItem::with_id(app, MENU_OPEN_ID, "Открыть Обновщик", true, None::<&str>)
        .map_err(|e| format!("Не удалось создать пункт меню трея «Открыть Обновщик»: {e}"))?;
    let separator = PredefinedMenuItem::separator(app)
        .map_err(|e| format!("Не удалось создать разделитель меню трея: {e}"))?;
    let quit_item = MenuItem::with_id(app, MENU_QUIT_ID, "Выйти", true, None::<&str>)
        .map_err(|e| format!("Не удалось создать пункт меню трея «Выйти»: {e}"))?;

    let menu = Menu::with_items(app, &[&open_item, &separator, &quit_item])
        .map_err(|e| format!("Не удалось собрать контекстное меню трея: {e}"))?;

    let mut builder = TrayIconBuilder::with_id(TRAY_ICON_ID)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .tooltip("Обновщик")
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                restore_main_window(tray.app_handle());
            }
            _ => {}
        })
        .on_menu_event(|app_handle, event| match event.id().as_ref() {
            MENU_OPEN_ID => {
                restore_main_window(app_handle);
            }
            MENU_QUIT_ID => {
                let handle = app_handle.clone();
                tauri::async_runtime::spawn(async move {
                    quit_from_tray(&handle).await;
                });
            }
            _ => {}
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    let tray_icon = builder
        .build(app)
        .map_err(|e| format!("Не удалось инициализировать иконку системного трея: {e}"))?;

    app.state::<TrayRuntimeState>().set_tray_icon(tray_icon);
    Ok(())
}

/// Обрабатывает попытку закрытия главного окна (`X`).
pub fn handle_window_event(window: &tauri::Window, event: &WindowEvent) {
    if window.label() != "main" {
        return;
    }

    if let WindowEvent::CloseRequested { api, .. } = event {
        let app_handle = window.app_handle();
        let tray_state = app_handle.state::<TrayRuntimeState>();
        if tray_state.is_exiting() {
            tray_state.cleanup_tray_icon();
            return;
        }

        let has_active = tray_state.has_active_work();
        let close_behavior = app_handle.state::<SettingsState>().snapshot().close_behavior;

        if has_active || close_behavior == CloseBehavior::MinimizeToTray {
            api.prevent_close();
            hide_main_window_to_tray(app_handle);
            if has_active {
                tray_state.mark_tray_work_in_progress();
                notifications::notify_async(
                    "Обновщик",
                    "Обновщик свернут в трей и продолжает работу",
                );
            }
        } else {
            tray_state.mark_exiting();
            tray_state.cleanup_tray_icon();
            release_app_mutex(app_handle);
        }
    }
}

pub fn hide_main_window_to_tray(app_handle: &AppHandle) {
    app_handle
        .state::<TrayRuntimeState>()
        .hidden_to_tray
        .store(true, Ordering::SeqCst);

    if let Some(window) = app_handle.get_webview_window("main") {
        let _ = window.hide();
    }
}

pub fn restore_main_window(app_handle: &AppHandle) {
    let tray_state = app_handle.state::<TrayRuntimeState>();
    tray_state.hidden_to_tray.store(false, Ordering::SeqCst);
    if let Ok(mut guard) = tray_state.batch.lock() {
        guard.had_tray_work = false;
    }

    if let Some(window) = app_handle.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// Проверяет, завершилась ли фоновая работа в трее, отправляет уведомление Windows
/// и (если включён автовыход) штатно закрывает приложение.
pub async fn maybe_handle_tray_completion(app_handle: &AppHandle) {
    let summary = {
        let tray_state = app_handle.state::<TrayRuntimeState>();
        if tray_state.is_exiting() {
            return;
        }
        tray_state.take_completion_notification()
    };

    let Some(summary_text) = summary else {
        return;
    };

    logger::log_line(&format!("Фоновая работа в трее завершена: {summary_text}"));

    let behavior = app_handle
        .state::<SettingsState>()
        .snapshot()
        .tray_completion_behavior;

    match behavior {
        TrayCompletionBehavior::NotifyOnly => {
            notifications::notify_async("Обновщик", summary_text);
        }
        TrayCompletionBehavior::NotifyAndExit => {
            let text_clone = summary_text.clone();
            let _ = tokio::task::spawn_blocking(move || {
                notifications::notify_sync("Обновщик", &text_clone);
            })
            .await;

            // Повторно проверяем, не открыл ли пользователь окно обратно, пока уходило уведомление.
            let tray_state = app_handle.state::<TrayRuntimeState>();
            if !tray_state.is_hidden_to_tray() || tray_state.has_active_work() {
                return;
            }

            prepare_and_exit_app(app_handle);
        }
    }
}

/// Обрабатывает нажатие «Выйти» в меню трея: отменяет активные загрузки, ждёт очистки `.part`/временных файлов и завершает приложение.
pub async fn quit_from_tray(app_handle: &AppHandle) {
    logger::log_line("Пользователь выбрал «Выйти» в системном трее");
    let tray_state = app_handle.state::<TrayRuntimeState>();
    tray_state.mark_exiting();

    let cancel_registry = app_handle.state::<DownloadCancelRegistry>();
    cancel_registry
        .shutdown_and_cancel_all(EXIT_CANCEL_WAIT_TIMEOUT)
        .await;

    prepare_and_exit_app(app_handle);
}

pub fn prepare_and_exit_app(app_handle: &AppHandle) {
    let tray_state = app_handle.state::<TrayRuntimeState>();
    tray_state.mark_exiting();
    tray_state.cleanup_tray_icon();
    release_app_mutex(app_handle);
    app_handle.exit(0);
}

fn release_app_mutex(app_handle: &AppHandle) {
    if let Some(state) = app_handle.try_state::<ManagedAppMutex>() {
        state.release();
    }
}

/// Обновляет текст подсказки иконки трея на основе текущего этапа скачивания/установки.
pub fn update_tray_activity_tooltip(app_handle: &AppHandle, status: Option<String>) {
    if let Some(tray_state) = app_handle.try_state::<TrayRuntimeState>() {
        tray_state.set_activity_tooltip(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_tray_completion_summaries_accurately() {
        assert_eq!(
            format_completion_summary(1, 0, 0, Some("7-Zip 26.06")),
            "Обновление завершено: 7-Zip 26.06"
        );
        assert_eq!(
            format_completion_summary(1, 0, 0, Some("удаление 7-Zip")),
            "Удаление завершено: 7-Zip"
        );
        assert_eq!(
            format_completion_summary(2, 0, 1, None),
            "Фоновые задачи завершены: успешно 2, отменено 1"
        );
        assert_eq!(
            format_completion_summary(2, 1, 1, None),
            "Фоновые задачи завершены: успешно 2, ошибок 1, отменено 1"
        );
        assert_eq!(
            format_completion_summary(0, 1, 1, None),
            "Фоновые задачи завершены: ошибок 1, отменено 1"
        );
        assert_eq!(
            format_completion_summary(0, 0, 1, None),
            "Скачивание в фоне отменено"
        );
    }
}
