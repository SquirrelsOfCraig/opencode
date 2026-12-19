//! Live **Subagent Monitor** view: a responsive card grid displaying real-time streaming
//! previews (status, context tokens, elapsed timer, recent tool calls, reasoning snippet, and
//! tail assistant text) across running and recently completed subagents.

pub mod overlay;
mod preview;

use opencode_kit::model::{SessionInfo, ToolStatus, Transcript};
use rune::{Anim, Color, Curve, Easing, El, TextStyle, Transition, Tx, col, el, row, text};
use session_view::focus::FocusExt;
use session_view::palette::{Elevate as _, Pal};
use session_view::style::{INSTANT, UI, activity_ring_sized, activity_ring_static};

use self::preview::{IncomingMessage, StreamPreview, ToolKind, ToolPreview, extract_preview};
use crate::{ELAPSED, SubagentsHost, context, elapsed};

/// Maximum number of subagent sessions automatically hydrated into `App::transcripts` while the
/// monitor window is open (bounded to protect OS memory).
pub const MAX_HYDRATED: usize = 16;

/// Maximum number of cards rendered in the monitor grid.
const MAX_CARDS: usize = 36;
/// Outer padding around the monitor card grid (pt).
const GRID_PAD: f32 = 16.0;
/// Horizontal and vertical spacing between monitor cards (pt).
const GRID_GAP: f32 = 12.0;
/// Duration of the crisp cubic-out slide when cards rearrange across grid cells (s).
const CARD_SLIDE_SECS: f32 = 0.20;
/// Duration of a card's entrance fade (s).
const CARD_ENTER_SECS: f32 = 0.18;
/// Duration of a card's exit fade (s).
const CARD_EXIT_SECS: f32 = 0.14;
/// Corner radius shared between monitor cards and overlay card-highlight glows.
pub(super) const CARD_RADIUS: f32 = 10.0;

const HEADER_TITLE: TextStyle = TextStyle::new(15.0, 600.0).lh(20.0);
const CARD_TITLE: TextStyle = TextStyle::new(13.0, 550.0).lh(18.0);
const BADGE_STYLE: TextStyle = TextStyle::new(11.0, 520.0).lh(16.0);
const BODY_TEXT: TextStyle = TextStyle::new(12.0, 420.0).lh(17.0);
const REASONING_TEXT: TextStyle = TextStyle::new(11.5, 420.0).lh(16.0);
const TOOL_TEXT: TextStyle = session_view::style::TOOL_CODE.lh(16.0);

/// Which subagents are shown in the monitor grid.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MonitorFilter {
    /// Only currently running subagents (or subagents with a running descendant / active flight).
    #[default]
    Active,
    /// Running subagents pinned first, followed by recently completed subagents.
    All,
}

/// Per-window state for the Subagent Monitor (stored in a kernel `Slot`, zero fields on `App`).
#[derive(Clone, Debug, Default)]
pub struct MonitorState {
    /// Root session ID scoping this monitor window (`None` = unscoped fallback).
    pub root_session: Option<String>,
    pub filter: MonitorFilter,
    /// Bounded list of subagent session IDs currently targeted for live transcript hydration.
    pub hydrated: Vec<String>,
    /// Dedicated 1 Hz whole-second clock for elapsed timers in the monitor window.
    pub clock_sec: Option<i64>,
    /// Previous visible card order (bounded by `MAX_CARDS`) used to trigger animated slides on
    /// server-driven rearrangements without animating unrelated ticks.
    pub last_order: Vec<String>,
    /// Live animated overlay state for `send_message` packets and `wait_agent` links.
    pub overlay: overlay::OverlayState,
}

pub(super) fn root_scope(host: &dyn SubagentsHost) -> Option<&str> {
    host.monitor_state()
        .and_then(|m| m.root_session.as_deref())
        .filter(|id| !id.is_empty())
}

pub(super) fn in_scope(host: &dyn SubagentsHost, root: Option<&str>, id: &str) -> bool {
    match root {
        Some(root_id) => id == root_id || crate::descends(host, id, root_id),
        None => true,
    }
}

/// One session entry (main chat or subagent) sorted for display in the monitor grid.
pub(super) struct Entry<'a> {
    pub(super) info: &'a SessionInfo,
    is_main: bool,
    running: bool,
    held: bool,
    pin_rank: Option<usize>,
    started: i64,
    sort_ms: i64,
}

/// Selects up to `MAX_HYDRATED` subagent IDs to hydrate into `App::transcripts` while the monitor
/// window is open: all running subagents first, then most recently updated subagents.
pub fn select_hydration_targets(host: &dyn SubagentsHost, filter: MonitorFilter) -> Vec<String> {
    let entries = collect_entries(host, filter);
    entries
        .into_iter()
        .take(MAX_HYDRATED)
        .map(|e| e.info.id.to_string())
        .collect()
}

