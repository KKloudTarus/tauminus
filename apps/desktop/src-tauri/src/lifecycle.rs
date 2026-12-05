// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Window lifecycle, system tray, and Quit handshake (spec 10-R11, 10-R12, 10-R13).
//!
//! Close hides the main window to the system tray by default, keeping every
//! session, agent, transfer, and forward running. On Linux without a usable
//! tray host, Close falls back to minimizing the window and Settings reports
//! it. Quit is always its own action and opens the Quit impact dialog in the
//! view before flushing the workspace and exiting.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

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
/// Maximum wait for an off-thread Linux tray probe before falling back to minimize.
#[cfg(target_os = "linux")]
pub(crate) const TRAY_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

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
    /// Linux without a usable tray host: keep the app running by minimizing instead of hiding.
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

/// State of the `StatusNotifierWatcher` service on the Linux session D-Bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux StatusNotifier states")
)]
pub(crate) enum SniWatcherState {
    /// No `StatusNotifierWatcher` owns the D-Bus name.
    Absent,
    /// A watcher is running (e.g. KDE Plasma without a System Tray widget),
    /// but `IsStatusNotifierHostRegistered` is `false`.
    WatcherWithoutHost,
    /// A watcher is running and at least one display host is registered.
    HostRegistered,
}

/// State of the legacy X11 `XEmbed` system tray selection on Linux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux XEmbed tray variants")
)]
pub(crate) enum XEmbedTray {
    /// No window owns `_NET_SYSTEM_TRAY_S<screen>`.
    Absent,
    /// Owned by an XEmbed-to-SNI proxy (such as KDE's `xembedsniproxy`), which
    /// cannot display icons on its own without a registered SNI host.
    SniProxy,
    /// Owned by a standalone legacy system tray.
    Standalone,
}

/// Resolves what Close does given the user's setting and whether a usable tray host exists.
pub(crate) const fn decide_close(setting: CloseSetting, tray_available: bool) -> CloseAction {
    match setting {
        CloseSetting::Quit => CloseAction::AskQuit,
        CloseSetting::Tray if tray_available => CloseAction::HideToTray,
        CloseSetting::Tray => CloseAction::MinimizeFallback,
    }
}

/// Resolves what Minimize does given the user's setting and whether a usable tray host exists.
pub(crate) const fn decide_minimize(
    setting: MinimizeSetting,
    tray_available: bool,
) -> MinimizeAction {
    match setting {
        MinimizeSetting::Tray if tray_available => MinimizeAction::HideToTray,
        MinimizeSetting::Taskbar | MinimizeSetting::Tray => MinimizeAction::Taskbar,
    }
}

/// Pure decision for whether the desktop environment offers a usable system tray.
///
/// On macOS and Windows a tray is part of the OS shell. On Linux:
/// - If a `StatusNotifier` display host is registered -> usable only when the
///   desktop is not KDE/Plasma with its System Tray widget removed
///   (`plasma_widget_confirmed`). Plasma 6 reports `IsStatusNotifierHostRegistered`
///   as `true` even when no System Tray applet exists, so we require affirmative
///   confirmation of a System Tray widget on KDE/Plasma.
/// - If a `StatusNotifier` watcher is running with **no** registered host -> `false`.
/// - Only when no SNI watcher exists at all does a standalone (non-proxy)
///   `XEmbed` tray selection owner count as usable.
pub(crate) const fn detect_tray_host_available(
    is_linux: bool,
    sni: SniWatcherState,
    xembed: XEmbedTray,
    plasma_widget_confirmed: bool,
) -> bool {
    if !is_linux {
        return true;
    }
    match sni {
        SniWatcherState::HostRegistered => plasma_widget_confirmed,
        SniWatcherState::WatcherWithoutHost => false,
        SniWatcherState::Absent => matches!(xembed, XEmbedTray::Standalone),
    }
}

