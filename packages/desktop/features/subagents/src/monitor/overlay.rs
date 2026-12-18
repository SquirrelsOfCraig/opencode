//! Animated overlay for the **Subagent Monitor** grid:
//!
//! 1. **Traveling message packets (`send_message`):** when a visible subagent sends a message to
//!    another visible subagent, pulses the sender card (`from_rect`) with a glowing border and
//!    launch ring, glides a multi-layered glowing orb (`info` -> `accent`) with a 14-segment comet
//!    trail along a curved quadratic Bézier arc (~1,450 ms, quadratic ease-out), and lingers
//!    (~1,550 ms, gentle ease-out fade) while pulsing the recipient card (`to_rect`) with double
//!    concentric ripple rings and fading the arc and lingering trail.
//! 2. **Subagent spawn flights (`FlightKind::Spawn`):** when a visible parent spawns a new
//!    subagent, fires the same flight animation in green (`Pal::success` with `Pal::on_fill` hot
//!    center) from parent card to child card.
//! 3. **Active wait links (`wait_agent`):** when a visible subagent has a `Pending` or `Running`
//!    `wait_agent` call targeting another visible subagent, draws a subtle curved connector with
//!    an arrowhead and a slow-moving pulsing dot traveling along the curve (30 fps ambient cap).
//!
//! Driven by an explicit state machine (`OverlayPhase` + `step`) stored in [`super::MonitorState`].
//! When no flights or visible wait links are active, zero animation wakes are scheduled.

use std::collections::VecDeque;
use std::f32::consts::{FRAC_PI_2, PI, TAU};

use opencode_kit::model::{Message, Part, ToolStatus};
use rune::{Color, El, LineCap, Shape, canvas};
use rustc_hash::FxHashSet;
use session_view::palette::Pal;

use super::{MonitorFilter, collect_entries};
use crate::SubagentsHost;

/// Duration of the message packet flight from sender card to recipient card (ms).
const FLIGHT_DURATION_MS: i64 = 1_450;
/// Duration of the arrival/linger phase after the packet reaches the target card (ms).
const ARRIVAL_PULSE_MS: i64 = 1_550;
/// Arrival pulse starts slightly before `t = 1.0` so the impact ripples bloom on contact.
const ARRIVAL_LEAD_MS: i64 = 120;
/// Fraction of the flight during which the sender launch highlight and ring are visible.
const LAUNCH_WINDOW: f32 = 0.35;
/// Recently completed `send_message` calls within this window still trigger on first observation.
const RECENT_SEND_WINDOW_MS: i64 = 2_500;
/// Period of the slow pulsing dot traveling along an active `wait_agent` curve (ms).
const WAIT_PULSE_PERIOD_MS: i64 = 2_200;
/// Frame interval while message packets are actively flying (~60 fps).
const FLIGHT_FRAME_MS: u64 = 16;
/// Frame interval while only ambient wait-link pulses are active (30 fps ambient cap).
const WAIT_FRAME_MS: u64 = 33;
/// Maximum messages walked backward per visible transcript when scanning overlay edges.
const MAX_SCAN_MESSAGES: usize = 24;
/// Maximum seen `send_message` call IDs retained (FIFO eviction with `shrink_to` hysteresis).
const MAX_SEEN_SENDS: usize = 256;
/// Maximum seen spawned subagent IDs retained (FIFO eviction with `shrink_to` hysteresis).
const MAX_SEEN_SPAWNS: usize = 256;
/// Maximum concurrent in-flight message animations.
const MAX_ACTIVE_FLIGHTS: usize = 32;
/// Maximum baseline-scanned session IDs retained.
const MAX_SCANNED_SESSIONS: usize = 128;
/// Maximum session IDs held/pinned in the monitor grid while flights are active.
const MAX_HELD_IDS: usize = 64;

/// Explicit phase of the Subagent Monitor overlay animation state machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OverlayPhase {
    /// No active message flights and no visible wait links: zero animation wakes.
    #[default]
    Idle,
    /// Only ambient `wait_agent` links are visible: 30 fps pulse (or static when reduced motion).
    Waiting { frame_ms: i64 },
    /// One or more `send_message` packets are flying or pulsing on arrival: 60 fps.
    Animating { frame_ms: i64 },
}

/// Visual variant of an animated flight between two visible monitor cards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlightKind {
    /// Inter-agent `send_message` packet (`info` -> `accent`).
    Message,
    /// Newly spawned subagent flight from parent card to child card (`success`).
    Spawn,
}

/// One active animated packet traveling between two visible monitor cards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageFlight {
    pub kind: FlightKind,
    pub call_id: String,
    pub from_id: String,
    pub to_id: String,
    pub started_ms: i64,
    pub duration_ms: i64,
}

/// One active `wait_agent` dependency link between two visible monitor cards.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WaitLink {
    pub from_id: String,
    pub to_id: String,
}

/// Per-window overlay state stored inside [`super::MonitorState`].
#[derive(Clone, Debug, Default)]
pub struct OverlayState {
    pub phase: OverlayPhase,
    pub flights: Vec<MessageFlight>,
    pub wait_links: Vec<WaitLink>,
    /// Bounded set of observed `send_message` call IDs so each triggers at most one flight.
    seen_sends: FxHashSet<String>,
    seen_order: VecDeque<String>,
    /// Bounded set of observed spawned subagent session IDs so each triggers at most one flight.
    seen_spawns: FxHashSet<String>,
    seen_spawn_order: VecDeque<String>,
    /// Whether the initial monitor scan has seeded `seen_spawns` with pre-existing subagents.
    spawn_baseline_done: bool,
    /// Bounded set of session IDs whose transcripts have already been baseline-scanned.
    scanned_sessions: FxHashSet<String>,
    /// Bounded set of session IDs kept in the `Active` grid while any flight is animating, so
    /// unrelated or finishing cards never vanish or collapse the grid mid-flight.
    held_ids: FxHashSet<String>,
    /// Locked grid slot order while flights are active so cards never re-sort mid-flight.
    pinned_order: Vec<String>,
}

