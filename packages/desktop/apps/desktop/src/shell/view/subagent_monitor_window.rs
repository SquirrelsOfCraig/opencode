//! Dedicated popped-out Subagent Monitor window shell: custom drag titlebar on macOS (42 pt,
//! centred label) and Windows / Rune-framed Linux (44 pt, start-aligned label), above the raised
//! Subagent Monitor surface.

use rune::{Cx, El, TextStyle, col, row, text};

use crate::App;
use crate::palette::{Elevate as _, pal};
use super::{chrome, titlebar_height};

const MAC_TITLEBAR_H: f32 = 42.0;
const TITLE: TextStyle = TextStyle::new(13.0, 500.0).lh(16.0);

fn root_title(info: Option<&opencode_kit::model::SessionInfo>) -> Option<&str> {
    info.map(|s| s.title.trim()).filter(|t| !t.is_empty())
}

fn titlebar_label(s: &App) -> String {
    let root = s.kernel.slots.get(&crate::subagents::MONITOR_STATE).root_session.as_deref();
    match root.and_then(|id| root_title(s.session(id))) {
        Some(title) => format!("Monitor \u{00b7} {title}"),
        None => "Subagent Monitor".to_owned(),
    }
}

/// OS window title for a popped-out Subagent Monitor window (`"Monitor · <root title> · OpenCode"`
/// when a root session title is loaded, else `"Subagent Monitor · OpenCode"`).
pub(crate) fn monitor_window_os_title(s: &App) -> String {
    let root = s
        .kernel
        .slots
        .try_untracked(&crate::subagents::MONITOR_STATE)
        .and_then(|m| m.root_session.as_deref());
    match root.and_then(|id| root_title(s.session_untracked(id))) {
        Some(title) => format!("Monitor \u{00b7} {title} \u{00b7} OpenCode"),
        None => "Subagent Monitor \u{00b7} OpenCode".to_owned(),
    }
}

/// Dedicated Subagent Monitor window layout.
pub(super) fn shell(s: &App, cx: &mut Cx<App>) -> El {
    let p = &pal(s.dark(cx));
    cx.time_scale(crate::knobs::time_scale(s));
    cx.reduced_motion(s.effective_reduced_motion(cx.system_reduced_motion()));
    let zoom = s.effective_zoom_for(cx.system_text_scale()).clamp(0.25, 4.0);
    let mac = cfg!(target_os = "macos");
    let custom_titlebar = mac || chrome().caption_row;
    let titlebar = custom_titlebar.then(|| {
        let label = text(titlebar_label(s))
            .font(TITLE)
            .color(p.muted)
            .truncate()
            .shrink()
            .min_w(0.0);
        if mac {
            row()
                .key("monitor-window-titlebar")
                .role("banner")
                .w_full()
                .h(MAC_TITLEBAR_H / zoom)
                .px(96.0)
                .center()
                .fill(p.bg_deep)
                .window_drag()
                .child(label)
        } else {
            let h = titlebar_height(zoom) / zoom;
            row()
                .key("monitor-window-titlebar")
                .role("banner")
                .w_full()
                .h(h)
                .pl(14.0)
                .pr(chrome().caption_w)
                .center_y()
                .fill(p.bg_deep)
                .window_drag()
                .child(label)
        }
    });
    let top_inset = if custom_titlebar { 0.0 } else { 8.0 };
    let panel_w = cx.layout_size("panel").map_or(1100.0, |[w, _]| w);
    let panel = col()
        .key("panel")
        .role("main")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .radius(10.0)
        .fill(p.bg_base)
        .elevate(p.raised)
        .clip_soft(0.0)
        .child(crate::subagents::monitor::view(s, p, panel_w));
    let body = col()
        .key("window-main")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .pl(8.0)
        .pt(top_inset)
        .pr(8.0)
        .pb(8.0)
        .child(panel);
    let window = col()
        .key("window-column")
        .w_full()
        .h_full()
        .children(titlebar)
        .child(body);
    if p.bg_deep.a < 1.0 { window.fill(p.bg_deep) } else { window }
}