/// Returns visible card session IDs in exact display order (matches [`view`]).
pub fn visible_order(host: &dyn SubagentsHost, filter: MonitorFilter) -> Vec<String> {
    collect_entries(host, MonitorFilter::All)
        .into_iter()
        .filter(|e| filter == MonitorFilter::All || e.is_main || e.running || e.held)
        .map(|e| e.info.id.to_string())
        .collect()
}

/// Whether any session shown in the monitor is currently running (drives the 1 Hz elapsed clock).
pub fn any_running(host: &dyn SubagentsHost) -> bool {
    let root = root_scope(host);
    host.sessions().iter().any(|s| {
        s.archived().is_none()
            && in_scope(host, root, &s.id)
            && (is_active(host, &s.id)
                || (Some(s.id.as_str()) != root && s.parent.is_some() && is_running(host, &s.id)))
    })
}

fn is_running(host: &dyn SubagentsHost, id: &str) -> bool {
    host.running_sessions().contains(id) || crate::subtree_running(host, id)
}

/// True when `id` has running background work (scripts, shells, media) or is paused waiting on a
/// permission, question, active retry, or `wait_agent` call even while its own LLM turn is idle.
fn is_waiting(host: &dyn SubagentsHost, id: &str) -> bool {
    if host.subagent_waiting(id)
        || is_retrying(host, id)
        || !crate::jobs::scripts(host, id).is_empty()
        || !crate::jobs::media(host, id).is_empty()
        || !crate::shells::running_for(host, id).is_empty()
    {
        return true;
    }
    host.monitor_transcript(id).is_some_and(|t| {
        t.messages.iter().rev().take(4).any(|m| {
            let opencode_kit::model::Message::Assistant(a) = m else { return false };
            a.parts.iter().any(|p| {
                matches!(
                    p,
                    opencode_kit::model::Part::Tool(tool)
                        if tool.name.as_str() == "wait_agent"
                            && matches!(tool.status, ToolStatus::Pending | ToolStatus::Running)
                )
            })
        })
    })
}

/// True when `id` carries a live failure/retry mark (`session.retry.scheduled` or
/// `session.step.failed`) and has not terminally ended (`outcome == "failed"` or `idle >= busy`).
fn is_retrying(host: &dyn SubagentsHost, id: &str) -> bool {
    if !host.subagent_failed(id) {
        return false;
    }
    !host.session_info(id).is_some_and(|info| {
        info.outcome_str() == Some("failed")
            || info
                .idle
                .get()
                .is_some_and(|idle| info.busy.get().is_none_or(|busy| idle >= busy))
    })
}

fn is_active(host: &dyn SubagentsHost, id: &str) -> bool {
    host.running_sessions().contains(id) || is_waiting(host, id)
}