impl OverlayState {
    /// True while `id` participates in an active flight or is held in the grid until all
    /// active flights finish.
    pub fn involves(&self, id: &str) -> bool {
        self.flights.iter().any(|f| f.from_id == id || f.to_id == id)
            || self.held_ids.contains(id)
    }

    /// Locked grid slot index for `id` while flights are active, or `None` when idle.
    pub fn pin_rank(&self, id: &str) -> Option<usize> {
        self.pinned_order.iter().position(|pinned| pinned == id)
    }
}

/// Side effects returned by [`step`] for the host poll loop to execute.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OverlayEffects {
    /// Whether visual overlay state changed and requires a redraw.
    pub changed: bool,
    /// Optional delay in milliseconds before the next animation tick.
    pub wake_after_ms: Option<u64>,
}

/// A `send_message` tool call observed in a visible subagent's transcript tail.
struct ObservedSend {
    call_id: String,
    from_id: String,
    to_id: String,
    live_or_recent: bool,
}

/// A subagent session with a visible parent observed in the monitor grid.
struct ObservedSpawn {
    child_id: String,
    parent_id: String,
    recent: bool,
}

/// Grid card metadata captured during [`scan`] to lock initial order when a flight launches.
struct GridCard {
    id: String,
    is_main: bool,
    active: bool,
    recent_idle: bool,
    sort_ms: i64,
    active_sort_ms: i64,
}

/// Snapshot of visible cards and inter-agent edges extracted from the host on a poll tick.
pub struct OverlaySnapshot {
    now_ms: i64,
    reduced_motion: bool,
    filter: MonitorFilter,
    visible_ids: FxHashSet<String>,
    grid_cards: Vec<GridCard>,
    wait_links: Vec<WaitLink>,
    sends: Vec<ObservedSend>,
    spawns: Vec<ObservedSpawn>,
    baseline_seed_spawns: Vec<String>,
    scanned_now: Vec<String>,
}

/// Input event for the overlay animation state machine.
pub enum OverlayEvent {
    Sync(OverlaySnapshot),
}

/// Scans currently visible monitor cards and their hydrated transcripts for active `wait_agent`
/// links and recent/live `send_message` calls.
pub fn scan(
    host: &dyn SubagentsHost,
    filter: MonitorFilter,
    now_ms: i64,
    reduced_motion: bool,
) -> OverlaySnapshot {
    let sessions = host.monitor_sessions();
    let known_ids: FxHashSet<String> = sessions
        .iter()
        .filter(|s| s.archived().is_none())
        .map(|s| s.id.to_string())
        .collect();

    let all_entries = collect_entries(host, MonitorFilter::All);
    let mut visible_ids = FxHashSet::default();
    let mut grid_cards = Vec::with_capacity(all_entries.len());
    let mut scan_sessions = Vec::new();
    let mut scan_ids = FxHashSet::default();

    for e in &all_entries {
        let active = e.is_main || e.running || e.held;
        let show = filter == MonitorFilter::All || active;
        if show {
            visible_ids.insert(e.info.id.to_string());
            if scan_ids.insert(e.info.id.as_str()) {
                scan_sessions.push(e.info);
            }
        }
        let ended_at = e
            .info
            .idle
            .get()
            .unwrap_or_else(|| e.info.updated.max(e.info.created));
        let recent_idle = !e.running
            && ended_at > 0
            && now_ms.saturating_sub(ended_at) <= RECENT_SEND_WINDOW_MS;
        grid_cards.push(GridCard {
            id: e.info.id.to_string(),
            is_main: e.is_main,
            active,
            recent_idle,
            sort_ms: e.sort_ms,
            active_sort_ms: e.started.max(e.info.updated).max(e.info.created),
        });
    }

    // In Active mode, also scan sessions that just went idle within RECENT_SEND_WINDOW_MS so a
    // final `send_message` or spawn right before stopping still triggers a flight and holds the
    // card visible until the animation finishes.
    if filter == MonitorFilter::Active {
        for s in sessions {
            if s.archived().is_some() || scan_ids.contains(s.id.as_str()) {
                continue;
            }
            let ended_at = s
                .idle
                .get()
                .unwrap_or_else(|| s.updated.max(s.created));
            if ended_at > 0 && now_ms.saturating_sub(ended_at) <= RECENT_SEND_WINDOW_MS {
                scan_ids.insert(s.id.as_str());
                scan_sessions.push(s);
            }
        }
    }

    let baseline_seed_spawns = if host
        .monitor_state()
        .is_none_or(|m| !m.overlay.spawn_baseline_done)
    {
        let mut seeds: Vec<(i64, String)> = sessions
            .iter()
            .filter(|s| s.parent.is_some() && s.archived().is_none())
            .filter(|s| s.created <= 0 || now_ms.saturating_sub(s.created) > RECENT_SEND_WINDOW_MS)
            .map(|s| (s.updated.max(s.created), s.id.to_string()))
            .collect();
        if seeds.len() > MAX_SEEN_SPAWNS {
            seeds.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            seeds.drain(..seeds.len() - MAX_SEEN_SPAWNS);
        }
        seeds.into_iter().map(|(_, id)| id).collect()
    } else {
        Vec::new()
    };

    let mut wait_links: Vec<WaitLink> = Vec::new();
    let mut sends: Vec<ObservedSend> = Vec::new();
    let mut spawns: Vec<ObservedSpawn> = Vec::new();
    let mut scanned_now: Vec<String> = Vec::new();

    for info in scan_sessions {
        let from_id = info.id.as_str();
        if let Some(parent_id) = info.parent.as_deref()
            && parent_id != from_id
            && known_ids.contains(parent_id)
            && known_ids.contains(from_id)
        {
            let recent = info.created > 0
                && now_ms.saturating_sub(info.created) <= RECENT_SEND_WINDOW_MS;
            spawns.push(ObservedSpawn {
                child_id: from_id.to_owned(),
                parent_id: parent_id.to_owned(),
                recent,
            });
        }
        let Some(transcript) = host.monitor_transcript(from_id) else {
            continue;
        };
        scanned_now.push(from_id.to_owned());

        for msg in transcript.messages.iter().rev().take(MAX_SCAN_MESSAGES) {
            let Message::Assistant(a) = msg else {
                continue;
            };
            let step_ts = a.completed.get().unwrap_or(a.created);
            for (part_idx, part) in a.parts.iter().enumerate() {
                let Part::Tool(tool) = part else {
                    continue;
                };
                let name = tool.name.as_str();
                if name == "wait_agent" {
                    if !matches!(tool.status, ToolStatus::Pending | ToolStatus::Running) {
                        continue;
                    }
                    let input = tool.payload.input();
                    let Some(to_id) = input["sessionID"]
                        .as_str()
                        .or_else(|| input["recipient"].as_str())
                        .map(str::trim)
                        .filter(|s| {
                            !s.is_empty()
                                && *s != from_id
                                && visible_ids.contains(from_id)
                                && visible_ids.contains(*s)
                        })
                    else {
                        continue;
                    };
                    wait_links.push(WaitLink {
                        from_id: from_id.to_owned(),
                        to_id: to_id.to_owned(),
                    });
                } else if name == "send_message" {
                    if tool.status == ToolStatus::Error {
                        continue;
                    }
                    let input = tool.payload.input();
                    // Match against all known non-archived sessions (not only `visible_ids`) so an
                    // idle recipient immediately launches the flight and surfaces into `Active` on
                    // the very first frame instead of popping in mid-flight when its SSE busy arrives.
                    let Some(to_id) = input["recipient"]
                        .as_str()
                        .or_else(|| input["sessionID"].as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != from_id && known_ids.contains(*s))
                    else {
                        continue;
                    };
                    let call_id = if tool.id.is_empty() {
                        format!("{from_id}:{}:{part_idx}", a.id)
                    } else {
                        tool.id.to_string()
                    };
                    let live_or_recent = matches!(tool.status, ToolStatus::Pending | ToolStatus::Running)
                        || (step_ts > 0 && now_ms.saturating_sub(step_ts) <= RECENT_SEND_WINDOW_MS);
                    sends.push(ObservedSend {
                        call_id,
                        from_id: from_id.to_owned(),
                        to_id: to_id.to_owned(),
                        live_or_recent,
                    });
                }
            }
        }
    }

    wait_links.sort_unstable();
    wait_links.dedup();

    OverlaySnapshot {
        now_ms,
        reduced_motion,
        filter,
        visible_ids,
        grid_cards,
        wait_links,
        sends,
        spawns,
        baseline_seed_spawns,
        scanned_now,
    }
}

