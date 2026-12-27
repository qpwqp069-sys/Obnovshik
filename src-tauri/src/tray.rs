use crate::github::DownloadCancelRegistry;
use crate::logger;
use crate::notifications;
use crate::settings::{CloseBehavior, SettingsState, TrayCompletionBehavior};
use crate::ManagedAppMutex;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{App, AppHandle, Manager, WindowEvent};

const TRAY_ICON_ID: &str = "obnovshik-main-tray";
const MENU_OPEN_ID: &str = "tray-open";
const MENU_QUIT_ID: &str = "tray-quit";
const EXIT_CANCEL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_TOOLTIP_UTF16_UNITS: usize = 127;

/// Структурированный тип фоновой операции для формирования итогового уведомления в трее.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskOutcomeKind {
    InstallOrUpdate,
    Uninstall,
    SelfUpdate,
}

#[derive(Debug, Default)]
struct TrayCoreState {
    hidden_to_tray: bool,
    is_exiting: bool,
    active_backend_ops: usize,
    op_generation: u64,
    active_tooltip_gen: Option<u64>,
    tooltip_seq: u64,
    batch_active: bool,
    had_tray_work: bool,
    succeeded: usize,
    failed: usize,
    cancelled: usize,
    last_app_name: Option<String>,
    last_action_kind: Option<TaskOutcomeKind>,
    last_detail_label: Option<String>,
    self_update_version: Option<String>,
    activity_tooltip: Option<String>,
    last_op_tooltip: Option<String>,
}

impl TrayCoreState {
    fn reset_outcomes(&mut self) {
        self.had_tray_work = false;
        self.succeeded = 0;
        self.failed = 0;
        self.cancelled = 0;
        self.last_app_name = None;
        self.last_action_kind = None;
        self.last_detail_label = None;
    }

    fn compute_tooltip_text(&self) -> String {
        match (self.activity_tooltip.as_deref(), self.self_update_version.as_deref()) {
            (Some(act), _) => format!("Обновщик — {act}"),
            (None, Some(ver)) => format!("Обновщик — доступно обновление {ver}"),
            (None, None) => "Обновщик".to_string(),
        }
    }
}

#[derive(Default)]
struct TooltipSlot {
    icon: Option<TrayIcon>,
    applied_seq: u64,
}

/// Управляет иконкой системного трея, состоянием сворачивания, активными задачами и автовыходом.
/// Всё изменяемое состояние синхронизировано единым `StdMutex<TrayCoreState>`.
pub struct TrayRuntimeState {
    core: StdMutex<TrayCoreState>,
    tray_icon: StdMutex<TooltipSlot>,
}

impl TrayRuntimeState {
    pub fn new() -> Self {
        Self {
            core: StdMutex::new(TrayCoreState::default()),
            tray_icon: StdMutex::new(TooltipSlot::default()),
        }
    }

    fn lock_core(&self) -> std::sync::MutexGuard<'_, TrayCoreState> {
        self.core.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_tray_icon(&self, icon: TrayIcon) {
        let mut slot = self.tray_icon.lock().unwrap_or_else(|e| e.into_inner());
        slot.icon = Some(icon);
    }

    pub fn is_exiting(&self) -> bool {
        self.lock_core().is_exiting
    }

    pub fn mark_exiting(&self) {
        self.lock_core().is_exiting = true;
    }

    pub fn is_hidden_to_tray(&self) -> bool {
        self.lock_core().hidden_to_tray
    }

    pub fn has_active_backend_ops(&self) -> bool {
        self.lock_core().active_backend_ops > 0
    }

    pub fn has_active_work(&self) -> bool {
        let core = self.lock_core();
        core.active_backend_ops > 0 || core.batch_active
    }

    pub fn begin_backend_op(&self) -> u64 {
        let mut core = self.lock_core();
        core.active_backend_ops += 1;
        core.op_generation = core.op_generation.wrapping_add(1);
        core.op_generation
    }

