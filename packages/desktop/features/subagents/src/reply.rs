//! Subagent session bottom status bar (`packages/app/src/session/composer/subagent-bar.tsx`).
//!
//! A subagent session takes no prompts, so its composer slot is one quiet status line on the
//! timeline's own surface: the run's state and duration, the agent, provider / model and variant,
//! and the way back (`Main session` / `Esc`).

use opencode_kit::client::{Prompt, Write};
use opencode_kit::model::{self, SessionInfo};
use rune::{El, Key, KeyEvent, TextStyle, Tx, col, el, icon, row, text};
use rune_theme_opencode::icons as ic;
use session_view::focus::FocusExt;
use session_view::palette::{Pal, kit};
use session_view::style::{INSTANT, UI, activity_ring_sized, activity_ring_static};

use crate::{SubagentModel, SubagentsHost, open_parent, run_clock, run_time, shells_view, subtree_running};

/// The open page's session when it's a subagent's.
pub fn subagent_page(host: &dyn SubagentsHost) -> Option<&SessionInfo> {
    let id = host.active_session_id()?;
    host.session_info(id).filter(|i| i.parent.is_some())
}

/// The write that sends `prompt` to `session`, a subagent's as any other.
pub fn send_write(_host: &dyn SubagentsHost, session: &str, prompt: Prompt) -> Write {
    Write::Send { session: session.to_owned(), prompt }
}

/// Esc on a subagent's page: back to the session that started it
/// (`packages/app/src/session/composer/region.tsx:201-205`).
pub fn esc(host: &mut dyn SubagentsHost, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let m = ev.mods;
    ev.key == Key::Escape && !m.cmd && !m.ctrl && !m.alt && !m.shift && subagent_page(host).is_some() && open_parent(host, tx)
}

/// The bar's words (`subagent-bar.tsx`): 12 on 16 at 440, tabular, faint.
const BAR: TextStyle = TextStyle::new(12.0, 440.0).lh(16.0).tracking(-0.04).features("\"tnum\"");
/// The back button's label (`Button size="small"`): 13 on 20 at 530.
const BACK: TextStyle = TextStyle::new(13.0, 530.0).lh(20.0).tracking(-0.04);
/// Trailing linear fade when left metadata overflows a narrow bar (1.5 em at 12 pt `BAR`).
const SUMMARY_FADE: f32 = 18.0;
/// Minimum width the model name keeps while truncating so it never collapses to 0 pt and leaves
/// an orphaned variant label beside `·`.
const MODEL_MIN_W: f32 = 40.0;
/// Maximum lines kept in an inline subagent-dock shell tail scroller.
const DOCK_TAIL_LINES: usize = 80;
/// Maximum height for an inline shell command inside the subagent dock (3 lines at 13/20).
const DOCK_CMD_MAX_H: f32 = 3.0 * shells_view::COMMAND.line_height;
/// Maximum height for an inline shell output viewport inside the subagent dock (8 lines at 13/20).
const DOCK_OUTPUT_MAX_H: f32 = 8.0 * shells_view::COMMAND.line_height;

/// How long the latest run took, or has taken so far: from when it started (`time.busy`), not
/// from when the session was made, so a follow-up that wakes an old worker counts its own
/// seconds. A running session's `busy` counts only when it's this run's: after its last idle and
/// not ahead of the unrounded clock (in a run's first partial second it is ahead of the
/// whole-second `run_clock`, and is still valid). Without one, a running session counts from when
/// its last run ended (`run_started`) and a finished one from its creation. Never below zero.
fn run_ms(host: &dyn SubagentsHost, info: &SessionInfo, running: bool) -> i64 {
    let (end, start) = if running {
        let now = host.now_ms();
        let since_idle = info.idle.unwrap_or(info.created);
        let start = match info.busy.get() {
            Some(busy) if busy >= info.created && busy >= since_idle && busy <= now => busy,
            _ => host.run_started(&info.id, None),
        };
        (run_clock(host), start)
    } else {
        let end = info.idle.unwrap_or(info.updated);
        let start = match info.busy.get() {
            Some(busy) if busy >= info.created && busy <= end => busy,
            _ => info.created,
        };
        (end, start)
    };
    (end - start).max(0)
}