/// Fast read-only check before acquiring a mutable `Tracked` borrow on `MONITOR_STATE`.
/// Returns `Some(wake_after_ms)` if no state mutation is needed (with optional remaining sleep
/// until the next 30 fps ambient frame), or `None` when [`step`] must run.
pub fn skip_step(state: &OverlayState, snap: &OverlaySnapshot) -> Option<OverlayEffects> {
    let has_new_send = snap.sends.iter().any(|s| !state.seen_sends.contains(&s.call_id));
    let has_new_spawn = !state.spawn_baseline_done
        || snap.spawns.iter().any(|s| !state.seen_spawns.contains(&s.child_id));
    let has_new_scan = snap.scanned_now.iter().any(|id| !state.scanned_sessions.contains(id));
    let needs_release = state.flights.is_empty()
        && (!state.held_ids.is_empty() || !state.pinned_order.is_empty());
    if has_new_send
        || has_new_spawn
        || has_new_scan
        || needs_release
        || state.wait_links != snap.wait_links
    {
        return None;
    }
    match state.phase {
        OverlayPhase::Idle => {
            if state.flights.is_empty() {
                Some(OverlayEffects::default())
            } else {
                None
            }
        }
        OverlayPhase::Waiting { frame_ms } => {
            if snap.reduced_motion {
                if frame_ms == 0 {
                    Some(OverlayEffects::default())
                } else {
                    None
                }
            } else {
                let elapsed = snap.now_ms.saturating_sub(frame_ms);
                if elapsed < WAIT_FRAME_MS as i64 {
                    let rem = (WAIT_FRAME_MS as i64 - elapsed).clamp(1, WAIT_FRAME_MS as i64) as u64;
                    Some(OverlayEffects { changed: false, wake_after_ms: Some(rem) })
                } else {
                    None
                }
            }
        }
        OverlayPhase::Animating { .. } => None,
    }
}

