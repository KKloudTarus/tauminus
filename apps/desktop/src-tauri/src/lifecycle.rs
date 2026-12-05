// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Window lifecycle, system tray, and Quit handshake (spec 10-R11, 10-R12, 10-R13).
//!
//! Close hides the main window to the system tray by default, keeping every
//! session, agent, transfer, and forward running. On Linux without a tray,
//! Close falls back to minimizing the window and Settings reports it. Quit is
//! always its own action and opens the Quit impact dialog in the view before
//! flushing the workspace and exiting.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_domain::settings::Value;
use tauri::ipc::Channel;
use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{App, AppHandle, Manager, Runtime, State, WebviewWindow};

use crate::ipc::{CommandError, ErrorCode};
use crate::settings::Settings;
use crate::workspaces;

/// Identifier for the application's system tray icon.
pub(crate) const TRAY_ID: &str = "main-tray";
/// Tray menu item that restores and focuses the main window.
pub(crate) const TRAY_MENU_SHOW: &str = "tray.show";
/// Tray menu item that opens the Quit confirmation dialog.
pub(crate) const TRAY_MENU_QUIT: &str = "tray.quit";

/// Chosen `workspace.closeButton` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseSetting {
    Tray,
    Quit,
}

/// Chosen `workspace.minimizeButton` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MinimizeSetting {
    Taskbar,
    Tray,
}

/// Effective action taken when the user presses Close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseAction {
    HideToTray,
    AskQuit,
    /// Linux without a tray: keep the app running by minimizing instead of hiding.
    MinimizeFallback,
}

/// Effective action taken when the user presses Minimize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MinimizeAction {
    Taskbar,
    HideToTray,
}

/// Tray menu action parsed from a menu item id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrayMenuAction {
    Show,
    Quit,
}

/// Resolves what Close does given the user's setting and whether a system tray exists.
pub(crate) const fn decide_close(setting: CloseSetting, tray_available: bool) -> CloseAction {
    match setting {
        CloseSetting::Quit => CloseAction::AskQuit,
        CloseSetting::Tray if tray_available => CloseAction::HideToTray,
        CloseSetting::Tray => CloseAction::MinimizeFallback,
    }
}

/// Resolves what Minimize does given the user's setting and whether a system tray exists.
pub(crate) const fn decide_minimize(
    setting: MinimizeSetting,
    tray_available: bool,
) -> MinimizeAction {
    match setting {
        MinimizeSetting::Tray if tray_available => MinimizeAction::HideToTray,
        MinimizeSetting::Taskbar | MinimizeSetting::Tray => MinimizeAction::Taskbar,
    }
}

/// Maps a tray menu item identifier to its action.
pub(crate) fn parse_tray_menu_action(id: &str) -> Option<TrayMenuAction> {
    match id {
        TRAY_MENU_SHOW => Some(TrayMenuAction::Show),
        TRAY_MENU_QUIT => Some(TrayMenuAction::Quit),
        _ => None,
    }
}

/// Reads `workspace.closeButton` from the settings book, defaulting to `Tray`.
pub(crate) fn read_close_setting(settings: &Settings) -> CloseSetting {
    let Ok(book) = settings.book() else {
        return CloseSetting::Tray;
    };
    match book.get("workspace.closeButton", None) {
        Ok((Value::Text(text), _)) if text == "quit" => CloseSetting::Quit,
        _ => CloseSetting::Tray,
    }
}

/// Reads `workspace.minimizeButton` from the settings book, defaulting to `Taskbar`.
pub(crate) fn read_minimize_setting(settings: &Settings) -> MinimizeSetting {
    let Ok(book) = settings.book() else {
        return MinimizeSetting::Taskbar;
    };
    match book.get("workspace.minimizeButton", None) {
        Ok((Value::Text(text), _)) if text == "tray" => MinimizeSetting::Tray,
        _ => MinimizeSetting::Taskbar,
    }
}

/// Current tray and window lifecycle capabilities reported to the webview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LifecycleStatus {
    /// Whether the OS desktop provides a system tray icon.
    pub(crate) tray_available: bool,
    /// True on Linux when no system tray is available, so Close falls back to
    /// minimizing and Settings explains why.
    pub(crate) linux_tray_fallback: bool,
    /// Whether the main window is currently maximized.
    pub(crate) maximized: bool,
}