    /// Завершает операцию поколения `op_gen`.
    /// Возвращает `(became_idle, should_refresh_tooltip)`, чтобы устаревший `Drop` не затирал более новую подсказку,
    /// но проверка завершения фоновых задач в трее всё равно запускалась при простое.
    pub fn end_backend_op(&self, op_gen: u64) -> (bool, bool) {
        let mut core = self.lock_core();
        core.active_backend_ops = core.active_backend_ops.saturating_sub(1);
        let became_idle = core.active_backend_ops == 0;
        let mut refresh_tooltip = false;

        if became_idle {
            // Не затираем подсказку, если её успела обновить более новая операция.
            if core.active_tooltip_gen.is_none_or(|g| g <= op_gen) {
                core.last_op_tooltip = core.activity_tooltip.take();
                core.active_tooltip_gen = None;
                refresh_tooltip = true;
            }
            if !core.hidden_to_tray && !core.batch_active {
                core.reset_outcomes();
            }
        }

        (became_idle, refresh_tooltip)
    }

    /// Начинает пакетную очередь задач, НЕ стирая уже накопленные неотправленные итоги.
    pub fn begin_task_batch(&self) {
        let mut core = self.lock_core();
        core.batch_active = true;
        if core.hidden_to_tray {
            core.had_tray_work = true;
        }
    }

    pub fn finish_task_batch(&self) {
        let mut core = self.lock_core();
        core.batch_active = false;
        if !core.hidden_to_tray && core.active_backend_ops == 0 {
            core.reset_outcomes();
        }
    }

    pub fn record_task_outcome(
        &self,
        app_name: &str,
        kind: TaskOutcomeKind,
        succeeded: bool,
        cancelled: bool,
        detail_label: Option<String>,
    ) {
        let mut core = self.lock_core();
        if core.hidden_to_tray {
            core.had_tray_work = true;
        }

        if cancelled {
            core.cancelled += 1;
            if core.succeeded == 0 && core.failed == 0 {
                core.last_app_name = Some(app_name.to_string());
                core.last_action_kind = Some(kind);
                core.last_detail_label = None;
            }
        } else if succeeded {
            core.succeeded += 1;
            core.last_app_name = Some(app_name.to_string());
            core.last_action_kind = Some(kind);
            core.last_detail_label = detail_label;
        } else {
            core.failed += 1;
            if core.succeeded == 0 {
                core.last_app_name = Some(app_name.to_string());
                core.last_action_kind = Some(kind);
                core.last_detail_label = None;
            }
        }
    }

    pub fn set_hidden_to_tray(&self, hidden: bool) {
        let mut core = self.lock_core();
        core.hidden_to_tray = hidden;
        if !hidden {
            core.had_tray_work = false;
            if !core.batch_active && core.active_backend_ops == 0 {
                core.reset_outcomes();
            }
        }
    }

    pub fn mark_tray_work_in_progress(&self) {
        self.lock_core().had_tray_work = true;
    }

    pub fn set_self_update_version(&self, version: Option<String>) {
        let (seq, truncated) = {
            let mut core = self.lock_core();
            core.self_update_version = version;
            core.tooltip_seq = core.tooltip_seq.wrapping_add(1);
            (
                core.tooltip_seq,
                truncate_utf16_tooltip(&core.compute_tooltip_text(), MAX_TOOLTIP_UTF16_UNITS),
            )
        };
        self.apply_tooltip_if_latest(seq, truncated);
    }

    pub fn set_activity_tooltip(&self, status: Option<String>) {
        let (seq, truncated) = {
            let mut core = self.lock_core();
            core.activity_tooltip = status;
            if core.activity_tooltip.is_some() {
                // Привязываем подсказку к поколению самой свежей активной операции,
                // чтобы её собственный `ActiveOpGuard::drop` корректно очистил подсказку,
                // а устаревший `Drop` предыдущей операции — нет.
                core.active_tooltip_gen = Some(core.op_generation);
            } else {
                core.active_tooltip_gen = None;
            }
            core.tooltip_seq = core.tooltip_seq.wrapping_add(1);
            (
                core.tooltip_seq,
                truncate_utf16_tooltip(&core.compute_tooltip_text(), MAX_TOOLTIP_UTF16_UNITS),
            )
        };
        self.apply_tooltip_if_latest(seq, truncated);
    }