/// Checks whether a KDE Plasma `plasma-org.kde.plasma.desktop-appletsrc` config
/// contains an active System Tray widget (`plugin=org.kde.plasma.systemtray`).
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "KDE Plasma System Tray widget check")
)]
pub(crate) fn plasma_has_system_tray_widget(appletsrc: &str) -> bool {
    let mut in_applet_section = false;
    for raw in appletsrc.lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_applet_section = line.contains("[Applets][");
            continue;
        }
        if in_applet_section && line == "plugin=org.kde.plasma.systemtray" {
            return true;
        }
    }
    false
}

/// Outcome of an asynchronous tray probe before hiding the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux async hide transition outcome")
)]
pub(crate) enum HideOutcome {
    /// Tray host is usable; hide the window into the tray.
    HideToTray,
    /// Tray host is unavailable while the window is visible; minimize to taskbar.
    Minimize,
    /// Tray host disappeared while the window was already hidden in the tray;
    /// caller MUST `show()` the window before `minimize()` to restore a taskbar entry.
    ShowAndMinimize,
}

/// Returns `true` when an `XEmbed` selection owner's `WM_CLASS`, `WM_NAME`, or
/// process name identifies an XEmbed-to-SNI proxy (such as KDE's `xembedsniproxy`).
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux tray probe")
)]
pub(crate) fn is_xembed_proxy_window(class_or_name: &str) -> bool {
    class_or_name
        .to_ascii_lowercase()
        .contains("xembedsniproxy")
}

/// Parses a D-Bus boolean property reply (`IsStatusNotifierHostRegistered`)
/// from `dbus-send`, `gdbus`, or `busctl`.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux tray probe")
)]
pub(crate) fn parse_dbus_bool_property(output: &str) -> Option<bool> {
    if output.contains("boolean true")
        || output.contains("(<true>,)")
        || output.contains("(true,)")
        || output.trim() == "b true"
    {
        Some(true)
    } else if output.contains("boolean false")
        || output.contains("(<false>,)")
        || output.contains("(false,)")
        || output.trim() == "b false"
    {
        Some(false)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn probe_sni_watcher(bus_name: &str) -> SniWatcherState {
    use std::process::Command;

    if let Ok(out) = Command::new("dbus-send")
        .args([
            "--session",
            &format!("--dest={bus_name}"),
            "--type=method_call",
            "--print-reply=literal",
            "--reply-timeout=400",
            "/StatusNotifierWatcher",
            "org.freedesktop.DBus.Properties.Get",
            &format!("string:{bus_name}"),
            "string:IsStatusNotifierHostRegistered",
        ])
        .output()
        && out.status.success()
        && let Some(registered) = parse_dbus_bool_property(&String::from_utf8_lossy(&out.stdout))
    {
        return if registered {
            SniWatcherState::HostRegistered
        } else {
            SniWatcherState::WatcherWithoutHost
        };
    }

    if let Ok(out) = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--timeout",
            "1",
            "--dest",
            bus_name,
            "--object-path",
            "/StatusNotifierWatcher",
            "--method",
            "org.freedesktop.DBus.Properties.Get",
            bus_name,
            "IsStatusNotifierHostRegistered",
        ])
        .output()
        && out.status.success()
        && let Some(registered) = parse_dbus_bool_property(&String::from_utf8_lossy(&out.stdout))
    {
        return if registered {
            SniWatcherState::HostRegistered
        } else {
            SniWatcherState::WatcherWithoutHost
        };
    }

    if let Ok(out) = Command::new("busctl")
        .args([
            "--user",
            "--timeout=400ms",
            "get-property",
            bus_name,
            "/StatusNotifierWatcher",
            bus_name,
            "IsStatusNotifierHostRegistered",
        ])
        .output()
        && out.status.success()
        && let Some(registered) = parse_dbus_bool_property(&String::from_utf8_lossy(&out.stdout))
    {
        return if registered {
            SniWatcherState::HostRegistered
        } else {
            SniWatcherState::WatcherWithoutHost
        };
    }

    SniWatcherState::Absent
}