pub(super) fn collect_entries<'a>(host: &'a dyn SubagentsHost, filter: MonitorFilter) -> Vec<Entry<'a>> {
    let all = host.monitor_sessions();
    let overlay = host.monitor_state().map(|m| &m.overlay);
    let root = root_scope(host);
    let mut entries: Vec<Entry<'a>> = all
        .iter()
        .filter(|s| {
            if s.archived().is_some() {
                return false;
            }
            match root {
                Some(root_id) => s.id.as_str() != root_id && crate::descends(host, &s.id, root_id),
                None => s.parent.is_some(),
            }
        })
        .filter_map(|info| {
            let running = is_running(host, &info.id) || is_waiting(host, &info.id);
            let held = overlay.is_some_and(|o| o.involves(&info.id));
            if filter == MonitorFilter::Active && !running && !held {
                return None;
            }
            let pin_rank = overlay.and_then(|o| o.pin_rank(&info.id));
            let started = host.run_started(&info.id, None);
            let sort_ms = if running || held {
                started.max(info.updated).max(info.created)
            } else {
                info.updated.max(info.created)
            };
            Some(Entry { info, is_main: false, running, held, pin_rank, started, sort_ms })
        })
        .collect();

    // Include the scoped root session (always pinned as `Main`), or when unscoped, any active
    // root / most recently active root.
    if let Some(root_id) = root {
        if let Some(info) = all.iter().find(|s| s.id.as_str() == root_id && s.archived().is_none()) {
            let self_running = is_active(host, &info.id);
            let held = overlay.is_some_and(|o| o.involves(&info.id));
            let pin_rank = overlay.and_then(|o| o.pin_rank(&info.id));
            let started = host.run_started(&info.id, None);
            let sort_ms = if self_running || held {
                started.max(info.updated).max(info.created)
            } else {
                info.updated.max(info.created)
            };
            entries.push(Entry {
                info,
                is_main: true,
                running: self_running,
                held,
                pin_rank,
                started,
                sort_ms,
            });
        }
    } else {
        let mut added_main = false;
        for info in all.iter().filter(|s| s.parent.is_none() && s.archived().is_none()) {
            let self_running = is_active(host, &info.id);
            let subtree_active = crate::subtree_running(host, &info.id);
            let held = overlay.is_some_and(|o| o.involves(&info.id));
            if self_running || subtree_active || held {
                let pin_rank = overlay.and_then(|o| o.pin_rank(&info.id));
                let started = host.run_started(&info.id, None);
                let sort_ms = started.max(info.updated).max(info.created);
                entries.push(Entry {
                    info,
                    is_main: true,
                    running: self_running,
                    held,
                    pin_rank,
                    started,
                    sort_ms,
                });
                added_main = true;
            }
        }
        if !added_main
            && let Some(info) = all
                .iter()
                .filter(|s| s.parent.is_none() && s.archived().is_none())
                .max_by_key(|s| s.updated.max(s.created))
        {
            let held = overlay.is_some_and(|o| o.involves(&info.id));
            let pin_rank = overlay.and_then(|o| o.pin_rank(&info.id));
            let started = host.run_started(&info.id, None);
            let sort_ms = if held {
                started.max(info.updated).max(info.created)
            } else {
                info.updated.max(info.created)
            };
            entries.push(Entry {
                info,
                is_main: true,
                running: false,
                held,
                pin_rank,
                started,
                sort_ms,
            });
        }
    }

    // Main chat(s) pinned first; while flights are active, preserve locked slot order so cards
    // stay put mid-flight; otherwise sort running/held cards oldest-created first (so parents stay
    // before newly spawned children and cards never jump as `updated` ticks), and completed cards
    // newest-activity first.
    entries.sort_unstable_by(|a, b| {
        b.is_main
            .cmp(&a.is_main)
            .then_with(|| match (a.pin_rank, b.pin_rank) {
                (Some(pa), Some(pb)) => pa.cmp(&pb),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => {
                    let a_active = a.running || a.held;
                    let b_active = b.running || b.held;
                    b_active
                        .cmp(&a_active)
                        .then_with(|| {
                            if a_active {
                                a.info.created.cmp(&b.info.created)
                            } else {
                                b.sort_ms.cmp(&a.sort_ms)
                            }
                        })
                        .then_with(|| a.info.id.as_str().cmp(b.info.id.as_str()))
                }
            })
    });
    // Never drop `held` or `is_main` cards when enforcing MAX_CARDS.
    if entries.len() > MAX_CARDS {
        let must_keep = entries.iter().filter(|e| e.is_main || e.held).count();
        let mut extra_budget = MAX_CARDS.saturating_sub(must_keep);
        entries.retain(|e| {
            if e.is_main || e.held {
                return true;
            }
            if extra_budget > 0 {
                extra_budget -= 1;
                return true;
            }
            false
        });
    }
    entries
}

/// Renders the full Subagent Monitor surface (header bar + responsive scrollable card grid).
pub fn view<H: SubagentsHost + 'static>(host: &H, p: &Pal, width: f32) -> El {
    let filter = host.monitor_state().map_or(MonitorFilter::Active, |m| m.filter);
    let all_entries = collect_entries(host, MonitorFilter::All);
    let total_count = all_entries.len();
    let running_count = all_entries.iter().filter(|e| e.running).count();
    let mut active_ctx = CtxTotal::default();
    let mut all_ctx = CtxTotal::default();
    for entry in &all_entries {
        let transcript = host.monitor_transcript(entry.info.id.as_str());
        let (ctx, max) = entry_ctx_pair(host, entry.info, transcript);
        all_ctx.add(ctx, max);
        if entry.is_main || entry.running || entry.held {
            active_ctx.add(ctx, max);
        }
    }
    let visible: Vec<Entry<'_>> = match filter {
        MonitorFilter::All => all_entries,
        MonitorFilter::Active => all_entries
            .into_iter()
            .filter(|e| e.is_main || e.running || e.held)
            .collect(),
    };

    let header = build_header::<H>(p, filter, running_count, total_count, active_ctx, all_ctx);
    let body = if visible.is_empty() {
        build_empty_state::<H>(p, filter, total_count)
    } else {
        let cols = grid_columns(width);
        let clock_ms = host
            .monitor_state()
            .and_then(|m| m.clock_sec)
            .map_or_else(|| host.now_ms(), |sec| sec * 1000);
        let grid = build_card_grid::<H>(host, p, &visible, cols, width, clock_ms);
        session_view::scroller::scroller("subagent-monitor-scroll")
            .build::<H>(
                p,
                col()
                    .w_full()
                    .grow(1.0)
                    .shrink()
                    .min_h(0.0)
                    .scroll_edge_fade(12.0),
                grid,
            )
    };

    col()
        .key("subagent-monitor-root")
        .w_full()
        .h_full()
        .child(header)
        .child(el().key("monitor-divider").w_full().h(1.0).fill(p.border_muted))
        .child(body)
}

fn grid_columns(width: f32) -> usize {
    if width >= 1060.0 {
        3
    } else if width >= 660.0 {
        2
    } else {
        1
    }
}