    fn refresh_tooltip(&self) {
        let (seq, truncated) = {
            let mut core = self.lock_core();
            core.tooltip_seq = core.tooltip_seq.wrapping_add(1);
            (
                core.tooltip_seq,
                truncate_utf16_tooltip(&core.compute_tooltip_text(), MAX_TOOLTIP_UTF16_UNITS),
            )
        };
        self.apply_tooltip_if_latest(seq, truncated);
    }

    fn apply_tooltip_if_latest(&self, seq: u64, truncated: String) {
        let mut slot = self.tray_icon.lock().unwrap_or_else(|e| e.into_inner());
        if seq <= slot.applied_seq {
            return;
        }
        slot.applied_seq = seq;
        if let Some(icon) = slot.icon.as_ref() {
            let _ = icon.set_tooltip(Some(truncated));
        }
    }

    pub fn cleanup_tray_icon(&self) {
        let mut slot = self.tray_icon.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(icon) = slot.icon.take() {
            let _ = icon.set_visible(false);
            drop(icon);
        }
    }

    fn take_completion_notification(&self) -> Option<String> {
        let mut core = self.lock_core();
        if core.is_exiting
            || !core.hidden_to_tray
            || core.active_backend_ops > 0
            || core.batch_active
            || !core.had_tray_work
        {
            return None;
        }

        let succeeded = core.succeeded;
        let failed = core.failed;
        let cancelled = core.cancelled;
        let last_kind = core.last_action_kind;
        let single_label = core
            .last_detail_label
            .take()
            .or_else(|| core.last_app_name.take());

        core.reset_outcomes();

        if succeeded == 0 && failed == 0 && cancelled == 0 {
            return None;
        }

        Some(format_completion_summary(
            succeeded,
            failed,
            cancelled,
            last_kind,
            single_label.as_deref(),
        ))
    }
}

/// Обрезает текст подсказки по лимиту UTF-16 code units (Win32 `NOTIFYICONDATAW.szTip` = 128 с NUL),
/// не разрывая суррогатные пары.
pub(crate) fn truncate_utf16_tooltip(text: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let ch_units = ch.len_utf16();
        if units + ch_units > max_units {
            break;
        }
        out.push(ch);
        units += ch_units;
    }
    out
}