/// Events pushed from Rust to the main webview over `app_lifecycle_watch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum LifecycleEvent {
    /// Open the Quit confirmation dialog (from OS Close when set to Quit, or tray Quit).
    QuitRequested,
    /// The main window was hidden into the tray.
    HiddenToTray,
    /// The main window was restored from the tray.
    RestoredFromTray,
    /// The window maximized state changed.
    MaximizedChanged { maximized: bool },
}

/// Shared lifecycle state managed by Tauri.
#[derive(Default)]
pub(crate) struct LifecycleState {
    tray_available: AtomicBool,
    linux_tray_fallback: AtomicBool,
    in_tray: AtomicBool,
    quitting: AtomicBool,
    events: Mutex<Option<Channel<LifecycleEvent>>>,
}

impl std::fmt::Debug for LifecycleState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LifecycleState")
            .field("tray_available", &self.tray_available())
            .field("linux_tray_fallback", &self.linux_tray_fallback())
            .field("in_tray", &self.in_tray())
            .field("quitting", &self.is_quitting())
            .finish_non_exhaustive()
    }
}

impl LifecycleState {
    pub(crate) fn set_tray_status(&self, available: bool, linux_fallback: bool) {
        self.tray_available.store(available, Ordering::SeqCst);
        self.linux_tray_fallback
            .store(linux_fallback, Ordering::SeqCst);
    }

    pub(crate) fn tray_available(&self) -> bool {
        self.tray_available.load(Ordering::SeqCst)
    }

    pub(crate) fn linux_tray_fallback(&self) -> bool {
        self.linux_tray_fallback.load(Ordering::SeqCst)
    }

    pub(crate) fn in_tray(&self) -> bool {
        self.in_tray.load(Ordering::SeqCst)
    }

    pub(crate) fn set_in_tray(&self, hidden: bool) {
        self.in_tray.store(hidden, Ordering::SeqCst);
    }

    pub(crate) fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }

    /// Marks the app as quitting. Returns `true` on the first call only.
    pub(crate) fn begin_quit(&self) -> bool {
        !self.quitting.swap(true, Ordering::SeqCst)
    }

    pub(crate) fn set_channel(&self, channel: Channel<LifecycleEvent>) {
        *self.events.lock().unwrap_or_else(PoisonError::into_inner) = Some(channel);
    }

    /// Sends an event to the main webview. Returns `true` when delivered.
    pub(crate) fn send(&self, event: LifecycleEvent) -> bool {
        let guard = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        guard.as_ref().is_some_and(|ch| ch.send(event).is_ok())
    }
}

/// Builds the OS system tray icon with `Show` and `Quit` menu entries.
///
/// If the desktop environment provides no tray (common on minimal Linux
/// sessions), startup continues with `tray_available = false` and
/// `linux_tray_fallback = cfg!(target_os = "linux")`.
pub(crate) fn setup_tray<R: Runtime>(app: &App<R>) {
    let show = match MenuItemBuilder::with_id(TRAY_MENU_SHOW, "Show").build(app) {
        Ok(item) => item,
        Err(error) => {
            tracing::warn!(%error, "could not build tray Show item");
            app.state::<LifecycleState>()
                .set_tray_status(false, cfg!(target_os = "linux"));
            return;
        }
    };
    let quit = match MenuItemBuilder::with_id(TRAY_MENU_QUIT, "Quit").build(app) {
        Ok(item) => item,
        Err(error) => {
            tracing::warn!(%error, "could not build tray Quit item");
            app.state::<LifecycleState>()
                .set_tray_status(false, cfg!(target_os = "linux"));
            return;
        }
    };
    let menu = match MenuBuilder::new(app).items(&[&show, &quit]).build() {
        Ok(menu) => menu,
        Err(error) => {
            tracing::warn!(%error, "could not build tray menu");
            app.state::<LifecycleState>()
                .set_tray_status(false, cfg!(target_os = "linux"));
            return;
        }
    };

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip("Tauminus")
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| {
            let Some(action) = parse_tray_menu_action(event.id().as_ref()) else {
                return;
            };
            match action {
                TrayMenuAction::Show => restore_main_window(app),
                TrayMenuAction::Quit => {
                    restore_main_window(app);
                    if !app
                        .state::<LifecycleState>()
                        .send(LifecycleEvent::QuitRequested)
                    {
                        flush_and_quit(app.clone());
                    }
                }
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                restore_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }

    match builder.build(app) {
        Ok(_tray) => {
            app.state::<LifecycleState>().set_tray_status(true, false);
        }
        Err(error) => {
            tracing::warn!(%error, "system tray is unavailable; falling back to minimize");
            app.state::<LifecycleState>()
                .set_tray_status(false, cfg!(target_os = "linux"));
        }
    }
}

/// Restores, unminimizes, and focuses the main window without touching sessions.
pub(crate) fn restore_main_window<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
    let state = app.state::<LifecycleState>();
    if state.in_tray() {
        state.set_in_tray(false);
        state.send(LifecycleEvent::RestoredFromTray);
    }
}