/// Pure state-machine transition for the monitor overlay.
pub fn step(state: &mut OverlayState, event: OverlayEvent) -> OverlayEffects {
    let OverlayEvent::Sync(snap) = event;
    let now_ms = snap.now_ms;
    let prev_phase = state.phase;
    let prev_flights_len = state.flights.len();
    let prev_held_len = state.held_ids.len();
    let prev_pinned_len = state.pinned_order.len();

    // 1. Prune only flights whose full flight + arrival-pulse span has elapsed. Never drop a
    //    flight early just because an endpoint stopped running or left `visible_ids`.
    state.flights.retain(|f| {
        now_ms < f.started_ms.saturating_add(f.duration_ms).saturating_add(ARRIVAL_PULSE_MS)
    });

    // 2. Record newly observed `send_message` calls and launch flights for live/recent or
    //    newly-emitted calls from already-scanned sessions.
    let mut launched = false;
    for send in snap.sends {
        if state.seen_sends.contains(&send.call_id) {
            continue;
        }
        record_seen(
            &mut state.seen_sends,
            &mut state.seen_order,
            MAX_SEEN_SENDS,
            send.call_id.clone(),
        );
        let already_scanned = state.scanned_sessions.contains(&send.from_id);
        if (send.live_or_recent || already_scanned) && state.flights.len() < MAX_ACTIVE_FLIGHTS {
            state.flights.push(MessageFlight {
                kind: FlightKind::Message,
                call_id: send.call_id,
                from_id: send.from_id,
                to_id: send.to_id,
                started_ms: now_ms,
                duration_ms: FLIGHT_DURATION_MS,
            });
            launched = true;
        }
    }

    // 2b. Seed baseline existing subagents (excluding brand-new `<2.5s` spawns) on first scan,
    //     and launch green spawn flights for newly spawned subagents with known parents.
    if !state.spawn_baseline_done {
        for id in snap.baseline_seed_spawns {
            record_seen(&mut state.seen_spawns, &mut state.seen_spawn_order, MAX_SEEN_SPAWNS, id);
        }
        for spawn in &snap.spawns {
            if !spawn.recent {
                record_seen(
                    &mut state.seen_spawns,
                    &mut state.seen_spawn_order,
                    MAX_SEEN_SPAWNS,
                    spawn.child_id.clone(),
                );
            }
        }
        state.spawn_baseline_done = true;
    }
    for spawn in snap.spawns {
        if state.seen_spawns.contains(&spawn.child_id) {
            continue;
        }
        record_seen(
            &mut state.seen_spawns,
            &mut state.seen_spawn_order,
            MAX_SEEN_SPAWNS,
            spawn.child_id.clone(),
        );
        if state.flights.len() < MAX_ACTIVE_FLIGHTS {
            state.flights.push(MessageFlight {
                kind: FlightKind::Spawn,
                call_id: format!("spawn:{}", spawn.child_id),
                from_id: spawn.parent_id,
                to_id: spawn.child_id,
                started_ms: now_ms,
                duration_ms: FLIGHT_DURATION_MS,
            });
            launched = true;
        }
    }

    // 3. Hold all participating and active-grid cards (plus their slot order) until every flight
    //    is 100% complete, then release cleanly.
    sync_held_and_order(state, snap.filter, &snap.grid_cards);

    // 4. Track baseline-scanned sessions (bounded).
    for id in snap.scanned_now {
        state.scanned_sessions.insert(id);
    }
    if state.scanned_sessions.len() > MAX_SCANNED_SESSIONS {
        let flights = &state.flights;
        let held_ids = &state.held_ids;
        state.scanned_sessions.retain(|id| {
            snap.visible_ids.contains(id)
                || is_flight_endpoint(flights, id)
                || held_ids.contains(id)
        });
        if state.scanned_sessions.capacity() > MAX_SCANNED_SESSIONS * 2 {
            state.scanned_sessions.shrink_to(MAX_SCANNED_SESSIONS);
        }
    }

    // 5. Update active wait links.
    let waits_changed = state.wait_links != snap.wait_links;
    if waits_changed {
        state.wait_links = snap.wait_links;
    }

    // 6. Compute next explicit phase and wake cadence.
    let (next_phase, wake_after_ms) = if !state.flights.is_empty() {
        let interval = if snap.reduced_motion { WAIT_FRAME_MS } else { FLIGHT_FRAME_MS };
        (OverlayPhase::Animating { frame_ms: now_ms }, Some(interval))
    } else if !state.wait_links.is_empty() {
        if snap.reduced_motion {
            (OverlayPhase::Waiting { frame_ms: 0 }, None)
        } else {
            (OverlayPhase::Waiting { frame_ms: now_ms }, Some(WAIT_FRAME_MS))
        }
    } else {
        (OverlayPhase::Idle, None)
    };
    state.phase = next_phase;

    let changed = launched
        || waits_changed
        || state.flights.len() != prev_flights_len
        || state.held_ids.len() != prev_held_len
        || state.pinned_order.len() != prev_pinned_len
        || state.phase != prev_phase;
    OverlayEffects { changed, wake_after_ms }
}

fn sync_held_and_order(state: &mut OverlayState, filter: MonitorFilter, grid_cards: &[GridCard]) {
    if state.flights.is_empty() {
        if !state.held_ids.is_empty() {
            state.held_ids.clear();
            if state.held_ids.capacity() > MAX_HELD_IDS {
                state.held_ids.shrink_to(0);
            }
        }
        if !state.pinned_order.is_empty() {
            state.pinned_order.clear();
            if state.pinned_order.capacity() > MAX_HELD_IDS {
                state.pinned_order.shrink_to(0);
            }
        }
        return;
    }

    for flight in &state.flights {
        insert_held(&mut state.held_ids, &flight.from_id);
        insert_held(&mut state.held_ids, &flight.to_id);
    }
    for card in grid_cards {
        if card.active {
            insert_held(&mut state.held_ids, &card.id);
        }
    }

    if state.pinned_order.is_empty() {
        let mut initial: Vec<&GridCard> = grid_cards
            .iter()
            .filter(|c| {
                filter == MonitorFilter::All
                    || c.active
                    || (c.recent_idle && is_flight_endpoint(&state.flights, &c.id))
            })
            .collect();
        initial.sort_unstable_by(|a, b| {
            let a_active = a.active || (a.recent_idle && is_flight_endpoint(&state.flights, &a.id));
            let b_active = b.active || (b.recent_idle && is_flight_endpoint(&state.flights, &b.id));
            let a_ms = if a_active { a.active_sort_ms } else { a.sort_ms };
            let b_ms = if b_active { b.active_sort_ms } else { b.sort_ms };
            b.is_main
                .cmp(&a.is_main)
                .then_with(|| b_active.cmp(&a_active))
                .then_with(|| b_ms.cmp(&a_ms))
                .then_with(|| a.id.cmp(&b.id))
        });
        for card in initial {
            push_pinned(&mut state.pinned_order, &card.id);
        }
    }

    for flight in &state.flights {
        push_pinned(&mut state.pinned_order, &flight.from_id);
        push_pinned(&mut state.pinned_order, &flight.to_id);
    }
    for card in grid_cards {
        if card.active {
            push_pinned(&mut state.pinned_order, &card.id);
        }
    }
}

