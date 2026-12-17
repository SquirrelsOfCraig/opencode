//! Dedicated popped-out Subagent Monitor window (`Kind::SubagentMonitor`): singleton window
//! open/focus, closing when the last main window closes, and focusing the main window when a card
//! is clicked.

use crate::App;

/// Persistent frame key and window id for the singleton popped-out Subagent Monitor window.
#[cfg(not(target_arch = "wasm32"))]
pub const SUBAGENT_MONITOR_WINDOW_ID: &str = "subagent-monitor";

/// Opens (or focuses) the singleton popped-out Subagent Monitor window.
#[cfg(target_arch = "wasm32")]
pub fn open_subagent_monitor_window(_s: &App) -> bool {
    false
}

/// Opens (or focuses) the singleton popped-out Subagent Monitor window.
#[cfg(not(target_arch = "wasm32"))]
pub fn open_subagent_monitor_window(s: &App) -> bool {
    if !s.persists() || s.window.id.is_empty() {
        return false;
    }
    let existing = super::OPEN.with(|o| {
        o.borrow()
            .iter()
            .find(|w| w.id == SUBAGENT_MONITOR_WINDOW_ID && w.life.is_subagent_monitor())
            .map(|w| (w.handle.clone(), w.app.clone()))
    });
    if let Some((handle, app)) = existing {
        app.wake();
        handle.focus();
        return true;
    }
    let frame = super::open::monitor_frame();
    super::open::open(s, super::Window::subagent_monitor(), frame, false).is_some()
}

/// Closes the popped-out Subagent Monitor window when the last main window closes.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn close_subagent_monitor_window() {
    for app in super::open_apps(|w| w.life.is_subagent_monitor()) {
        app.close();
    }
}

/// True when the dedicated Subagent Monitor window is currently open in this process.
#[cfg(target_arch = "wasm32")]
#[inline]
pub(crate) fn any_subagent_monitor_open(_s: &App) -> bool {
    false
}

/// True when the dedicated Subagent Monitor window is currently open in this process.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn any_subagent_monitor_open(s: &App) -> bool {
    s.window.is_subagent_monitor()
        || super::OPEN.with(|o| {
            o.borrow()
                .iter()
                .any(|w| w.life != super::life::Life::Kept && w.life.is_subagent_monitor())
        })
}

/// Opens `session_id` in the most recently focused main window and brings that window to focus.
#[cfg(target_arch = "wasm32")]
pub fn open_session_in_main(_session_id: String) -> bool {
    false
}

/// Opens `session_id` in the most recently focused main window and brings that window to focus.
#[cfg(not(target_arch = "wasm32"))]
pub fn open_session_in_main(session_id: String) -> bool {
    let Some((_, handle, app)) = super::focused_main() else {
        return false;
    };
    app.update(move |win, tx| {
        tx.instant();
        win.open(&session_id, tx);
    });
    handle.focus();
    true
}