/// Hides the main window into the tray while keeping all sessions alive.
pub(crate) fn hide_to_tray<R: Runtime>(app: &AppHandle<R>, window: &WebviewWindow<R>) {
    if let Err(error) = window.hide() {
        tracing::warn!(%error, "could not hide window to tray");
        return;
    }
    let state = app.state::<LifecycleState>();
    state.set_in_tray(true);
    state.send(LifecycleEvent::HiddenToTray);
}

/// Handles an OS-level or header Close request according to `workspace.closeButton`.
pub(crate) fn handle_close_request<R: Runtime>(app: &AppHandle<R>, window: &WebviewWindow<R>) {
    let lifecycle = app.state::<LifecycleState>();
    if lifecycle.is_quitting() {
        flush_and_quit(app.clone());
        return;
    }
    let setting = read_close_setting(&app.state::<Settings>());
    match decide_close(setting, lifecycle.tray_available()) {
        CloseAction::HideToTray => hide_to_tray(app, window),
        CloseAction::MinimizeFallback => {
            if let Err(error) = window.minimize() {
                tracing::warn!(%error, "could not minimize window on tray fallback");
            }
        }
        CloseAction::AskQuit => {
            if !lifecycle.send(LifecycleEvent::QuitRequested) {
                flush_and_quit(app.clone());
            }
        }
    }
}