pub(crate) fn format_completion_summary(
    succeeded: usize,
    failed: usize,
    cancelled: usize,
    last_kind: Option<TaskOutcomeKind>,
    single_label: Option<&str>,
) -> String {
    if succeeded == 1 && failed == 0 && cancelled == 0 {
        return match (last_kind, single_label) {
            (Some(TaskOutcomeKind::Uninstall), Some(label)) => {
                format!("Удаление завершено: {label}")
            }
            (Some(TaskOutcomeKind::Uninstall), None) => "Удаление программы завершено".to_string(),
            (Some(TaskOutcomeKind::SelfUpdate), Some(label)) => {
                format!("Самообновление завершено: {label}")
            }
            (Some(TaskOutcomeKind::SelfUpdate), None) => "Обновщик обновлён".to_string(),
            (_, Some(label)) => format!("Обновление завершено: {label}"),
            (_, None) => "Операция с программой завершена".to_string(),
        };
    }

    if succeeded == 0 && failed == 1 && cancelled == 0 {
        return match (last_kind, single_label) {
            (Some(TaskOutcomeKind::Uninstall), Some(name)) => {
                format!("Не удалось удалить {name}")
            }
            (Some(TaskOutcomeKind::SelfUpdate), Some(name)) => {
                format!("Не удалось обновить {name}")
            }
            (_, Some(name)) => format!("Ошибка при операции с {name}"),
            (_, None) => "Не удалось завершить задачу в фоне (ошибок: 1)".to_string(),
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
    op_gen: u64,
    auto_finish: bool,
}

impl<'a> ActiveOpGuard<'a> {
    pub fn start(app_handle: &'a AppHandle, tray_state: &'a TrayRuntimeState) -> Self {
        let op_gen = tray_state.begin_backend_op();
        Self {
            app_handle,
            tray_state,
            op_gen,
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
        let (became_idle, refresh_tooltip) = self.tray_state.end_backend_op(self.op_gen);
        if refresh_tooltip {
            self.tray_state.refresh_tooltip();
        }
        if became_idle && self.auto_finish {
            let app_handle = self.app_handle.clone();
            tauri::async_runtime::spawn(async move {
                maybe_handle_tray_completion(&app_handle).await;
            });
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
        .set_hidden_to_tray(true);

    if let Some(window) = app_handle.get_webview_window("main") {
        let _ = window.hide();
    }
}

pub fn restore_main_window(app_handle: &AppHandle) {
    app_handle
        .state::<TrayRuntimeState>()
        .set_hidden_to_tray(false);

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

            // Повторно проверяем состояние после отправки уведомления, чтобы не выйти во время
            // уже начатого выхода, новой задачи или возвращённого пользователем окна.
            let tray_state = app_handle.state::<TrayRuntimeState>();
            if tray_state.is_exiting()
                || !tray_state.is_hidden_to_tray()
                || tray_state.has_active_work()
            {
                return;
            }

            prepare_and_exit_app(app_handle);
        }
    }
}

#[cfg(windows)]
fn confirm_force_exit_during_active_op() -> bool {
    use std::ptr;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO,
    };

    let text: Vec<u16> = "Сейчас выполняется установка или удаление программы.\nПринудительный выход может оставить временные файлы или осиротевший установщик.\n\nВыйти всё равно?\0"
        .encode_utf16()
        .collect();
    let caption: Vec<u16> = "Обновщик\0".encode_utf16().collect();

    // SAFETY: обе строки завершаются нулём и валидны на время вызова `MessageBoxW`.
    let choice = unsafe {
        MessageBoxW(
            ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
        )
    };
    choice == IDYES
}

#[cfg(not(windows))]
fn confirm_force_exit_during_active_op() -> bool {
    true
}

/// Обрабатывает нажатие «Выйти» в меню трея: сначала отменяет активные загрузки,
/// а если всё ещё выполняется установка/удаление — спрашивает подтверждение у пользователя.
pub async fn quit_from_tray(app_handle: &AppHandle) {
    logger::log_line("Пользователь выбрал «Выйти» в системном трее");
    let cancel_registry = app_handle.state::<DownloadCancelRegistry>();
    cancel_registry
        .cancel_all_and_wait(EXIT_CANCEL_WAIT_TIMEOUT)
        .await;

    let tray_state = app_handle.state::<TrayRuntimeState>();
    if tray_state.has_active_backend_ops() {
        let should_exit = tokio::task::spawn_blocking(confirm_force_exit_during_active_op)
            .await
            .unwrap_or(false);
        if !should_exit {
            logger::log_line(
                "Выход из трея отменён пользователем — выполняется активная установка или удаление",
            );
            return;
        }
    }

    tray_state.mark_exiting();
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
            format_completion_summary(1, 0, 0, Some(TaskOutcomeKind::InstallOrUpdate), Some("7-Zip 26.06")),
            "Обновление завершено: 7-Zip 26.06"
        );
        assert_eq!(
            format_completion_summary(1, 0, 0, Some(TaskOutcomeKind::Uninstall), Some("7-Zip")),
            "Удаление завершено: 7-Zip"
        );
        assert_eq!(
            format_completion_summary(1, 0, 0, Some(TaskOutcomeKind::SelfUpdate), Some("Обновщик v1.5.1")),
            "Самообновление завершено: Обновщик v1.5.1"
        );
        assert_eq!(
            format_completion_summary(0, 1, 0, Some(TaskOutcomeKind::InstallOrUpdate), Some("VLC")),
            "Ошибка при операции с VLC"
        );
        assert_eq!(
            format_completion_summary(0, 1, 0, Some(TaskOutcomeKind::Uninstall), Some("qBittorrent")),
            "Не удалось удалить qBittorrent"
        );
        assert_eq!(
            format_completion_summary(2, 0, 1, None, None),
            "Фоновые задачи завершены: успешно 2, отменено 1"
        );
        assert_eq!(
            format_completion_summary(2, 1, 1, None, None),
            "Фоновые задачи завершены: успешно 2, ошибок 1, отменено 1"
        );
        assert_eq!(
            format_completion_summary(0, 1, 1, None, None),
            "Фоновые задачи завершены: ошибок 1, отменено 1"
        );
        assert_eq!(
            format_completion_summary(0, 0, 1, None, None),
            "Скачивание в фоне отменено"
        );
    }

    #[test]
    fn truncates_tooltip_by_utf16_units_without_splitting_surrogate_pairs() {
        let with_emoji = format!("{}🚀{}", "a".repeat(126), "b".repeat(5));
        let truncated = truncate_utf16_tooltip(&with_emoji, MAX_TOOLTIP_UTF16_UNITS);
        // 126 ASCII + 🚀 (2 UTF-16 units) = 128 > 127, поэтому эмодзи целиком не добавляется.
        assert_eq!(truncated.encode_utf16().count(), 126);
        assert!(!truncated.contains('🚀'));

        let exact_fit = format!("{}🚀", "a".repeat(125));
        let kept = truncate_utf16_tooltip(&exact_fit, MAX_TOOLTIP_UTF16_UNITS);
        assert_eq!(kept.encode_utf16().count(), 127);
        assert!(kept.ends_with('🚀'));

        let cyrillic = "Обновщик — обновление ".repeat(10);
        let cyr_trunc = truncate_utf16_tooltip(&cyrillic, MAX_TOOLTIP_UTF16_UNITS);
        assert!(cyr_trunc.encode_utf16().count() <= MAX_TOOLTIP_UTF16_UNITS);
    }

    #[test]
    fn begin_task_batch_preserves_unsent_single_outcome_and_single_error_keeps_name() {
        let state = TrayRuntimeState::new();
        state.set_hidden_to_tray(true);

        state.record_task_outcome(
            "7-Zip",
            TaskOutcomeKind::InstallOrUpdate,
            true,
            false,
            Some("7-Zip 26.06".to_string()),
        );
        state.begin_task_batch();
        assert!(state.take_completion_notification().is_none());
        state.record_task_outcome(
            "Git",
            TaskOutcomeKind::InstallOrUpdate,
            true,
            false,
            Some("Git 2.48".to_string()),
        );
        state.finish_task_batch();

        let summary = state
            .take_completion_notification()
            .expect("combined batch summary");
        assert_eq!(
            summary,
            "Обновление завершено: успешно обработано программ — 2"
        );

        state.record_task_outcome(
            "OBS Studio",
            TaskOutcomeKind::InstallOrUpdate,
            false,
            false,
            None,
        );
        let err_summary = state
            .take_completion_notification()
            .expect("single error summary");
        assert_eq!(err_summary, "Ошибка при операции с OBS Studio");
    }

    #[test]
    fn old_op_drop_does_not_clobber_newer_activity_tooltip_or_race_toctou() {
        let state = TrayRuntimeState::new();
        state.set_hidden_to_tray(true);

        let gen1 = state.begin_backend_op();
        state.set_activity_tooltip(Some("обновление 7-Zip".to_string()));
        let gen2 = state.begin_backend_op();
        state.set_activity_tooltip(Some("обновление Git".to_string()));

        // Завершение первой операции при ещё активной второй не должно сбрасывать tooltip.
        assert_eq!(state.end_backend_op(gen1), (false, false));
        assert_eq!(
            state.lock_core().activity_tooltip.as_deref(),
            Some("обновление Git")
        );
        assert!(state.take_completion_notification().is_none());

        // Завершение последней операции очищает её собственную подсказку и сигнализирует простой.
        assert_eq!(state.end_backend_op(gen2), (true, true));
        assert!(state.lock_core().activity_tooltip.is_none());

        // Если после завершения старой операции уже стартовала новая (gen3) и выставила tooltip,
        // устаревший `end_backend_op(gen1)` не должен затирать более свежую подсказку,
        // но флаг became_idle остаётся корректным.
        let _gen3 = state.begin_backend_op();
        state.set_activity_tooltip(Some("новая задача".to_string()));
        assert_eq!(state.end_backend_op(gen1), (true, false));
        assert_eq!(
            state.lock_core().activity_tooltip.as_deref(),
            Some("новая задача")
        );
    }
}