fn build_header<H: SubagentsHost + 'static>(
    p: &Pal,
    filter: MonitorFilter,
    running_count: usize,
    total_count: usize,
    active_ctx: CtxTotal,
    all_ctx: CtxTotal,
) -> El {
    let summary = if running_count > 0 {
        format!("{running_count} running \u{00b7} {total_count} total")
    } else if total_count > 0 {
        format!("{total_count} total")
    } else {
        "Idle".to_owned()
    };
    let dot_color = if running_count > 0 { p.success } else { p.faint };
    let ctx_pill = build_ctx_pill(p, filter, active_ctx, all_ctx);

    let left = row()
        .key("monitor-header-left")
        .gap(10.0)
        .flex_wrap()
        .center_y()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .child(text("Subagent Monitor").key("title").font(HEADER_TITLE).color(p.text).single_line())
        .child(
            row()
                .key("monitor-count-pill")
                .h(22.0)
                .px(8.0)
                .gap(6.0)
                .center_y()
                .radius(11.0)
                .fill(p.layer1)
                .border(0.5, p.border_muted)
                .child(status_dot(dot_color, 6.0))
                .child(text(summary).key("summary").font(ELAPSED).color(p.muted).single_line()),
        )
        .children(ctx_pill);

    let toggle = row()
        .key("monitor-filter-toggle")
        .padding(2.0)
        .gap(2.0)
        .center_y()
        .radius(7.0)
        .fill(p.layer1)
        .border(0.5, p.border_muted)
        .child(filter_button::<H>(
            p,
            "filter-active",
            format!("Active ({running_count})"),
            filter == MonitorFilter::Active,
            MonitorFilter::Active,
        ))
        .child(filter_button::<H>(
            p,
            "filter-all",
            format!("All ({total_count})"),
            filter == MonitorFilter::All,
            MonitorFilter::All,
        ));

    row()
        .key("monitor-header")
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(12.0)
        .center_y()
        .child(left)
        .child(toggle)
}

fn filter_button<H: SubagentsHost + 'static>(
    p: &Pal,
    key: &'static str,
    label: String,
    active: bool,
    target: MonitorFilter,
) -> El {
    let mut btn = row()
        .key(key)
        .role("button")
        .label(label.clone())
        .h(24.0)
        .px(10.0)
        .center()
        .radius(5.0)
        .focus_default(p)
        .hover_motion(INSTANT, INSTANT)
        .child(
            text(label)
                .font(BADGE_STYLE)
                .color(if active { p.text } else { p.muted })
                .single_line(),
        )
        .on_press(move |s: &mut H, tx: &mut Tx| {
            if s.reduced_motion() || s.software_decorative_reduced() {
                tx.instant();
            } else {
                tx.animated();
            }
            if let Some(m) = s.monitor_state_mut()
                && m.filter != target
            {
                m.filter = target;
            }
        });
    btn = if active {
        btn.fill(p.layer2).border(0.5, p.border)
    } else {
        btn.hover(p.hover).press(p.pressed)
    };
    btn
}

fn build_empty_state<H: SubagentsHost + 'static>(p: &Pal, filter: MonitorFilter, total_count: usize) -> El {
    let (heading, sub) = if filter == MonitorFilter::Active && total_count > 0 {
        (
            "No active subagents right now",
            "Switch to All to inspect recently completed subagent streams.",
        )
    } else {
        (
            "No subagents running yet",
            "Subagents spawned by your sessions will stream live here side-by-side.",
        )
    };
    let mut box_el = col()
        .key("monitor-empty")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .center()
        .gap(8.0)
        .padding(24.0)
        .child(text(heading).font(HEADER_TITLE).color(p.muted))
        .child(text(sub).font(UI).color(p.faint));
    if filter == MonitorFilter::Active && total_count > 0 {
        box_el = box_el.child(
            row()
                .key("monitor-show-all")
                .role("button")
                .label(format!("Show all {total_count}"))
                .mt(4.0)
                .h(28.0)
                .px(12.0)
                .center()
                .radius(6.0)
                .fill(p.layer1)
                .border(0.5, p.border)
                .hover(p.hover)
                .press(p.pressed)
                .focus_default(p)
                .hover_motion(INSTANT, INSTANT)
                .child(text(format!("Show all {total_count}")).font(UI).color(p.text).single_line())
                .on_press(|s: &mut H, tx: &mut Tx| {
                    if s.reduced_motion() || s.software_decorative_reduced() {
                        tx.instant();
                    } else {
                        tx.animated();
                    }
                    if let Some(m) = s.monitor_state_mut() {
                        m.filter = MonitorFilter::All;
                    }
                }),
        );
    }
    box_el
}

fn card_slide_anim(reduced: bool) -> Anim {
    if reduced {
        Anim::INSTANT
    } else {
        Curve::tween(CARD_SLIDE_SECS, Easing::cubic(0.22, 1.0, 0.36, 1.0)).into()
    }
}