fn insert_held(held: &mut FxHashSet<String>, id: &str) {
    if held.len() < MAX_HELD_IDS && !held.contains(id) {
        held.insert(id.to_owned());
    }
}

fn push_pinned(pinned: &mut Vec<String>, id: &str) {
    if pinned.len() < MAX_HELD_IDS && !pinned.iter().any(|existing| existing == id) {
        pinned.push(id.to_owned());
    }
}

fn is_flight_endpoint(flights: &[MessageFlight], id: &str) -> bool {
    flights.iter().any(|f| f.from_id == id || f.to_id == id)
}

fn record_seen(
    set: &mut FxHashSet<String>,
    order: &mut VecDeque<String>,
    limit: usize,
    id: String,
) {
    if !set.insert(id.clone()) {
        return;
    }
    order.push_back(id);
    while order.len() > limit {
        if let Some(evicted) = order.pop_front() {
            set.remove(&evicted);
        }
    }
    if set.capacity() > limit * 2 {
        set.shrink_to(limit);
    }
    if order.capacity() > limit * 2 {
        order.shrink_to(limit);
    }
}

/// Builds the non-interactive (`inert`) vector canvas overlay positioned over `monitor-grid`.
/// Returns `None` when idle or before card layout rectangles are measured.
pub(super) fn build_overlay(host: &dyn SubagentsHost, p: &Pal) -> Option<El> {
    let state = &host.monitor_state()?.overlay;
    if state.phase == OverlayPhase::Idle
        || (state.wait_links.is_empty() && state.flights.is_empty())
    {
        return None;
    }
    let [gx, gy, gw, gh] = rune::memo::window_layout("monitor-grid")?;
    if gw <= 0.0 || gh <= 0.0 {
        return None;
    }

    let reduced_motion = host.software_decorative_reduced();
    let frame_ms = match state.phase {
        OverlayPhase::Idle => return None,
        OverlayPhase::Waiting { frame_ms } | OverlayPhase::Animating { frame_ms } => frame_ms,
    };

    let mut shape = Shape::new();
    let mut painted = false;

    for link in &state.wait_links {
        if let Some((a, b)) = card_pair_local(gx, gy, &link.from_id, &link.to_id) {
            paint_wait_link(&mut shape, p, a, b, frame_ms, reduced_motion);
            painted = true;
        }
    }

    for flight in &state.flights {
        if let Some((a, b)) = card_pair_local(gx, gy, &flight.from_id, &flight.to_id) {
            paint_message_flight(&mut shape, p, a, b, flight, frame_ms);
            painted = true;
        }
    }

    if !painted {
        return None;
    }

    Some(
        canvas(shape)
            .key("monitor-overlay-canvas")
            .absolute(0.0, 0.0)
            .size(gw, gh)
            .paint_order(10)
            .inert()
            .a11y_hidden()
            .transition(rune::Transition::none()),
    )
}

fn card_pair_local(gx: f32, gy: f32, from_id: &str, to_id: &str) -> Option<([f32; 4], [f32; 4])> {
    let a = rune::memo::window_layout(&format!("monitor-card-{from_id}"))?;
    let b = rune::memo::window_layout(&format!("monitor-card-{to_id}"))?;
    if a[2] <= 0.0 || a[3] <= 0.0 || b[2] <= 0.0 || b[3] <= 0.0 {
        return None;
    }
    Some(([a[0] - gx, a[1] - gy, a[2], a[3]], [b[0] - gx, b[1] - gy, b[2], b[3]]))
}

/// Computes quadratic Bézier endpoints `(p0, ctrl, p2)` anchored softly inside Card A and Card B
/// and lifted perpendicular to the directed chord `A -> B` so opposite directions never overlap.
fn arc_between(a: [f32; 4], b: [f32; 4]) -> Option<([f32; 2], [f32; 2], [f32; 2])> {
    let ca = [a[0] + a[2] * 0.5, a[1] + a[3] * 0.42];
    let cb = [b[0] + b[2] * 0.5, b[1] + b[3] * 0.42];
    let dx = cb[0] - ca[0];
    let dy = cb[1] - ca[1];
    let dist = (dx * dx + dy * dy).sqrt();
    if dist < 2.0 {
        return None;
    }

    let ea = rect_edge_point(a, ca, cb);
    let eb = rect_edge_point(b, cb, ca);
    let p0 = lerp_pt(ca, ea, 0.35);
    let p2 = lerp_pt(cb, eb, 0.35);

    let cdx = p2[0] - p0[0];
    let cdy = p2[1] - p0[1];
    let chord = (cdx * cdx + cdy * cdy).sqrt();
    if chord < 2.0 {
        return None;
    }
    let nx = -cdy / chord;
    let ny = cdx / chord;
    let lift = (chord * 0.18).clamp(24.0, 72.0);
    let ctrl = [(p0[0] + p2[0]) * 0.5 + nx * lift, (p0[1] + p2[1]) * 0.5 + ny * lift];
    Some((p0, ctrl, p2))
}

fn rect_edge_point(rect: [f32; 4], origin: [f32; 2], target: [f32; 2]) -> [f32; 2] {
    let dx = target[0] - origin[0];
    let dy = target[1] - origin[1];
    let hw = (rect[2] * 0.5 - 4.0).max(1.0);
    let hh = (rect[3] * 0.5 - 4.0).max(1.0);
    let tx = if dx.abs() > 1e-4 { hw / dx.abs() } else { f32::INFINITY };
    let ty = if dy.abs() > 1e-4 { hh / dy.abs() } else { f32::INFINITY };
    let t = tx.min(ty).min(1.0);
    [origin[0] + dx * t, origin[1] + dy * t]
}

