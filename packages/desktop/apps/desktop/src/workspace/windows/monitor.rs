//! Dedicated popped-out Subagent Monitor windows (`Kind::SubagentMonitor`), scoped per root
//! session: open/focus per `(root_session, server)`, closing all monitor windows when the last
//! main window closes, and focusing the main window when a card is clicked.

#[cfg(not(target_arch = "wasm32"))]
use std::cell::RefCell;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicU64, Ordering};

use opencode_kit::servers::ServerKey;
#[cfg(not(target_arch = "wasm32"))]
use rune::WindowHandle;

use crate::App;

/// Persistent frame key and window id prefix for popped-out Subagent Monitor windows.
#[cfg(not(target_arch = "wasm32"))]
pub const SUBAGENT_MONITOR_WINDOW_ID: &str = "subagent-monitor";

#[cfg(not(target_arch = "wasm32"))]
static NEXT_MONITOR_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(not(target_arch = "wasm32"))]
struct PendingMonitor {
    id: String,
    root_session: Option<String>,
    server: ServerKey,
    handle: WindowHandle,
}

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    /// Monitor windows created via `rune::open_window` before `on_created` calls `register`.
    static PENDING_MONITORS: RefCell<Vec<PendingMonitor>> = const { RefCell::new(Vec::new()) };
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn clear_pending(id: &str) {
    PENDING_MONITORS.with(|p| p.borrow_mut().retain(|m| m.id != id));
}

/// Opens (or focuses) a popped-out Subagent Monitor window scoped to `root_session`.
#[cfg(target_arch = "wasm32")]
pub fn open_subagent_monitor_window(_s: &App, _root_session: Option<String>) -> bool {
    false
}

/// Opens (or focuses) a popped-out Subagent Monitor window scoped to `root_session`.
#[cfg(not(target_arch = "wasm32"))]
pub fn open_subagent_monitor_window(s: &App, root_session: Option<String>) -> bool {
    if !s.persists() || s.window.id.is_empty() {
        return false;
    }
    let server = match &*s.route {
        crate::Route::Session { server, .. } => server.clone(),
        _ => crate::servers::runtime::active(s).clone(),
    };
    let same_scope = |r: &Option<String>, srv: &ServerKey| {
        *r == root_session && crate::servers::runtime::same_peer_key(srv, &server)
    };
    let existing = super::OPEN.with(|o| {
        o.borrow()
            .iter()
            .find(|w| {
                w.life != super::life::Life::Kept
                    && w.life != super::life::Life::Closing
                    && w.life.is_subagent_monitor()
                    && !w.handle.is_closed()
                    && w.monitor.as_ref().is_some_and(|(r, srv)| same_scope(r, srv))
            })
            .map(|w| (w.handle.clone(), w.app.clone()))
    });
    if let Some((handle, app)) = existing {
        app.wake();
        handle.focus();
        return true;
    }
    let pending = PENDING_MONITORS.with(|p| {
        let mut p = p.borrow_mut();
        p.retain(|m| !m.handle.is_closed());
        p.iter()
            .find(|m| same_scope(&m.root_session, &m.server))
            .map(|m| m.handle.clone())
    });
    if let Some(handle) = pending {
        handle.focus();
        return true;
    }

    let (open_count, occupied) = super::OPEN.with(|o| {
        let o = o.borrow();
        let mut count = 0usize;
        let mut positions = Vec::new();
        for w in o.iter().filter(|w| {
            w.life != super::life::Life::Kept
                && w.life != super::life::Life::Closing
                && w.life.is_subagent_monitor()
                && !w.handle.is_closed()
        }) {
            count += 1;
            if let Some(p) = w.handle.placement() {
                positions.push(p.position);
            }
        }
        (count, positions)
    });
    let pending_count = PENDING_MONITORS.with(|p| p.borrow().len());
    let frame = super::open::monitor_frame_cascaded(open_count + pending_count, &occupied);
    let seq = NEXT_MONITOR_SEQ.fetch_add(1, Ordering::Relaxed);
    let id = format!("{SUBAGENT_MONITOR_WINDOW_ID}-{seq}");
    let Some(handle) = super::open::open(
        s,
        super::Window::subagent_monitor(id.clone(), root_session.clone(), server.clone()),
        frame,
        false,
    ) else {
        return false;
    };
    let registered = super::OPEN.with(|o| o.borrow().iter().any(|w| w.id == id));
    if !registered && !handle.is_closed() {
        PENDING_MONITORS.with(|p| {
            p.borrow_mut().push(PendingMonitor {
                id,
                root_session,
                server,
                handle,
            });
        });
    }
    true
}