fn build_card_grid<H: SubagentsHost + 'static>(
    host: &H,
    p: &Pal,
    entries: &[Entry<'_>],
    cols: usize,
    fallback_width: f32,
    clock_ms: i64,
) -> El {
    // Keep all cards as direct children of one wrapping flex row so cross-row moves retain the
    // same element identity (`monitor-grid/monitor-card-{id}`) and slide smoothly along X and Y.
    let grid_w = rune::memo::layout_size(overlay::MONITOR_GRID_KEY)
        .filter(|&[w, _]| w > 0.0)
        .map_or(fallback_width, |[w, _]| w);
    let inner_w = (grid_w - GRID_PAD * 2.0).max(0.0);
    let col_count = cols.max(1);
    let card_w = ((inner_w - GRID_GAP * ((col_count - 1) as f32)) / col_count as f32 - 0.01).max(0.0);
    let reduced = host.reduced_motion() || host.software_decorative_reduced();
    let slide_anim = card_slide_anim(reduced);

    let mut grid = row()
        .key(overlay::MONITOR_GRID_KEY)
        .w_full()
        .flex_wrap()
        .items_stretch()
        .padding(GRID_PAD)
        .gap(GRID_GAP);
    if host
        .monitor_state()
        .is_some_and(|m| m.overlay.needs_layout_key(overlay::MONITOR_GRID_KEY))
    {
        grid = grid.on_layout_tx(|s: &mut H, rect, tx| {
            overlay::note_element_layout(s, overlay::MONITOR_GRID_KEY, rect, tx);
        });
    }
    for entry in entries {
        grid = grid.child(build_card::<H>(host, p, entry, card_w, slide_anim, reduced, clock_ms));
    }
    grid.children(overlay::build_overlay(host, p))
}

fn build_card<H: SubagentsHost + 'static>(
    host: &H,
    p: &Pal,
    entry: &Entry<'_>,
    card_w: f32,
    slide_anim: Anim,
    reduced: bool,
    clock_ms: i64,
) -> El {
    let id = entry.info.id.as_str();
    let transcript = host.monitor_transcript(id);
    let preview = transcript.map(|t| extract_preview(host, t));
    let (badge_label, badge_color) = status_badge(host, p, entry, preview.as_ref());
    let ctx_label = subagent_ctx_label(host, entry.info, transcript);
    let elapsed_label = format_elapsed(entry, clock_ms);
    let effort_label = host
        .subagent_model(id)
        .and_then(|m| m.variant)
        .map(|v| opencode_kit::model::capitalize(&v));
    let agent_name = if entry.is_main {
        Some("Main".to_owned())
    } else {
        session_view::activity::events::agent_name(Some(entry.info.agent.as_ref()))
    };
    let title = if entry.info.title.trim().is_empty() {
        if entry.is_main { "Main session" } else { "Subagent" }
    } else {
        entry.info.title.as_ref()
    };

    let sw_quiet = host.software_decorative_reduced();
    let waiting_on_agent = preview.as_ref().is_some_and(|pr| pr.waiting_on.is_some());
    let waiting_bg = !host.running_sessions().contains(id) && is_waiting(host, id);
    let status_indicator = if entry.running
        && !host.subagent_failed(id)
        && !host.subagent_waiting(id)
        && !waiting_on_agent
        && !waiting_bg
    {
        if sw_quiet {
            activity_ring_static(p, 12.0)
        } else {
            activity_ring_sized(p, 12.0)
        }
    } else {
        status_dot(badge_color, 7.0)
    };

    let status_pill = row()
        .key("status-pill")
        .h(20.0)
        .px(6.0)
        .gap(5.0)
        .center_y()
        .radius(10.0)
        .fill(badge_color.alpha(0.14))
        .child(status_indicator)
        .child(text(badge_label).font(BADGE_STYLE).color(badge_color).single_line());

    let mut meta_row = row().key("meta").gap(8.0).center_y();
    if let Some(ctx) = ctx_label {
        meta_row = meta_row.child(text(ctx).key("ctx").font(ELAPSED).color(p.faint).single_line());
    }
    if let Some(time) = elapsed_label {
        meta_row = meta_row.child(text(time).key("elapsed").font(ELAPSED).color(p.muted).single_line());
    }

    let top_row = row()
        .key("card-top")
        .w_full()
        .gap(8.0)
        .center_y()
        .child(status_pill)
        .children(agent_name.map(|name| session_view::popover::badge(p, &name).key("agent")))
        .children(effort_label.map(|eff| session_view::popover::badge(p, &eff).key("effort")))
        .child(el().grow(1.0).shrink().min_w(0.0))
        .child(meta_row);

    let title_row = text(title.to_owned())
        .key("card-title")
        .dir(rune::Direction::Auto)
        .font(CARD_TITLE)
        .color(p.text)
        .truncate()
        .w_full();

    let header = col()
        .key("card-header")
        .w_full()
        .gap(6.0)
        .child(top_row)
        .child(title_row);

    let body = build_card_body(p, preview.as_ref(), entry.running);

    let open_id = id.to_owned();
    let card_border = if entry.running { p.border } else { p.border_muted };

    let mut card = col()
        .key(format!("monitor-card-{id}"))
        .role("button")
        .label(format!("{title} ({badge_label})"))
        .w(card_w)
        .min_w(0.0)
        .padding(12.0)
        .gap(10.0)
        .radius(CARD_RADIUS)
        .fill(p.layer1)
        .border(0.5, card_border)
        .elevate(p.raised)
        .hover(p.row_active)
        .press(p.pressed)
        .focus_default(p)
        .hover_motion(INSTANT, INSTANT)
        .frame_motion(slide_anim)
        .child(header)
        .child(body)
        .on_press(move |s: &mut H, tx: &mut Tx| {
            tx.instant();
            s.open_monitored_subagent(&open_id, tx);
        });
    if reduced {
        card = card.transition(Transition::none());
    } else {
        card = card
            .transition(Transition::opacity())
            .transition_motion(
                Curve::tween(CARD_ENTER_SECS, Easing::EASE_OUT),
                Curve::tween(CARD_EXIT_SECS, Easing::EASE_IN),
            );
    }
    if host
        .monitor_state()
        .is_some_and(|m| m.overlay.needs_layout_key(id))
    {
        let layout_id = id.to_owned();
        card = card.on_layout_tx(move |s: &mut H, rect, tx| {
            overlay::note_element_layout(s, &layout_id, rect, tx);
        });
    }
    card
}