fn paint_wait_link(
    shape: &mut Shape,
    p: &Pal,
    a: [f32; 4],
    b: [f32; 4],
    frame_ms: i64,
    reduced_motion: bool,
) {
    let Some((p0, ctrl, p2)) = arc_between(a, b) else {
        return;
    };
    let pts = sample_quad(p0, ctrl, p2, 0.0, 1.0, 28);

    // Subtle soft glow + crisp semantic warning curve.
    let s = std::mem::take(shape);
    let mut s = s
        .stroke_with(pts.clone(), false, 4.5, LineCap::Round, p.warning.alpha(0.14))
        .stroke_with(pts, false, 1.75, LineCap::Round, p.warning.alpha(0.62))
        .fill(circle_points(p0, 3.0, 12), p.warning.alpha(0.72));

    // Soft arrowhead at target oriented along the arrival tangent (p2 - ctrl).
    let tx = p2[0] - ctrl[0];
    let ty = p2[1] - ctrl[1];
    let tlen = (tx * tx + ty * ty).sqrt();
    if tlen > 1e-3 {
        let ux = tx / tlen;
        let uy = ty / tlen;
        let px = -uy;
        let py = ux;
        let arrow_len = 9.0;
        let arrow_half_w = 4.6;
        let base = [p2[0] - ux * arrow_len, p2[1] - uy * arrow_len];
        let left = [base[0] + px * arrow_half_w, base[1] + py * arrow_half_w];
        let right = [base[0] - px * arrow_half_w, base[1] - py * arrow_half_w];
        s = s.fill(vec![p2, left, right], p.warning.alpha(0.84));
    }

    // Slow-moving pulsing dot traveling along the curve.
    if !reduced_motion {
        let phase = (frame_ms.rem_euclid(WAIT_PULSE_PERIOD_MS) as f32) / (WAIT_PULSE_PERIOD_MS as f32);
        let pos = quad_pt(p0, ctrl, p2, phase);
        let edge_fade = (phase * 5.0).min((1.0 - phase) * 5.0).clamp(0.0, 1.0);
        s = s
            .fill(circle_points(pos, 7.0, 14), p.warning.alpha(0.22 * edge_fade))
            .fill(circle_points(pos, 3.2, 12), p.warning.alpha(0.92 * edge_fade));
    }

    *shape = s;
}

#[derive(Clone, Copy)]
struct FlightPalette {
    start: Color,
    end: Color,
    on_fill: Color,
}

impl FlightPalette {
    fn for_kind(p: &Pal, kind: FlightKind) -> Self {
        match kind {
            FlightKind::Message => Self {
                start: p.info,
                end: p.accent,
                on_fill: p.on_fill,
            },
            FlightKind::Spawn => Self {
                start: p.success,
                end: p.success,
                on_fill: p.on_fill,
            },
        }
    }
}

fn arrival_linger_fade(arrival_t: f32) -> f32 {
    (1.0 - arrival_t.clamp(0.0, 1.0)).powf(1.35)
}