/// Closes all popped-out Subagent Monitor windows when the last main window closes.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn close_subagent_monitor_window() {
    for app in super::open_apps(|w| w.life.is_subagent_monitor()) {
        app.close();
    }
    let pending: Vec<WindowHandle> = PENDING_MONITORS.with(|p| {
        p.borrow_mut().drain(..).map(|m| m.handle).collect()
    });
    for h in pending {
        if !h.is_closed() {
            h.close();
        }
    }
}

/// True when any live Subagent Monitor window on `server` satisfies `wants(root_session)`.
#[cfg(target_arch = "wasm32")]
#[inline]
pub(crate) fn any_subagent_monitor_for(
    _s: &App,
    _server: &ServerKey,
    _wants: impl FnMut(Option<&str>) -> bool,
) -> bool {
    false
}

/// True when any live Subagent Monitor window on `server` satisfies `wants(root_session)`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn any_subagent_monitor_for(
    s: &App,
    server: &ServerKey,
    mut wants: impl FnMut(Option<&str>) -> bool,
) -> bool {
    if s.window.is_subagent_monitor() {
        let matches_srv = s
            .kernel
            .slots
            .try_untracked(&crate::subagents::MONITOR_SERVER)
            .and_then(|srv| srv.as_ref())
            .is_none_or(|srv| crate::servers::runtime::same_peer_key(srv, server));
        if matches_srv {
            let root = s
                .kernel
                .slots
                .try_untracked(&crate::subagents::MONITOR_STATE)
                .and_then(|m| m.root_session.as_deref());
            if wants(root) {
                return true;
            }
        }
    }
    let open_match = super::OPEN.with(|o| {
        o.borrow().iter().any(|w| {
            w.life != super::life::Life::Kept
                && w.life != super::life::Life::Closing
                && w.life.is_subagent_monitor()
                && !w.handle.is_closed()
                && w.monitor.as_ref().is_some_and(|(root, srv)| {
                    crate::servers::runtime::same_peer_key(srv, server) && wants(root.as_deref())
                })
        })
    });
    if open_match {
        return true;
    }
    PENDING_MONITORS.with(|p| {
        let mut p = p.borrow_mut();
        p.retain(|m| !m.handle.is_closed());
        p.iter().any(|m| {
            crate::servers::runtime::same_peer_key(&m.server, server)
                && wants(m.root_session.as_deref())
        })
    })
}

/// Opens `session_id` on `server` (when provided) in the most recently focused main window and
/// brings that window to focus.
#[cfg(target_arch = "wasm32")]
pub fn open_session_in_main(_session_id: String, _server: Option<ServerKey>) -> bool {
    false
}

/// Opens `session_id` on `server` (when provided) in the most recently focused main window and
/// brings that window to focus.
#[cfg(not(target_arch = "wasm32"))]
pub fn open_session_in_main(session_id: String, server: Option<ServerKey>) -> bool {
    let Some((_, handle, app)) = super::focused_main() else {
        return false;
    };
    app.update(move |win, tx| {
        tx.instant();
        if let Some(srv) =
            server.or_else(|| crate::servers::runtime::server_for_session(win, &session_id))
            && srv != *crate::servers::runtime::active(win)
        {
            crate::servers::runtime::switch(win, &srv);
        }
        win.open(&session_id, tx);
    });
    handle.focus();
    true
}