/// Checks whether a legacy X11 `XEmbed` system tray owns the
/// `_NET_SYSTEM_TRAY_S<screen>` selection, and whether that owner is an
/// XEmbed-to-SNI proxy rather than a standalone tray display.
#[cfg(target_os = "linux")]
fn xembed_tray_status() -> XEmbedTray {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};

    if std::env::var_os("DISPLAY").is_none() {
        return XEmbedTray::Absent;
    }
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return XEmbedTray::Absent;
    };
    let atom_name = format!("_NET_SYSTEM_TRAY_S{screen_num}");
    let Ok(cookie) = conn.intern_atom(true, atom_name.as_bytes()) else {
        return XEmbedTray::Absent;
    };
    let Ok(reply) = cookie.reply() else {
        return XEmbedTray::Absent;
    };
    if reply.atom == x11rb::NONE {
        return XEmbedTray::Absent;
    }
    let Some(owner) = conn
        .get_selection_owner(reply.atom)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.owner)
        .filter(|&id| id != x11rb::NONE)
    else {
        return XEmbedTray::Absent;
    };

    let wm_class = conn
        .get_property(false, owner, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| String::from_utf8_lossy(&reply.value).into_owned())
        .unwrap_or_default();
    let wm_name = conn
        .get_property(false, owner, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| String::from_utf8_lossy(&reply.value).into_owned())
        .unwrap_or_default();
    if is_xembed_proxy_window(&wm_class) || is_xembed_proxy_window(&wm_name) {
        return XEmbedTray::SniProxy;
    }

    // Also inspect `_NET_WM_PID` -> `/proc/<pid>/comm` for unnamed proxy windows.
    if let Ok(pid_atom) = conn.intern_atom(true, b"_NET_WM_PID")
        && let Ok(pid_reply) = pid_atom.reply()
        && pid_reply.atom != x11rb::NONE
        && let Ok(prop) = conn.get_property(false, owner, pid_reply.atom, AtomEnum::CARDINAL, 0, 1)
        && let Ok(prop_reply) = prop.reply()
        && let Some(pid) = prop_reply.value32().and_then(|mut iter| iter.next())
        && let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        && is_xembed_proxy_window(&comm)
    {
        return XEmbedTray::SniProxy;
    }

    XEmbedTray::Standalone
}

#[cfg(target_os = "linux")]
fn is_kde_plasma_session() -> bool {
    if std::env::var_os("KDE_FULL_SESSION").is_some() {
        return true;
    }
    std::env::var("XDG_CURRENT_DESKTOP")
        .ok()
        .is_some_and(|desktop| desktop.to_ascii_lowercase().contains("kde"))
}

#[cfg(target_os = "linux")]
fn plasma_widget_confirmed() -> bool {
    if !is_kde_plasma_session() {
        return true;
    }
    let config_root = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config"))
        });
    let Some(path) = config_root.map(|dir| dir.join("plasma-org.kde.plasma.desktop-appletsrc"))
    else {
        return false;
    };
    std::fs::read_to_string(path)
        .map(|content| plasma_has_system_tray_widget(&content))
        .unwrap_or(false)
}

/// Probes whether the current OS session provides a usable tray host.
pub(crate) fn probe_tray_host() -> bool {
    #[cfg(target_os = "linux")]
    {
        let sni = if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
            match probe_sni_watcher("org.kde.StatusNotifierWatcher") {
                SniWatcherState::Absent => {
                    probe_sni_watcher("org.freedesktop.StatusNotifierWatcher")
                }
                state => state,
            }
        } else {
            SniWatcherState::Absent
        };
        let xembed = if matches!(sni, SniWatcherState::Absent) {
            xembed_tray_status()
        } else {
            XEmbedTray::Absent
        };
        let plasma_ok = if matches!(sni, SniWatcherState::HostRegistered) {
            plasma_widget_confirmed()
        } else {
            false
        };
        detect_tray_host_available(true, sni, xembed, plasma_ok)
    }
    #[cfg(not(target_os = "linux"))]
    {
        detect_tray_host_available(false, SniWatcherState::Absent, XEmbedTray::Absent, true)
    }
}