fn paint_message_flight(
    shape: &mut Shape,
    p: &Pal,
    a: [f32; 4],
    b: [f32; 4],
    flight: &MessageFlight,
    frame_ms: i64,
) {
    let Some(arc @ (p0, _, p2)) = arc_between(a, b) else {
        return;
    };
    let colors = FlightPalette::for_kind(p, flight.kind);
    let elapsed = (frame_ms - flight.started_ms).max(0) as f32;
    let duration = (flight.duration_ms.max(1)) as f32;
    let raw_t = (elapsed / duration).clamp(0.0, 1.0);
    // Quadratic ease-out keeps the glide smoothly readable across the full 1.45s flight.
    let inv = 1.0 - raw_t;
    let t = 1.0 - inv * inv;

    let pulse_start = duration - ARRIVAL_LEAD_MS as f32;
    let pulse_span = (ARRIVAL_LEAD_MS + ARRIVAL_PULSE_MS) as f32;
    let in_arrival = elapsed >= pulse_start;
    let arrival_t = if in_arrival {
        ((elapsed - pulse_start) / pulse_span).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let final_fade = if in_arrival { arrival_linger_fade(arrival_t) } else { 1.0 };
    let orb_fade = if in_arrival { (1.0 - arrival_t / 0.22).clamp(0.0, 1.0) } else { 1.0 };

    let mut s = std::mem::take(shape);

    // 1. Card border highlights under the foreground beam & ripples.
    let launch_t = (raw_t / LAUNCH_WINDOW).clamp(0.0, 1.0);
    if raw_t < LAUNCH_WINDOW {
        let launch_fade = smoothstep_falloff(launch_t);
        s = paint_card_glow(
            s, a, blend_color(colors.start, colors.end, 0.55), colors.start,
            launch_fade, 0.05 * launch_fade * launch_fade,
        );
    }
    if in_arrival {
        let inv_a = 1.0 - arrival_t;
        let glow = final_fade * (arrival_t / 0.12).clamp(0.0, 1.0);
        s = paint_card_glow(
            s, b, blend_color(colors.end, colors.on_fill, 0.25 * inv_a), colors.end,
            glow, 0.08 * glow * glow,
        );
    }

    // 2. Glowing quadratic Bézier arc + directional arrowhead at the destination.
    s = paint_flight_arc(s, colors, arc, final_fade);

    // 3. Expanding launch ring & beacon at origin while launching.
    if raw_t < LAUNCH_WINDOW {
        s = paint_launch_ring(s, colors, p0, launch_t);
    }

    // 4. 14-segment tapered comet trail + multi-layered glowing orb head (lingering smoothly on arrival).
    if raw_t < 1.0 || final_fade > 0.005 {
        s = paint_comet_and_orb(s, colors, arc, t, final_fade, orb_fade);
    }

    // 5. Double concentric expanding ripple rings + landing beacon on Card B.
    if in_arrival {
        s = paint_arrival_ripples(s, colors, p2, arrival_t);
    }

    *shape = s;
}

fn smoothstep_falloff(t: f32) -> f32 {
    let inv = (1.0 - t).clamp(0.0, 1.0);
    inv * inv * (3.0 - 2.0 * inv)
}

/// Paints a subtle interior flash and multi-layered glowing rounded-rect border around a card.
fn paint_card_glow(
    mut shape: Shape,
    rect: [f32; 4],
    core: Color,
    halo: Color,
    intensity: f32,
    flash_alpha: f32,
) -> Shape {
    if intensity <= 0.005 {
        return shape;
    }
    let radius = super::CARD_RADIUS;
    if flash_alpha > 0.005 {
        shape = shape.rounded_rect(rect, radius, core.alpha(flash_alpha));
    }
    let outer_rect = [rect[0] - 2.0, rect[1] - 2.0, rect[2] + 4.0, rect[3] + 4.0];
    let mid_rect = [rect[0] - 0.5, rect[1] - 0.5, rect[2] + 1.0, rect[3] + 1.0];
    shape
        .stroke_with(rounded_rect_points(outer_rect, radius + 2.0), true, 7.5, LineCap::Round, halo.alpha(0.28 * intensity))
        .stroke_with(rounded_rect_points(mid_rect, radius + 0.5), true, 3.6, LineCap::Round, core.alpha(0.46 * intensity))
        .stroke_with(rounded_rect_points(rect, radius), true, 1.8, LineCap::Round, core.alpha(0.92 * intensity))
}

fn paint_flight_arc(
    shape: Shape,
    colors: FlightPalette,
    arc: ([f32; 2], [f32; 2], [f32; 2]),
    arc_fade: f32,
) -> Shape {
    if arc_fade <= 0.005 {
        return shape;
    }
    let (p0, ctrl, p2) = arc;
    let guide = sample_quad(p0, ctrl, p2, 0.0, 1.0, 32);
    let beam = blend_color(colors.start, colors.end, 0.55);
    let filament = blend_color(colors.end, colors.on_fill, 0.45);
    let mut s = shape
        .stroke_with(guide.clone(), false, 8.0, LineCap::Round, colors.start.alpha(0.24 * arc_fade))
        .stroke_with(guide.clone(), false, 2.8, LineCap::Round, beam.alpha(0.84 * arc_fade))
        .stroke_with(guide, false, 1.2, LineCap::Round, filament.alpha(0.50 * arc_fade));

    // Directional arrowhead at the destination oriented along the arrival tangent (p2 - ctrl).
    let tx = p2[0] - ctrl[0];
    let ty = p2[1] - ctrl[1];
    let tlen = (tx * tx + ty * ty).sqrt();
    if tlen > 1e-3 {
        let (ux, uy) = (tx / tlen, ty / tlen);
        let (px, py) = (-uy, ux);
        let dart = |tip_off: f32, len: f32, notch_len: f32, half_w: f32| {
            let tip = [p2[0] + ux * tip_off, p2[1] + uy * tip_off];
            let base = [tip[0] - ux * len, tip[1] - uy * len];
            let notch = [tip[0] - ux * notch_len, tip[1] - uy * notch_len];
            vec![tip, [base[0] + px * half_w, base[1] + py * half_w], notch, [base[0] - px * half_w, base[1] - py * half_w]]
        };
        s = s
            .fill(dart(5.5, 16.0, 11.0, 8.2), colors.end.alpha(0.28 * arc_fade))
            .fill(dart(3.5, 12.0, 8.5, 6.0), blend_color(colors.end, colors.on_fill, 0.25).alpha(0.94 * arc_fade));
    }
    s
}

fn paint_launch_ring(mut shape: Shape, colors: FlightPalette, p0: [f32; 2], launch_t: f32) -> Shape {
    let inv_l = 1.0 - launch_t;
    let fade = smoothstep_falloff(launch_t);
    let expand = 1.0 - inv_l * inv_l;
    let core = blend_color(colors.start, colors.end, 0.55);
    shape = paint_ring(shape, p0, 6.0 + 24.0 * expand, 2.6 - 1.2 * launch_t, core, colors.start, 0.88 * fade);
    if fade > 0.04 {
        shape = shape.fill(circle_points(p0, 2.5 + 6.5 * inv_l, 14), colors.start.alpha(0.55 * fade));
    }
    shape
}

fn paint_comet_and_orb(
    mut shape: Shape,
    colors: FlightPalette,
    arc: ([f32; 2], [f32; 2], [f32; 2]),
    t: f32,
    trail_fade: f32,
    orb_fade: f32,
) -> Shape {
    let (p0, ctrl, p2) = arc;
    if trail_fade > 0.005 {
        let trail_len = 0.42;
        let t_start = (t - trail_len).max(0.0);
        let segs = 14usize;
        let hot_end = blend_color(colors.end, colors.on_fill, 0.35);
        for i in 0..segs {
            let f0 = i as f32 / segs as f32;
            let f1 = (i + 1) as f32 / segs as f32;
            let u0 = t_start + (t - t_start) * f0;
            let u1 = t_start + (t - t_start) * f1;
            if u1 - u0 < 1e-4 {
                continue;
            }
            let mid_f = (f0 + f1) * 0.5;
            let seg_pts = sample_quad(p0, ctrl, p2, u0, u1, 4);
            let halo_w = 2.0 + 7.5 * mid_f;
            let halo_a = (0.04 + 0.28 * mid_f * mid_f) * trail_fade;
            let core_w = 1.0 + 4.4 * mid_f;
            let core_a = (0.12 + 0.84 * mid_f * mid_f) * trail_fade;
            shape = shape
                .stroke_with(seg_pts.clone(), false, halo_w, LineCap::Round, blend_color(colors.start, colors.end, mid_f).alpha(halo_a))
                .stroke_with(seg_pts, false, core_w, LineCap::Round, blend_color(colors.start, hot_end, mid_f).alpha(core_a));
        }
    }

    if orb_fade > 0.005 {
        let head = quad_pt(p0, ctrl, p2, t);
        shape = shape
            .fill(circle_points(head, 19.0, 22), colors.end.alpha(0.18 * orb_fade))
            .fill(circle_points(head, 10.0, 18), colors.start.alpha(0.45 * orb_fade))
            .fill(circle_points(head, 5.5, 16), colors.end.alpha(orb_fade))
            .fill(circle_points(head, 2.5, 12), blend_color(colors.end, colors.on_fill, 0.78).alpha(orb_fade));
    }
    shape
}

fn paint_arrival_ripples(mut shape: Shape, colors: FlightPalette, p2: [f32; 2], arrival_t: f32) -> Shape {
    let inv_a = 1.0 - arrival_t;
    let ease_a = 1.0 - inv_a * inv_a * inv_a;
    let fade_a = arrival_linger_fade(arrival_t);
    shape = paint_ring(
        shape, p2, 6.0 + 34.0 * ease_a, 2.8 - 1.1 * arrival_t,
        blend_color(colors.end, colors.on_fill, 0.30 * inv_a), colors.end, 0.92 * fade_a,
    );

    if arrival_t > 0.14 {
        let sub_t = ((arrival_t - 0.14) / 0.86).clamp(0.0, 1.0);
        let inv_b = 1.0 - sub_t;
        let ease_b = 1.0 - inv_b * inv_b;
        let fade_b = arrival_linger_fade(sub_t);
        shape = paint_ring(shape, p2, 5.0 + 23.0 * ease_b, 2.2 - 0.9 * sub_t, colors.start, colors.start, 0.84 * fade_b);
    }

    let beacon_fade = fade_a * (arrival_t / 0.12).clamp(0.0, 1.0);
    if beacon_fade > 0.005 {
        shape = shape
            .fill(circle_points(p2, 4.5 + 11.5 * inv_a, 16), colors.end.alpha(0.32 * beacon_fade))
            .fill(circle_points(p2, 2.0 + 4.5 * inv_a, 14), blend_color(colors.end, colors.on_fill, 0.65).alpha(0.88 * beacon_fade));
    }
    shape
}

fn paint_ring(shape: Shape, center: [f32; 2], radius: f32, width: f32, core: Color, halo: Color, alpha: f32) -> Shape {
    if alpha <= 0.005 {
        return shape;
    }
    let pts = circle_points(center, radius, 28);
    shape
        .stroke_with(pts.clone(), true, width * 2.3, LineCap::Round, halo.alpha(0.28 * alpha))
        .stroke_with(pts, true, width, LineCap::Round, core.alpha(alpha))
}

fn rounded_rect_points(rect: [f32; 4], radius: f32) -> Vec<[f32; 2]> {
    let [x, y, w, h] = rect;
    if w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }
    let r = radius.clamp(0.0, (w * 0.5).min(h * 0.5));
    if r <= 0.5 {
        return vec![[x, y], [x + w, y], [x + w, y + h], [x, y + h]];
    }
    let corner_steps = 6usize;
    let corners = [
        ([x + r, y + r], PI, 1.5 * PI),
        ([x + w - r, y + r], 1.5 * PI, TAU),
        ([x + w - r, y + h - r], 0.0, FRAC_PI_2),
        ([x + r, y + h - r], FRAC_PI_2, PI),
    ];
    let mut pts = Vec::with_capacity(4 * (corner_steps + 1));
    for (center, a0, a1) in corners {
        for i in 0..=corner_steps {
            let a = a0 + (a1 - a0) * (i as f32 / corner_steps as f32);
            let p = [center[0] + r * a.cos(), center[1] + r * a.sin()];
            if pts.last().is_none_or(|prev: &[f32; 2]| (prev[0] - p[0]).hypot(prev[1] - p[1]) > 0.05) {
                pts.push(p);
            }
        }
    }
    if pts.len() > 2 && (pts[0][0] - pts[pts.len() - 1][0]).hypot(pts[0][1] - pts[pts.len() - 1][1]) <= 0.05 {
        pts.pop();
    }
    pts
}