fn build_card_body(p: &Pal, preview: Option<&StreamPreview>, running: bool) -> El {
    let mut well = col()
        .key("card-body")
        .w_full()
        .h(176.0)
        .padding(10.0)
        .gap(6.0)
        .radius(6.0)
        .fill(p.bg_base)
        .border(0.5, p.border_muted)
        .clip_soft(0.0);

    let Some(prev) = preview else {
        return well.child(
            col()
                .w_full()
                .grow(1.0)
                .center()
                .child(text("Loading stream\u{2026}").font(UI).color(p.faint)),
        );
    };

    let has_content = prev.waiting_on.is_some()
        || prev.incoming_message.is_some()
        || !prev.tools.is_empty()
        || prev.reasoning.is_some()
        || prev.text.is_some();
    if !has_content {
        let msg = if running {
            "Waiting for output\u{2026}"
        } else if prev.has_messages {
            "Completed with no text output"
        } else {
            "No messages yet"
        };
        return well.child(
            col()
                .w_full()
                .grow(1.0)
                .center()
                .child(text(msg).font(UI).color(p.faint)),
        );
    }

    if let Some(target) = &prev.waiting_on {
        well = well.child(build_waiting_banner(p, target));
    }

    if let Some(msg) = &prev.incoming_message {
        well = well.child(build_incoming_message_row(p, msg));
    }

    if !prev.tools.is_empty() {
        let mut tools_col = col().key("tools").w_full().gap(3.0);
        for (idx, tool) in prev.tools.iter().enumerate() {
            tools_col = tools_col.child(build_tool_row(p, idx, tool));
        }
        well = well.child(tools_col);
    }

    if let Some(reasoning) = &prev.reasoning {
        let accent = if prev.reasoning_active { p.accent } else { p.border };
        well = well.child(
            row()
                .key("reasoning")
                .w_full()
                .gap(6.0)
                .items_stretch()
                .child(el().w(2.0).radius(1.0).fill(accent))
                .child(
                    text(reasoning.clone())
                        .dir(rune::Direction::Auto)
                        .font(REASONING_TEXT)
                        .color(p.muted)
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                ),
        );
    }

    if let Some(reply) = &prev.text {
        well = well.child(
            text(reply.clone())
                .key("reply-tail")
                .dir(rune::Direction::Auto)
                .font(BODY_TEXT)
                .color(p.text)
                .w_full(),
        );
    }

    well
}