fn bar_w(s: &str) -> f32 {
    if s.is_empty() { 0.0 } else { rune::text::measure(s, &[], BAR, None).0 }
}

/// Subagent status bar in the composer dock slot (`packages/app/src/session/composer/subagent-bar.tsx`):
/// status icon, status & duration, agent, provider / model & variant, and `Main session` (`Esc`).
/// Only what is known shows, with one `·` separator between neighbours.
pub fn status_line<H: SubagentsHost + 'static>(host: &H, p: &Pal, id: &str) -> Option<El> {
    if host.session_info(id).is_none_or(|i| i.parent.is_none()) {
        return None;
    }
    let back = build_back_shell(p, host.shows_esc_keycap()).on_press(|s: &mut H, tx: &mut Tx| back_to_parent(s, tx));
    build_status_line(host, p, id, back)
}

/// Compact list of work currently running inside subagent `id` (nested subagents, scripts, and
/// shells) with elapsed time, shown above [`status_line`] when viewing a subagent's chat.
pub fn running_list<H: SubagentsHost + 'static>(host: &H, p: &Pal, id: &str) -> Option<El> {
    if host.session_info(id).is_none_or(|i| i.parent.is_none()) {
        return None;
    }
    let items = crate::running_subagents(host, id);
    let scripts = crate::jobs::scripts(host, id);
    let shells: Vec<crate::Shell> = crate::shells::running_for(host, id).into_iter().cloned().collect();
    if items.is_empty() && scripts.is_empty() && shells.is_empty() {
        return None;
    }
    let now = run_clock(host);
    let mut rows = col().key("subagent-running-rows").w_full().gap(2.0);
    for it in &items {
        let name = session_view::activity::events::agent_name(Some(&it.agent)).unwrap_or_default();
        let model = host.subagent_model(&it.session);
        let lead = crate::marks::subagent_lead(p, model.as_ref().and_then(|m| m.provider_icon), crate::marks::subagent_dot(host, p, &it.session).or(Some(p.info)));
        let meta = crate::context::subagent_meta(host, &it.session);
        let ms = (it.started > 0).then(|| (now - it.started).max(0));
        let mut r = row().key(format!("sub-run-{}", it.session)).w_full().h(24.0).px(6.0).gap(6.0).center_y().child(lead);
        if !name.is_empty() {
            r = r.child(session_view::popover::badge(p, &name).key("agent"));
        }
        r = r
            .child(text(it.label.clone()).key("label").font(BAR).color(p.muted).truncate_fade().grow(1.0).shrink().min_w(0.0))
            .children(meta.map(|m| text(m).key("meta").font(crate::ELAPSED).color(p.faint).single_line()))
            .children(ms.map(|ms| run_time(format!("sub-run-time-{}", it.session), ms, crate::ELAPSED, p.faint)));
        rows = rows.child(r);
    }
    for sc in &scripts {
        let lead = crate::marks::lead(p, crate::activity::Kind::Script, Some(p.info));
        let ms = (sc.started > 0).then(|| (now - sc.started).max(0));
        rows = rows.child(
            row()
                .key(format!("sub-script-{}", sc.id))
                .w_full()
                .h(24.0)
                .px(6.0)
                .gap(6.0)
                .center_y()
                .child(lead)
                .child(text(sc.label.clone()).key("label").font(BAR).color(p.muted).truncate_fade().grow(1.0).shrink().min_w(0.0))
                .children(ms.map(|ms| run_time(format!("sub-script-time-{}", sc.id), ms, crate::ELAPSED, p.faint))),
        );
    }
    let scope = host.server_scope();
    for sh in &shells {
        let expanded = host
            .shells()
            .reply
            .contains(scope, id, &sh.id, |a, b| host.same_server_scope(a, b));
        rows = rows.child(build_shell_item(host, p, id, sh, now, expanded));
    }
    Some(
        col()
            .key("subagent-running-list")
            .w_full()
            .max_w(session_view::style::dock_w())
            .py(4.0)
            .radius(8.0)
            .fill(p.layer1)
            .border(1.0, p.border_muted)
            .child(rows),
    )
}

fn toggle_shell(host: &mut dyn SubagentsHost, session: &str, shell_id: &str, tx: &mut Tx) {
    tx.instant();
    crate::shells::toggle_reply_shell(host, session, shell_id);
}