fn lerp_pt(a: [f32; 2], b: [f32; 2], t: f32) -> [f32; 2] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}

fn quad_pt(p0: [f32; 2], ctrl: [f32; 2], p2: [f32; 2], t: f32) -> [f32; 2] {
    let u = 1.0 - t;
    let uu = u * u;
    let tt = t * t;
    let two_ut = 2.0 * u * t;
    [
        uu * p0[0] + two_ut * ctrl[0] + tt * p2[0],
        uu * p0[1] + two_ut * ctrl[1] + tt * p2[1],
    ]
}

fn sample_quad(
    p0: [f32; 2],
    ctrl: [f32; 2],
    p2: [f32; 2],
    t_start: f32,
    t_end: f32,
    steps: usize,
) -> Vec<[f32; 2]> {
    let mut pts = Vec::with_capacity(steps + 1);
    let span = t_end - t_start;
    for i in 0..=steps {
        let t = t_start + span * (i as f32 / steps as f32);
        pts.push(quad_pt(p0, ctrl, p2, t));
    }
    pts
}

fn circle_points(center: [f32; 2], radius: f32, segments: usize) -> Vec<[f32; 2]> {
    let mut pts = Vec::with_capacity(segments);
    for i in 0..segments {
        let angle = TAU * (i as f32 / segments as f32);
        pts.push([center[0] + radius * angle.cos(), center[1] + radius * angle.sin()]);
    }
    pts
}

fn blend_color(a: Color, b: Color, t: f32) -> Color {
    let u = 1.0 - t;
    Color {
        r: a.r * u + b.r * t,
        g: a.g * u + b.g * t,
        b: a.b * u + b.b * t,
        a: a.a * u + b.a * t,
    }
}