/// Runs a blocking tray probe off the UI thread with a strict timeout.
/// Returns `false` if the probe hangs or times out (safe fallback to minimize).
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux bounded tray probe")
)]
pub(crate) async fn probe_with_timeout<F>(probe: F, timeout: Duration) -> bool
where
    F: FnOnce() -> bool + Send + 'static,
{
    tokio::time::timeout(timeout, tokio::task::spawn_blocking(probe))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false)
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
    /// Whether the OS desktop provides a usable system tray icon.
    pub(crate) tray_available: bool,
    /// True on Linux when no system tray host is available, so Close falls back
    /// to minimizing and Settings explains why.
    pub(crate) linux_tray_fallback: bool,
    /// Whether the main window is currently maximized.
    pub(crate) maximized: bool,
}

/// Events pushed from Rust to the main webview over `app_lifecycle_watch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum LifecycleEvent {
    /// Open the Quit confirmation dialog (from OS Close when set to Quit, or tray Quit).
    QuitRequested,
    /// The main window was hidden into the tray.
    HiddenToTray,
    /// The main window was restored from the tray.
    RestoredFromTray,
    /// The window maximized state changed.
    MaximizedChanged { maximized: bool },
    /// System tray availability changed while the window was running.
    TrayAvailabilityChanged {
        tray_available: bool,
        linux_tray_fallback: bool,
    },
}

/// Shared lifecycle state managed by Tauri.
#[derive(Default)]
pub(crate) struct LifecycleState {
    tray_available: AtomicBool,
    linux_tray_fallback: AtomicBool,
    in_tray: AtomicBool,
    quitting: AtomicBool,
    /// Serializes asynchronous Linux hide probes so rapid Close actions never overlap.
    hide_probe_in_flight: AtomicBool,
    /// Set when Quit is requested before the main webview registers its channel,
    /// so confirmation is never bypassed during startup.
    pending_quit: AtomicBool,
    events: Mutex<Option<Channel<LifecycleEvent>>>,
}

impl std::fmt::Debug for LifecycleState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LifecycleState")
            .field("tray_available", &self.tray_available())
            .field("linux_tray_fallback", &self.linux_tray_fallback())
            .field("in_tray", &self.in_tray())
            .field("quitting", &self.is_quitting())
            .field("pending_quit", &self.has_pending_quit())
            .finish_non_exhaustive()
    }
}