fn build_shell_item<H: SubagentsHost + 'static>(
    host: &H,
    p: &Pal,
    session_id: &str,
    sh: &crate::Shell,
    now: i64,
    expanded: bool,
) -> El {
    let lead = crate::marks::lead(p, crate::activity::Kind::Shell, Some(p.info));
    let ms = (sh.started > 0).then(|| (now - sh.started).max(0));
    let label_text = shells_view::one_line(&sh.command);
    let chevron = icon(if expanded { &ic::CHEVRON_DOWN } else { &ic::CHEVRON_RIGHT }, 12.0)
        .key("chevron")
        .mirror_in_rtl()
        .color(p.icon_muted)
        .group_color(p.icon);
    let sess = session_id.to_owned();
    let shell_id = sh.id.clone();
    let trigger = row()
        .key(format!("sub-shell-{}", sh.id))
        .role("button")
        .expanded(expanded)
        .label(label_text.clone())
        .w_full()
        .h(24.0)
        .px(6.0)
        .gap(6.0)
        .center_y()
        .radius(4.0)
        .cursor(rune::Cursor::Pointer)
        .focus_inset(p)
        .hover(p.row_active)
        .press(p.pressed)
        .hover_group_focus()
        .hover_motion(INSTANT, INSTANT)
        .on_press(move |s: &mut H, tx: &mut Tx| toggle_shell(s, &sess, &shell_id, tx))
        .child(lead)
        .child(
            text(label_text)
                .key("label")
                .dir(rune::Direction::Ltr)
                .font(BAR)
                .color(if expanded { p.text } else { p.muted })
                .group_color(p.text)
                .truncate_fade()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
        .children(ms.map(|ms| run_time(format!("sub-shell-time-{}", sh.id), ms, crate::ELAPSED, p.faint)))
        .child(chevron);
    col()
        .key(format!("sub-shell-item-{}", sh.id))
        .w_full()
        .child(trigger)
        .children(expanded.then(|| build_shell_console(host, p, sh)))
}

fn build_shell_console<H: SubagentsHost + 'static>(host: &H, p: &Pal, sh: &crate::Shell) -> El {
    let cmd_text = text(sh.command.clone())
        .key("command")
        .dir(rune::Direction::Ltr)
        .font(shells_view::COMMAND)
        .color(p.text)
        .wrap_anywhere()
        .w_full();
    let cmd_viewport = col().w_full().max_h(DOCK_CMD_MAX_H).min_h(0.0).instant_changes();
    let cmd_scroll = session_view::scroller::scroller(format!("sub-shell-cmd-scroll-{}", sh.id))
        .build::<H>(p, cmd_viewport, cmd_text);
    let stop_btn = build_dock_stop_button::<H>(host, p, &sh.id);
    let header = row()
        .key(format!("sub-shell-cmd-{}", sh.id))
        .w_full()
        .px(10.0)
        .py(6.0)
        .gap(8.0)
        .items_start()
        .child(col().grow(1.0).shrink().min_w(0.0).child(cmd_scroll))
        .child(stop_btn);
    let rule = el()
        .key("rule")
        .w_full()
        .h(session_view::scroller::border_width(0.5))
        .fill(p.border_muted);
    let body = match host
        .shells()
        .follow
        .output(&sh.id)
        .and_then(|raw| shells_view::clean_tail(raw, DOCK_TAIL_LINES))
    {
        Some(tail) => text(tail)
            .key("tail")
            .dir(rune::Direction::Ltr)
            .font(shells_view::COMMAND)
            .color(p.muted)
            .wrap_anywhere()
            .w_full(),
        None => text("Waiting for output\u{2026}").key("empty").font(UI).color(p.faint),
    };
    let output_box = col().w_full().max_h(DOCK_OUTPUT_MAX_H).min_h(0.0).instant_changes();
    let output_inner = col().w_full().px(10.0).child(body);
    let output_scroll = session_view::scroller::scroller(format!("sub-shell-output-{}", sh.id))
        .stick_bottom()
        .build::<H>(p, output_box, output_inner);
    let console_card = col()
        .w_full()
        .radius(6.0)
        .fill(p.bg_base)
        .border(0.5, p.border_muted)
        .border_layout()
        .child(header)
        .child(rule)
        .child(col().key(format!("sub-shell-output-wrap-{}", sh.id)).w_full().py(6.0).child(output_scroll));
    col()
        .key(format!("sub-shell-console-{}", sh.id))
        .w_full()
        .px(6.0)
        .pt(2.0)
        .pb(4.0)
        .child(console_card)
}