fn build_waiting_banner(p: &Pal, target: &str) -> El {
    row()
        .key("waiting-banner")
        .w_full()
        .h(22.0)
        .px(7.0)
        .gap(6.0)
        .center_y()
        .radius(5.0)
        .fill(p.warning.alpha(0.14))
        .border(0.5, p.warning.alpha(0.32))
        .child(status_dot(p.warning, 6.0))
        .child(
            text(format!("Waiting on {target}"))
                .dir(rune::Direction::Auto)
                .font(BADGE_STYLE)
                .color(p.warning)
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
}

fn build_incoming_message_row(p: &Pal, msg: &IncomingMessage) -> El {
    let summary = if msg.body.is_empty() {
        format!("From {}", msg.sender)
    } else {
        format!("From {}: {}", msg.sender, msg.body)
    };
    row()
        .key("incoming-msg")
        .w_full()
        .h(20.0)
        .px(6.0)
        .gap(5.0)
        .center_y()
        .radius(4.0)
        .fill(p.info.alpha(0.10))
        .child(status_dot(p.info, 5.0))
        .child(
            text(summary)
                .dir(rune::Direction::Auto)
                .font(TOOL_TEXT)
                .color(p.text)
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
}

fn build_tool_row(p: &Pal, idx: usize, tool: &ToolPreview) -> El {
    let dot_color = match tool.status {
        ToolStatus::Running => p.accent,
        ToolStatus::Pending => p.faint,
        ToolStatus::Completed => p.success,
        ToolStatus::Error => p.danger,
    };
    match &tool.kind {
        ToolKind::SendMessage { target, message } => {
            let verb = match tool.status {
                ToolStatus::Pending | ToolStatus::Running => "Sending",
                ToolStatus::Completed => "Sent",
                ToolStatus::Error => "Send failed",
            };
            let label = if message.is_empty() {
                format!("{verb} \u{2192} {target}")
            } else {
                format!("{verb} \u{2192} {target}: {message}")
            };
            let (tint, accent) = if tool.status == ToolStatus::Error {
                (p.danger.alpha(0.10), p.danger)
            } else {
                (p.accent.alpha(0.10), p.accent)
            };
            row()
                .key(format!("tool-{idx}"))
                .w_full()
                .h(20.0)
                .px(6.0)
                .gap(5.0)
                .center_y()
                .radius(4.0)
                .fill(tint)
                .child(status_dot(accent, 5.0))
                .child(
                    text(label)
                        .dir(rune::Direction::Auto)
                        .font(TOOL_TEXT)
                        .color(if tool.status == ToolStatus::Error { p.danger } else { p.text })
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                )
        }
        ToolKind::WaitAgent { target } => row()
            .key(format!("tool-{idx}"))
            .w_full()
            .gap(6.0)
            .center_y()
            .child(status_dot(dot_color, 5.0))
            .child(
                text(format!("wait_agent \u{2192} {target}"))
                    .dir(rune::Direction::Auto)
                    .font(TOOL_TEXT)
                    .color(if tool.status == ToolStatus::Error { p.danger } else { p.muted })
                    .truncate()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0),
            ),
        ToolKind::Generic { name, title } => {
            let label = if title.is_empty() {
                name.clone()
            } else {
                format!("{name}: {title}")
            };
            row()
                .key(format!("tool-{idx}"))
                .w_full()
                .gap(6.0)
                .center_y()
                .child(status_dot(dot_color, 5.0))
                .child(
                    text(label)
                        .font(TOOL_TEXT)
                        .color(if tool.status == ToolStatus::Error { p.danger } else { p.muted })
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                )
        }
    }
}

fn status_dot(color: Color, size: f32) -> El {
    el().w(size).h(size).radius(size * 0.5).fill(color)
}

fn status_badge(
    host: &dyn SubagentsHost,
    p: &Pal,
    entry: &Entry<'_>,
    preview: Option<&StreamPreview>,
) -> (&'static str, Color) {
    let id = entry.info.id.as_str();
    if host.subagent_failed(id) {
        return ("Failed", p.danger);
    }
    if host.subagent_waiting(id) {
        return ("Waiting", p.warning);
    }
    if entry.running {
        if let Some(prev) = preview {
            if prev.waiting_on.is_some() {
                return ("Waiting", p.warning);
            }
            if prev.tools.iter().any(|t| t.status == ToolStatus::Running) {
                return ("Tool", p.info);
            }
            if prev.reasoning_active {
                return ("Thinking", p.accent);
            }
        }
        if !host.running_sessions().contains(id) && is_waiting(host, id) {
            return ("Waiting", p.warning);
        }
        if let Some(state) = host.subagent_state(id) {
            return (state, p.accent);
        }
        return ("Running", p.success);
    }
    match entry.info.outcome_str() {
        Some("failed") => ("Failed", p.danger),
        Some("interrupted") => ("Stopped", p.warning),
        _ => ("Done", p.muted),
    }
}

fn build_ctx_pill(
    p: &Pal,
    filter: MonitorFilter,
    active_ctx: CtxTotal,
    all_ctx: CtxTotal,
) -> Option<El> {
    let active_str = active_ctx.format_value();
    let all_str = all_ctx.format_value();
    let mut pill = row()
        .key("monitor-ctx-pill")
        .h(22.0)
        .px(8.0)
        .gap(6.0)
        .center_y()
        .radius(11.0)
        .fill(p.layer1)
        .border(0.5, p.border_muted);
    match (active_str, all_str) {
        (Some(active), Some(all)) if active != all => {
            let active_color = if filter == MonitorFilter::Active { p.text } else { p.muted };
            let all_color = if filter == MonitorFilter::All { p.text } else { p.muted };
            pill = pill
                .child(text("Active").font(ELAPSED).color(p.faint).single_line())
                .child(text(active).key("ctx-active").font(ELAPSED).color(active_color).single_line())
                .child(text("\u{00b7}").font(ELAPSED).color(p.faint).single_line())
                .child(text("All").font(ELAPSED).color(p.faint).single_line())
                .child(text(all).key("ctx-all").font(ELAPSED).color(all_color).single_line());
            Some(pill)
        }
        (Some(same), Some(_)) => {
            Some(pill.child(text(same).key("ctx-total").font(ELAPSED).color(p.muted).single_line()))
        }
        (Some(active), None) => Some(
            pill.child(text("Active").font(ELAPSED).color(p.faint).single_line())
                .child(text(active).key("ctx-active").font(ELAPSED).color(p.text).single_line()),
        ),
        (None, Some(all)) => Some(
            pill.child(text("All").font(ELAPSED).color(p.faint).single_line())
                .child(text(all).key("ctx-all").font(ELAPSED).color(p.muted).single_line()),
        ),
        (None, None) => None,
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct CtxTotal {
    used: u64,
    max: u64,
    has_used: bool,
    has_max: bool,
}

impl CtxTotal {
    fn add(&mut self, ctx: Option<u64>, max: Option<u64>) {
        if let Some(c) = ctx {
            self.used = self.used.saturating_add(c);
            self.has_used = true;
        }
        if let Some(m) = max {
            self.max = self.max.saturating_add(m);
            self.has_max = true;
        }
    }

    fn format_value(self) -> Option<String> {
        match (self.has_used, self.has_max) {
            (true, true) => Some(format!(
                "{}/{} ctx",
                session_view::compaction::compact(self.used),
                session_view::compaction::compact(self.max)
            )),
            (true, false) => Some(format!("{} ctx", session_view::compaction::compact(self.used))),
            (false, true) => Some(format!("0/{} ctx", session_view::compaction::compact(self.max))),
            (false, false) => None,
        }
    }
}

fn entry_ctx_pair(
    host: &dyn SubagentsHost,
    info: &SessionInfo,
    transcript: Option<&Transcript>,
) -> (Option<u64>, Option<u64>) {
    let live_ctx = host.subagent_context(&info.id);
    let ctx = transcript
        .and_then(|t| context::messages_context(&t.messages, info.revert()))
        .or(live_ctx);
    let max_ctx = host.subagent_context_limit(&info.id);
    (ctx, max_ctx)
}

fn subagent_ctx_label(
    host: &dyn SubagentsHost,
    info: &SessionInfo,
    transcript: Option<&Transcript>,
) -> Option<String> {
    let (ctx, max_ctx) = entry_ctx_pair(host, info, transcript);
    let mut total = CtxTotal::default();
    total.add(ctx, max_ctx);
    total.format_value()
}

fn format_elapsed(entry: &Entry<'_>, clock_ms: i64) -> Option<String> {
    if entry.running {
        let ms = (entry.started > 0).then(|| (clock_ms - entry.started).max(0))?;
        return Some(elapsed(ms));
    }
    let start = entry.info.created;
    let end = entry.info.idle.get().unwrap_or(entry.info.updated);
    if start > 0 && end >= start {
        Some(elapsed(end - start))
    } else {
        None
    }
}

/// Compact footer action inside the composer activity popover to open the Subagent Monitor window.
pub(crate) fn popover_footer<H: SubagentsHost + 'static>(host: &H, p: &Pal, session_id: &str) -> Option<El> {
    if !host.can_open_subagent_monitor() {
        return None;
    }
    let root = crate::root_session_id(host, session_id).to_owned();
    let btn = row()
        .key("activity-open-monitor")
        .role("menuitem")
        .label("Monitor all subagents")
        .w_full()
        .h(crate::panel_row())
        .px(6.0)
        .gap(6.0)
        .center_y()
        .radius(crate::ROW_RADIUS)
        .focus_default(p)
        .hover(p.row_active)
        .press(p.pressed)
        .hover_motion(INSTANT, INSTANT)
        .child(rune::icon(&rune_theme_opencode::icons::OUTLINE_EYE, 14.0).color(p.icon_muted))
        .child(text("Monitor all").font(UI).color(p.text).single_line())
        .child(el().grow(1.0).shrink().min_w(0.0))
        .child(text("Open window").font(ELAPSED).color(p.faint).single_line())
        .on_press(move |s: &mut H, tx: &mut Tx| {
            tx.instant();
            crate::shells::set_open(s, false);
            s.open_subagent_monitor(Some(&root), tx);
        });
    Some(
        col()
            .key("activity-monitor-footer")
            .w_full()
            .child(session_view::popover::divider(p, "monitor-rule"))
            .child(el().w_full().padding(crate::PANEL_PAD).child(btn)),
    )
}