impl LifecycleState {
    /// Updates tray availability and notifies the main webview when it changes.
    ///
    /// Returns `true` when the window was hidden in the tray and the tray just
    /// disappeared, signalling that the caller must recover the window to the
    /// taskbar so the user is never stranded without a Show action.
    pub(crate) fn set_tray_status(&self, available: bool, linux_fallback: bool) -> bool {
        let prev_available = self.tray_available.swap(available, Ordering::SeqCst);
        let prev_fallback = self
            .linux_tray_fallback
            .swap(linux_fallback, Ordering::SeqCst);
        let recover_hidden = !available && self.in_tray.swap(false, Ordering::SeqCst);
        if recover_hidden {
            let _ = self.send(LifecycleEvent::RestoredFromTray);
        }
        if prev_available != available || prev_fallback != linux_fallback {
            let _ = self.send(LifecycleEvent::TrayAvailabilityChanged {
                tray_available: available,
                linux_tray_fallback: linux_fallback,
            });
        }
        recover_hidden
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

    pub(crate) fn has_pending_quit(&self) -> bool {
        self.pending_quit.load(Ordering::SeqCst)
    }

    /// Marks the app as quitting. Returns `true` on the first call only.
    pub(crate) fn begin_quit(&self) -> bool {
        !self.quitting.swap(true, Ordering::SeqCst)
    }

    /// Acquires the single-flight hide-probe slot. Returns `false` if a probe is already running.
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        allow(dead_code, reason = "Linux hide probe serialization")
    )]
    pub(crate) fn begin_hide_probe(&self) -> bool {
        !self.hide_probe_in_flight.swap(true, Ordering::SeqCst)
    }

    /// Releases the single-flight hide-probe slot.
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        allow(dead_code, reason = "Linux hide probe serialization")
    )]
    pub(crate) fn end_hide_probe(&self) {
        self.hide_probe_in_flight.store(false, Ordering::SeqCst);
    }

    /// Resolves the outcome of a hide-to-tray probe, guaranteeing that an
    /// already-hidden window is shown before minimizing if the tray disappeared.
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        allow(dead_code, reason = "Linux hide probe transition")
    )]
    pub(crate) fn resolve_hide_probe(&self, probe_ok: bool) -> HideOutcome {
        if probe_ok {
            HideOutcome::HideToTray
        } else if self.set_tray_status(false, true) {
            HideOutcome::ShowAndMinimize
        } else {
            HideOutcome::Minimize
        }
    }

    /// Registers the main webview's event channel and flushes any Quit request
    /// that arrived while the view was still initializing.
    pub(crate) fn set_channel(&self, channel: Channel<LifecycleEvent>) {
        *self.events.lock().unwrap_or_else(PoisonError::into_inner) = Some(channel);
        if self.pending_quit.swap(false, Ordering::SeqCst)
            && !self.send(LifecycleEvent::QuitRequested)
        {
            self.pending_quit.store(true, Ordering::SeqCst);
        }
    }

    /// Sends an event to the main webview. Returns `true` when delivered.
    pub(crate) fn send(&self, event: LifecycleEvent) -> bool {
        let guard = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        guard.as_ref().is_some_and(|ch| ch.send(event).is_ok())
    }

    /// Requests the Quit confirmation dialog in the main webview.
    ///
    /// Never bypasses confirmation: if the webview channel is not registered
    /// yet or delivery fails, queues the request until the listener attaches
    /// and keeps the application open.
    pub(crate) fn request_quit(&self) -> bool {
        if self.send(LifecycleEvent::QuitRequested) {
            self.pending_quit.store(false, Ordering::SeqCst);
            true
        } else {
            self.pending_quit.store(true, Ordering::SeqCst);
            false
        }
    }
}

/// Builds the OS system tray icon with `Show` and `Quit` menu entries.
///
/// On Linux, verifies that a `StatusNotifier` host is registered or a standalone
/// `XEmbed` tray selection owner exists before marking the tray usable;
/// otherwise records `tray_available = false` and `linux_tray_fallback = true`
/// so Close minimizes instead of hiding into an invisible tray.
pub(crate) fn setup_tray<R: Runtime>(app: &App<R>) {
    if !probe_tray_host() {
        tracing::info!("no usable system tray host detected; falling back to minimize");
        let _ = app
            .state::<LifecycleState>()
            .set_tray_status(false, cfg!(target_os = "linux"));
        return;
    }

    let show = match MenuItemBuilder::with_id(TRAY_MENU_SHOW, "Show").build(app) {
        Ok(item) => item,
        Err(error) => {
            tracing::warn!(%error, "could not build tray Show item");
            let _ = app
                .state::<LifecycleState>()
                .set_tray_status(false, cfg!(target_os = "linux"));
            return;
        }
    };
    let quit = match MenuItemBuilder::with_id(TRAY_MENU_QUIT, "Quit").build(app) {
        Ok(item) => item,
        Err(error) => {
            tracing::warn!(%error, "could not build tray Quit item");
            let _ = app
                .state::<LifecycleState>()
                .set_tray_status(false, cfg!(target_os = "linux"));
            return;
        }
    };
    let menu = match MenuBuilder::new(app).items(&[&show, &quit]).build() {
        Ok(menu) => menu,
        Err(error) => {
            tracing::warn!(%error, "could not build tray menu");
            let _ = app
                .state::<LifecycleState>()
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
                    // Never bypass the Quit confirmation dialog if the view is
                    // still starting up; queue until the channel attaches.
                    let _ = app.state::<LifecycleState>().request_quit();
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
            let _ = app.state::<LifecycleState>().set_tray_status(true, false);
            #[cfg(target_os = "linux")]
            spawn_linux_tray_monitor(app.handle().clone());
        }
        Err(error) => {
            tracing::warn!(%error, "system tray is unavailable; falling back to minimize");
            let _ = app
                .state::<LifecycleState>()
                .set_tray_status(false, cfg!(target_os = "linux"));
        }
    }
}