fn build_dock_stop_button<H: SubagentsHost + 'static>(host: &H, p: &Pal, id: &str) -> El {
    let stopping = shells_view::is_stopping(host, id);
    let words = if stopping {
        opencode_i18n::t!("session.activity.shell.stopping")
    } else {
        opencode_i18n::t!("session.activity.shell.stop")
    };
    let tip = opencode_i18n::t!("session.running.stop.shell");
    let base = row()
        .key(format!("sub-shell-stop-{id}"))
        .role("button")
        .label(words)
        .help(tip)
        .h(20.0)
        .px(6.0)
        .gap(4.0)
        .center_y()
        .radius(4.0);
    if stopping {
        return base
            .fill(p.hover)
            .disabled(true)
            .busy(true)
            .child(rune_kit::Loader::new().size(12.0).build(&kit(p)))
            .child(text(words).font(shells_view::STOP).color(p.muted).single_line());
    }
    let stop_id = id.to_owned();
    base.fill(p.danger.alpha(0.12))
        .focus_default(p)
        .hover(p.danger.alpha(0.20))
        .press(p.pressed)
        .hover_motion(INSTANT, INSTANT)
        .child(text(words).font(shells_view::STOP).color(p.danger).single_line())
        .on_press(move |s: &mut H, tx: &mut Tx| shells_view::request_stop(s, stop_id.clone(), crate::activity::Kind::Shell, tx))
}

fn back_to_parent(host: &mut dyn SubagentsHost, tx: &mut Tx) {
    tx.instant();
    let _ = open_parent(host, tx);
}

fn build_back_shell(p: &Pal, show_esc: bool) -> El {
    row()
        .key("back")
        .role("button")
        .label_static(opencode_i18n::t!("session.child.backToParent"))
        .h(24.0)
        .px(6.0)
        .gap(6.0)
        .center_y()
        .radius(4.0)
        .focus_default(p)
        .hover(p.hover)
        .press(p.pressed)
        .hover_motion(INSTANT, INSTANT)
        .child(text(opencode_i18n::t!("session.child.backToParent")).font(BACK).color(p.faint))
        // The key shows only in a window at least 640 wide (`hidden sm:block`, `subagent-bar.tsx:110`).
        .children(show_esc.then(|| session_view::keycap::cap(p, opencode_i18n::t!("common.key.esc"), session_view::keycap::Size::Sm, session_view::keycap::Tone::Row).key("esc")))
}

fn model_view(p: &Pal, m: SubagentModel) -> (El, f32) {
    let mut span = row().key("subagent-model").shrink().min_w(0.0).center_y();
    let mut min_w = 0.0f32;
    if let Some(prov) = m.provider.filter(|s| !s.trim().is_empty()) {
        min_w += bar_w(&prov) + 3.25 + bar_w("/") + 3.16;
        span = span
            .child(text(prov).key("provider").font(BAR).color(p.faint).single_line())
            // `Slash gap={4}` (`subagent-bar.tsx:89`): 4 px each side less glyph side bearings.
            .child(text("/").key("slash").font(BAR).color(p.icon_faint).ml(3.25).mr(3.16));
    }
    let model_min = bar_w(&m.name).min(MODEL_MIN_W);
    min_w += model_min;
    span = span.child(text(m.name).key("model").font(BAR).color(p.faint).truncate().shrink().min_w(model_min));
    // Like message metadata: variant follows the name, dimmer, with no separator (`subagent-bar.tsx:96-101`).
    if let Some(var) = m.variant.filter(|v| !v.trim().is_empty() && v != "default") {
        let label = model::effort_label(&var);
        min_w += 4.0 + bar_w(&label);
        span = span.child(text(label).key("variant").font(BAR).color(p.faint).opacity(0.66).ml(4.0).single_line());
    }
    (span, min_w)
}