/// Flushes the workspace through `CloseGate` and destroys the main window to exit.
pub(crate) fn flush_and_quit<R: Runtime>(app: AppHandle<R>) {
    let _ = app.state::<LifecycleState>().begin_quit();
    let Some(asked) = app.state::<workspaces::CloseGate>().begin() else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        if asked {
            app.state::<workspaces::CloseGate>()
                .answered(workspaces::CLOSE_WAIT)
                .await;
        }
        if let workspaces::WorkspacesState::Ready(workspaces) =
            &*app.state::<workspaces::WorkspacesState>()
            && let Err(error) = workspaces.flush().await
        {
            tracing::warn!(%error, "the workspace could not be saved");
        }
        if let Some(window) = app.get_webview_window("main")
            && let Err(error) = window.destroy()
        {
            tracing::warn!(%error, "the window could not be closed");
        }
        app.exit(0);
    });
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "tauri command")]
pub(crate) fn app_lifecycle_status<R: Runtime>(
    app: AppHandle<R>,
    lifecycle: State<'_, LifecycleState>,
) -> LifecycleStatus {
    let maximized = app
        .get_webview_window("main")
        .and_then(|w| w.is_maximized().ok())
        .unwrap_or(false);
    LifecycleStatus {
        tray_available: lifecycle.tray_available(),
        linux_tray_fallback: lifecycle.linux_tray_fallback(),
        maximized,
    }
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "tauri command")]
pub(crate) fn app_lifecycle_watch(
    events: Channel<LifecycleEvent>,
    lifecycle: State<'_, LifecycleState>,
) {
    lifecycle.set_channel(events);
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "tauri command")]
pub(crate) fn app_window_minimize<R: Runtime>(
    app: AppHandle<R>,
    lifecycle: State<'_, LifecycleState>,
    settings: State<'_, Settings>,
) -> Result<(), CommandError> {
    let Some(window) = app.get_webview_window("main") else {
        return Err(CommandError::new(
            ErrorCode::Unavailable,
            "main window is not available",
        ));
    };
    let setting = read_minimize_setting(&settings);
    match decide_minimize(setting, lifecycle.tray_available()) {
        MinimizeAction::HideToTray => hide_to_tray(&app, &window),
        MinimizeAction::Taskbar => window
            .minimize()
            .map_err(|e| CommandError::new(ErrorCode::Unavailable, e.to_string()))?,
    }
    Ok(())
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "tauri command")]
pub(crate) fn app_window_toggle_maximize<R: Runtime>(
    app: AppHandle<R>,
    lifecycle: State<'_, LifecycleState>,
) -> Result<bool, CommandError> {
    let Some(window) = app.get_webview_window("main") else {
        return Err(CommandError::new(
            ErrorCode::Unavailable,
            "main window is not available",
        ));
    };
    let was_maximized = window.is_maximized().unwrap_or(false);
    let next = if was_maximized {
        window
            .unmaximize()
            .map_err(|e| CommandError::new(ErrorCode::Unavailable, e.to_string()))?;
        false
    } else {
        window
            .maximize()
            .map_err(|e| CommandError::new(ErrorCode::Unavailable, e.to_string()))?;
        true
    };
    lifecycle.send(LifecycleEvent::MaximizedChanged { maximized: next });
    Ok(next)
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "tauri command")]
pub(crate) fn app_window_close_request<R: Runtime>(app: AppHandle<R>) -> Result<(), CommandError> {
    let Some(window) = app.get_webview_window("main") else {
        return Err(CommandError::new(
            ErrorCode::Unavailable,
            "main window is not available",
        ));
    };
    handle_close_request(&app, &window);
    Ok(())
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "tauri command")]
pub(crate) fn app_window_restore<R: Runtime>(app: AppHandle<R>) {
    restore_main_window(&app);
}

#[tauri::command]
#[specta::specta]
pub(crate) fn app_quit_confirm<R: Runtime>(app: AppHandle<R>) {
    flush_and_quit(app);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_goes_to_tray_by_default_when_tray_is_available() {
        assert_eq!(
            decide_close(CloseSetting::Tray, true),
            CloseAction::HideToTray
        );
    }

    #[test]
    fn close_falls_back_to_minimize_when_tray_is_unavailable() {
        assert_eq!(
            decide_close(CloseSetting::Tray, false),
            CloseAction::MinimizeFallback
        );
    }

    #[test]
    fn close_asks_to_quit_when_set_to_quit_regardless_of_tray() {
        assert_eq!(decide_close(CloseSetting::Quit, true), CloseAction::AskQuit);
        assert_eq!(
            decide_close(CloseSetting::Quit, false),
            CloseAction::AskQuit
        );
    }

    #[test]
    fn minimize_follows_setting_and_falls_back_to_taskbar_without_tray() {
        assert_eq!(
            decide_minimize(MinimizeSetting::Taskbar, true),
            MinimizeAction::Taskbar
        );
        assert_eq!(
            decide_minimize(MinimizeSetting::Tray, true),
            MinimizeAction::HideToTray
        );
        assert_eq!(
            decide_minimize(MinimizeSetting::Tray, false),
            MinimizeAction::Taskbar
        );
    }

    #[test]
    fn tray_menu_parses_show_and_quit_only() {
        assert_eq!(
            parse_tray_menu_action(TRAY_MENU_SHOW),
            Some(TrayMenuAction::Show)
        );
        assert_eq!(
            parse_tray_menu_action(TRAY_MENU_QUIT),
            Some(TrayMenuAction::Quit)
        );
        assert_eq!(parse_tray_menu_action("other"), None);
    }

    #[test]
    fn begin_quit_is_idempotent() {
        let state = LifecycleState::default();
        assert!(!state.is_quitting());
        assert!(state.begin_quit());
        assert!(state.is_quitting());
        assert!(!state.begin_quit());
    }
}