/// Polls Linux tray host availability periodically while the app runs so
/// tooltips and Settings update promptly if the desktop tray disappears, and
/// returns an already-hidden window to the taskbar on tray loss.
#[cfg(target_os = "linux")]
fn spawn_linux_tray_monitor<R: Runtime>(app: AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(3));
        interval.tick().await;
        loop {
            interval.tick().await;
            let lifecycle = app.state::<LifecycleState>();
            if lifecycle.is_quitting() {
                break;
            }
            let available = probe_with_timeout(probe_tray_host, TRAY_PROBE_TIMEOUT).await;
            if lifecycle.set_tray_status(available, !available)
                && let Some(window) = app.get_webview_window("main")
            {
                // Tray disappeared while hidden: bring the window back to the taskbar.
                let _ = window.show();
                let _ = window.minimize();
            }
        }
    });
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

/// Hides the window to tray, verifying Linux tray availability off the UI thread
/// with a bounded timeout and single-flight serialization so rapid Close actions
/// never race or strand a hidden window without a taskbar entry.
fn hide_to_tray_or_minimize<R: Runtime>(app: &AppHandle<R>, window: &WebviewWindow<R>) {
    #[cfg(target_os = "linux")]
    {
        if !app.state::<LifecycleState>().begin_hide_probe() {
            return;
        }
        let app = app.clone();
        let window = window.clone();
        tauri::async_runtime::spawn(async move {
            let available = probe_with_timeout(probe_tray_host, TRAY_PROBE_TIMEOUT).await;
            let lifecycle = app.state::<LifecycleState>();
            let outcome = lifecycle.resolve_hide_probe(available);
            lifecycle.end_hide_probe();
            match outcome {
                HideOutcome::HideToTray => hide_to_tray(&app, &window),
                HideOutcome::ShowAndMinimize => {
                    let _ = window.show();
                    if let Err(error) = window.minimize() {
                        tracing::warn!(%error, "could not minimize recovered window");
                    }
                }
                HideOutcome::Minimize => {
                    if let Err(error) = window.minimize() {
                        tracing::warn!(%error, "could not minimize window on tray fallback");
                    }
                }
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    {
        hide_to_tray(app, window);
    }
}

/// Handles an OS-level or header Close request according to `workspace.closeButton`.
///
/// Never blocks the native UI thread with D-Bus probes: Quit and already-known
/// fallback paths run immediately, and Linux tray verification runs off-thread
/// with a bounded fallback.
pub(crate) fn handle_close_request<R: Runtime>(app: &AppHandle<R>, window: &WebviewWindow<R>) {
    let lifecycle = app.state::<LifecycleState>();
    if lifecycle.is_quitting() {
        flush_and_quit(app.clone());
        return;
    }
    let setting = read_close_setting(&app.state::<Settings>());
    match decide_close(setting, lifecycle.tray_available()) {
        CloseAction::AskQuit => {
            // Keep the window open and queue the request if the view has not
            // registered its lifecycle channel yet.
            let _ = lifecycle.request_quit();
        }
        CloseAction::MinimizeFallback => {
            if let Err(error) = window.minimize() {
                tracing::warn!(%error, "could not minimize window on tray fallback");
            }
        }
        CloseAction::HideToTray => hide_to_tray_or_minimize(app, window),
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
        MinimizeAction::Taskbar => window
            .minimize()
            .map_err(|e| CommandError::new(ErrorCode::Unavailable, e.to_string()))?,
        MinimizeAction::HideToTray => hide_to_tray_or_minimize(&app, &window),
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
    use std::sync::{Arc, Mutex};

    use tauri::ipc::InvokeResponseBody;

    use super::*;

    fn capture_channel() -> (Channel<LifecycleEvent>, Arc<Mutex<Vec<LifecycleEvent>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let channel = Channel::new(move |body| {
            if let InvokeResponseBody::Json(json) = body
                && let Ok(event) = serde_json::from_str::<LifecycleEvent>(&json)
            {
                seen_clone.lock().unwrap().push(event);
            }
            Ok(())
        });
        (channel, seen)
    }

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
    fn linux_tray_availability_rejects_plasma6_without_widget_and_kde_watcher_without_host() {
        // Non-Linux OSes provide a native shell tray.
        assert!(detect_tray_host_available(
            false,
            SniWatcherState::Absent,
            XEmbedTray::Absent,
            false
        ));
        // Linux with a registered StatusNotifier host and confirmed display (GNOME/Waybar or Plasma with widget).
        assert!(detect_tray_host_available(
            true,
            SniWatcherState::HostRegistered,
            XEmbedTray::Absent,
            true
        ));
        // Plasma 6 where watcher reports IsStatusNotifierHostRegistered = true,
        // but the System Tray widget was removed (plasma_widget_confirmed = false).
        assert!(!detect_tray_host_available(
            true,
            SniWatcherState::HostRegistered,
            XEmbedTray::Absent,
            false
        ));
        // Kubuntu/KDE without a System Tray widget: SNI watcher exists without a host,
        // and xembedsniproxy owns _NET_SYSTEM_TRAY_S0 with an unnamed window.
        assert!(!detect_tray_host_available(
            true,
            SniWatcherState::WatcherWithoutHost,
            XEmbedTray::Standalone,
            false
        ));
        assert!(!detect_tray_host_available(
            true,
            SniWatcherState::WatcherWithoutHost,
            XEmbedTray::SniProxy,
            false
        ));
        // Standalone XEmbed tray when no SNI watcher is running.
        assert!(detect_tray_host_available(
            true,
            SniWatcherState::Absent,
            XEmbedTray::Standalone,
            false
        ));
        // No SNI watcher and only an XEmbed proxy or no tray at all.
        assert!(!detect_tray_host_available(
            true,
            SniWatcherState::Absent,
            XEmbedTray::SniProxy,
            false
        ));
        assert!(!detect_tray_host_available(
            true,
            SniWatcherState::Absent,
            XEmbedTray::Absent,
            false
        ));

        let with_tray = "[Containments][2][Applets][8]\nplugin=org.kde.plasma.systemtray\n";
        let without_tray = "[Containments][2][Applets][4]\nplugin=org.kde.plasma.digitalclock\n";
        assert!(plasma_has_system_tray_widget(with_tray));
        assert!(!plasma_has_system_tray_widget(without_tray));
        assert!(!plasma_has_system_tray_widget(""));

        assert!(is_xembed_proxy_window("xembedsniproxy\0xembedsniproxy\0"));
        assert!(is_xembed_proxy_window("XEmbedSNIProxy"));
        assert!(!is_xembed_proxy_window("trayer\0panel\0"));
        assert!(!is_xembed_proxy_window(""));
    }

    #[test]
    fn hide_probe_serializes_rapid_requests_and_recovers_hidden_window_on_subsequent_failure() {
        let state = LifecycleState::default();
        assert!(!state.set_tray_status(true, false));

        // First probe acquires the single-flight slot; an overlapping probe is rejected.
        assert!(state.begin_hide_probe());
        assert!(!state.begin_hide_probe());
        assert_eq!(state.resolve_hide_probe(true), HideOutcome::HideToTray);
        state.end_hide_probe();

        // First close hid the window into the tray.
        state.set_in_tray(true);

        // Next probe fails after tray disappears: must ShowAndMinimize so the window
        // returns to the taskbar rather than minimizing while still hidden.
        let (channel, seen) = capture_channel();
        state.set_channel(channel);
        assert!(state.begin_hide_probe());
        assert_eq!(
            state.resolve_hide_probe(false),
            HideOutcome::ShowAndMinimize
        );
        state.end_hide_probe();
        assert!(!state.in_tray());
        assert!(!state.tray_available());
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                LifecycleEvent::RestoredFromTray,
                LifecycleEvent::TrayAvailabilityChanged {
                    tray_available: false,
                    linux_tray_fallback: true,
                },
            ]
        );
    }

    #[test]
    fn dbus_property_parser_distinguishes_true_false_and_error() {
        assert_eq!(
            parse_dbus_bool_property("   variant       boolean true\n"),
            Some(true)
        );
        assert_eq!(parse_dbus_bool_property("(<true>,)\n"), Some(true));
        assert_eq!(parse_dbus_bool_property("b true\n"), Some(true));
        assert_eq!(
            parse_dbus_bool_property("   variant       boolean false\n"),
            Some(false)
        );
        assert_eq!(parse_dbus_bool_property("(<false>,)\n"), Some(false));
        assert_eq!(parse_dbus_bool_property("b false\n"), Some(false));
        assert_eq!(parse_dbus_bool_property(""), None);
    }

    #[test]
    fn tray_loss_while_hidden_signals_window_recovery_and_notifies_view() {
        let state = LifecycleState::default();
        assert!(!state.set_tray_status(true, false));

        let (channel, seen) = capture_channel();
        state.set_channel(channel);
        state.set_in_tray(true);

        // Tray host disappears while the window is hidden in the tray.
        assert!(state.set_tray_status(false, true));
        assert!(!state.in_tray());
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                LifecycleEvent::RestoredFromTray,
                LifecycleEvent::TrayAvailabilityChanged {
                    tray_available: false,
                    linux_tray_fallback: true,
                },
            ]
        );
    }

    #[tokio::test]
    async fn unresponsive_tray_watcher_falls_back_within_timeout() {
        let fast = probe_with_timeout(|| true, Duration::from_millis(200)).await;
        assert!(fast);

        // Simulate a hung D-Bus call by blocking on a channel that stays open until after timeout.
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let hanging = probe_with_timeout(
            move || {
                let _ = rx.recv();
                true
            },
            Duration::from_millis(40),
        )
        .await;
        drop(tx);
        assert!(!hanging);
    }

    #[test]
    fn quit_request_before_channel_queues_and_delivers_on_attach_without_quitting() {
        let state = LifecycleState::default();
        assert!(!state.request_quit());
        assert!(!state.is_quitting());
        assert!(state.has_pending_quit());

        let (channel, seen) = capture_channel();
        state.set_channel(channel);
        assert!(!state.has_pending_quit());
        assert!(!state.is_quitting());
        assert_eq!(*seen.lock().unwrap(), vec![LifecycleEvent::QuitRequested]);
    }

    #[test]
    fn quit_request_with_failing_channel_stays_open_and_redelivers_to_next_channel() {
        let state = LifecycleState::default();
        let broken: Channel<LifecycleEvent> =
            Channel::new(|_| Err(tauri::Error::AssetNotFound("closed".into())));
        state.set_channel(broken);

        assert!(!state.request_quit());
        assert!(!state.is_quitting());
        assert!(state.has_pending_quit());

        let (channel, seen) = capture_channel();
        state.set_channel(channel);
        assert!(!state.has_pending_quit());
        assert_eq!(*seen.lock().unwrap(), vec![LifecycleEvent::QuitRequested]);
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