fn build_status_line(host: &dyn SubagentsHost, p: &Pal, id: &str, back: El) -> Option<El> {
    let info = host.session_info(id).filter(|i| i.parent.is_some())?;
    let running = subtree_running(host, id);
    // A clean run stays as quiet as the rest of the bar; a failed one is red and an interrupted
    // one amber, its mark and word both, as the timeline marks them.
    let quiet = (p.faint, p.icon_faint);
    let (glyph, status, (tone, icon_tone)) = if running {
        (None, Some(opencode_i18n::t!("session.child.status.running")), quiet)
    } else {
        match info.outcome_str() {
            Some("succeeded") => (Some(&ic::CHECK), Some(opencode_i18n::t!("session.child.status.succeeded")), quiet),
            // Official `subagent-bar.tsx:53-55` uses `close` for both failed and interrupted runs.
            Some("failed") => (Some(&ic::OUTLINE_XMARK), Some(opencode_i18n::t!("session.child.status.failed")), (p.danger, p.danger)),
            Some("interrupted") => (Some(&ic::OUTLINE_XMARK), Some(opencode_i18n::t!("session.child.status.interrupted")), (p.warning, p.warning)),
            _ => (None, None, quiet),
        }
    };
    let words = |t: String| text(t).font(BAR).color(p.faint).single_line();
    let mut summary = row().key("summary").grow(1.0).shrink().min_w(0.0).h_full().gap(6.0).center_y();
    let dot_w = bar_w("\u{b7}");
    let mut min_w = 0.0f32;
    let mut count = 0usize;
    let sep = |s: El, n: &mut usize, min_w: &mut f32| -> El {
        let out = if *n > 0 {
            *min_w += 6.0 + dot_w + 6.0;
            s.child(words("\u{b7}".into()).key(format!("dot-{n}")))
        } else {
            s
        };
        *n += 1;
        out
    };
    if let Some(st) = status {
        let ms = run_ms(host, info, running);
        summary = sep(summary, &mut count, &mut min_w).child(text(st.to_owned()).font(BAR).color(tone).single_line().key("status"));
        min_w += bar_w(st);
        summary = sep(summary, &mut count, &mut min_w).child(run_time(format!("bar-time-{id}"), ms, BAR, p.faint));
        min_w += bar_w(&crate::elapsed(ms));
    }
    if let Some(name) = session_view::activity::events::agent_name(Some(&info.agent)) {
        min_w += bar_w(&name);
        summary = sep(summary, &mut count, &mut min_w).child(words(name).key("agent"));
    }
    if let Some(m) = host.subagent_model(id) {
        let (model_el, model_min) = model_view(p, m);
        min_w += model_min;
        summary = sep(summary, &mut count, &mut min_w).child(model_el);
    }
    // Official `packages/app/src/session/composer/subagent-bar.tsx:61` uses `flex min-w-0 flex-1`
    // without `overflow-hidden`, which lets non-shrinking metadata collide with `Main session`
    // in narrow panes. Clip `summary` to its flex box (with a trailing fade only on overflow) so
    // the left metadata never touches the 8 pt gap or the back button.
    let overflow = rune::memo::layout_in_with("subagent-bar", "summary", move |r| min_w > r[2] + 0.5);
    let fits = overflow == Some(false);
    let overflows = overflow == Some(true);
    let summary = if fits {
        summary
    } else {
        summary.clip_fade_x_linear(0.0, if overflows { SUMMARY_FADE } else { 0.0 })
    };
    let mut line = row()
        .key("subagent-bar")
        .w_full()
        .min_w(0.0)
        .max_w(session_view::style::dock_w())
        .h(32.0)
        .pl(12.0)
        .pr(6.0)
        .gap(8.0)
        .center_y()
        .fill(p.bg_base);
    if status.is_some() {
        let mark = el().key("status-icon").size(16.0, 16.0).center();
        line = line.child(match glyph {
            Some(g) => mark.child(icon(g, 14.0).color(icon_tone)),
            None => mark.child(if host.software_decorative_reduced() { activity_ring_static(p, 16.0) } else { activity_ring_sized(p, 16.0) }),
        });
    }
    Some(col().key("subagent-status").w_full().min_w(0.0).center().child(line.child(summary).child(back)))
}
