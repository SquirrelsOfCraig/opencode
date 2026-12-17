//! Live per-server context token tracking for subagent rows in the activity popover and nested
//! subagent running list.
//!
//! Subagent sessions that have not been opened are absent from `App::transcripts`, so live
//! `session.step.ended` / `session.step.failed` events and prefetched newest message pages would
//! otherwise lose their latest step's context size. Keeping a small bounded per-server map in its
//! own host slot lets open activity rows display and subscribe to `ctx` updates without loading
//! every child transcript or dirtying [`crate::Shells`] / timeline state.

use std::collections::{BTreeMap, HashSet};

use opencode_kit::model::{CompactionStatus, Message, SessionInfo, Tokens};
use rustc_hash::FxHashMap;
use serde_json::Value;

use crate::SubagentsHost;

const MAX_CONTEXT_SESSIONS: usize = 256;

/// Per-server map of `session_id -> latest context token count`, kept in its own host slot so
/// steady-state SSE traffic and closed activity popovers incur zero [`crate::Shells`] or timeline
/// invalidations.
#[derive(Default)]
pub struct SubagentContext {
    by_server: BTreeMap<String, FxHashMap<String, u64>>,
}

impl SubagentContext {
    pub fn get(&self, scope: &str, id: &str) -> Option<u64> {
        self.by_server.get(scope).and_then(|map| map.get(id).copied())
    }

    pub fn has_scope(&self, scope: &str) -> bool {
        self.by_server.get(scope).is_some_and(|map| !map.is_empty())
    }

    fn at_cap(&self, scope: &str) -> bool {
        self.by_server.get(scope).is_some_and(|map| map.len() >= MAX_CONTEXT_SESSIONS)
    }

    fn insert(&mut self, scope: &str, id: &str, ctx: u64, running: Option<&HashSet<String>>) -> bool {
        let map = self.by_server.entry(scope.to_owned()).or_default();
        if let Some(existing) = map.get_mut(id) {
            if *existing == ctx {
                return false;
            }
            *existing = ctx;
            return true;
        }
        if map.len() >= MAX_CONTEXT_SESSIONS {
            if let Some(live) = running {
                map.retain(|s, _| live.contains(s));
            }
            if map.len() >= MAX_CONTEXT_SESSIONS
                && let Some(evict) = map.keys().next().cloned()
            {
                map.remove(&evict);
            }
        }
        map.insert(id.to_owned(), ctx);
        true
    }

    fn remove(&mut self, scope: &str, id: &str) -> bool {
        let Some(map) = self.by_server.get_mut(scope) else {
            return false;
        };
        let removed = map.remove(id).is_some();
        if map.is_empty() {
            self.by_server.remove(scope);
        } else if map.capacity() > map.len().saturating_mul(4).max(16) {
            map.shrink_to(map.len().saturating_mul(2).max(16));
        }
        removed
    }

    fn clear_scope(&mut self, scope: &str) -> bool {
        self.by_server.remove(scope).is_some_and(|map| !map.is_empty())
    }

    /// Approximate heap bytes owned by per-server subagent context-token maps.
    pub fn estimated_bytes(&self) -> usize {
        let mut total = self
            .by_server
            .len()
            .saturating_mul(size_of::<(String, FxHashMap<String, u64>)>().saturating_mul(2));
        for (scope, map) in &self.by_server {
            total = total.saturating_add(scope.capacity());
            if map.capacity() > 0 {
                let raw = map.capacity().saturating_mul(8).saturating_add(6).saturating_div(7).max(4);
                let buckets = raw.checked_next_power_of_two().unwrap_or(raw);
                total = total.saturating_add(
                    buckets
                        .saturating_mul(size_of::<(String, u64)>().saturating_add(1))
                        .saturating_add(16),
                );
            }
            for sid in map.keys() {
                total = total.saturating_add(sid.capacity());
            }
        }
        total
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContextOp {
    Ignore,
    Set(u64),
    Clear,
    Delete,
}

fn classify_event(ty: &str, data: &Value) -> ContextOp {
    match ty {
        "session.step.ended" | "session.step.failed" => {
            if !data["tokens"].is_object() {
                return ContextOp::Ignore;
            }
            let ctx = Tokens::parse(&data["tokens"]).context();
            if ctx > 0 { ContextOp::Set(ctx) } else { ContextOp::Ignore }
        }
        "session.compaction.ended" => ContextOp::Clear,
        "session.deleted" => ContextOp::Delete,
        _ => ContextOp::Ignore,
    }
}

/// Updates tracked live context token count from one SSE event, guarding writes on an untracked
/// read first so steady-state events never dirty [`rune::Tracked`] state.
pub fn event(
    host: &mut dyn SubagentsHost,
    ty: &str,
    data: &Value,
    sid: &str,
    deleted: &[String],
) -> bool {
    let op = classify_event(ty, data);
    if op == ContextOp::Ignore {
        return false;
    }
    let scope = host.server_scope();
    let Some(current) = host.subagent_context_untracked() else {
        return false;
    };
    let needs_write = match op {
        ContextOp::Ignore => false,
        ContextOp::Set(ctx) => !sid.is_empty() && current.get(scope, sid) != Some(ctx),
        ContextOp::Clear => !sid.is_empty() && current.get(scope, sid).is_some(),
        ContextOp::Delete => {
            (!sid.is_empty() && current.get(scope, sid).is_some())
                || deleted.iter().any(|id| current.get(scope, id).is_some())
        }
    };
    if !needs_write {
        return false;
    }
    let scope = scope.to_owned();
    match op {
        ContextOp::Ignore => false,
        ContextOp::Set(ctx) => {
            let keep = current.at_cap(&scope).then(|| host.running_sessions().clone());
            host.subagent_context_mut()
                .is_some_and(|c| c.insert(&scope, sid, ctx, keep.as_ref()))
        }
        ContextOp::Clear => host.subagent_context_mut().is_some_and(|c| c.remove(&scope, sid)),
        ContextOp::Delete => host.subagent_context_mut().is_some_and(|c| {
            let mut changed = !sid.is_empty() && c.remove(&scope, sid);
            for id in deleted {
                changed |= c.remove(&scope, id);
            }
            changed
        }),
    }
}

/// Clears the active server's live context token map on reconnect resync (untracked when empty).
pub fn reset(host: &mut dyn SubagentsHost) {
    let has_any = host
        .subagent_context_untracked()
        .is_some_and(|c| c.has_scope(host.server_scope()));
    if !has_any {
        return;
    }
    let scope = host.server_scope().to_owned();
    if let Some(c) = host.subagent_context_mut() {
        c.clear_scope(&scope);
    }
}

/// Latest step's context token count from `messages`, respecting staged `revert` and stopping at
/// a completed compaction (`session_view::usage::last_with_usage_at`).
pub fn messages_context(messages: &[Message], revert: Option<&str>) -> Option<u64> {
    let end = match revert {
        Some(b) => messages.partition_point(|m| m.id() < b),
        None => messages.len(),
    };
    for m in messages[..end].iter().rev() {
        match m {
            Message::Compaction(c) if c.status == CompactionStatus::Completed => return None,
            Message::Assistant(a) => {
                if let Some(ctx) = a.tokens().map(|tok| tok.context()).filter(|&c| c > 0) {
                    return Some(ctx);
                }
            }
            _ => {}
        }
    }
    None
}

fn note_context(host: &mut dyn SubagentsHost, id: &str, next: Option<u64>, only_if_absent: bool) -> bool {
    if id.is_empty() {
        return false;
    }
    let scope = host.server_scope();
    let Some(current) = host.subagent_context_untracked() else {
        return false;
    };
    let existing = current.get(scope, id);
    if only_if_absent && (existing.is_some() || next.is_none()) {
        return false;
    }
    if existing == next {
        return false;
    }
    let scope = scope.to_owned();
    match next {
        Some(ctx) => {
            let keep = current.at_cap(&scope).then(|| host.running_sessions().clone());
            host.subagent_context_mut()
                .is_some_and(|c| c.insert(&scope, id, ctx, keep.as_ref()))
        }
        None => host.subagent_context_mut().is_some_and(|c| c.remove(&scope, id)),
    }
}

/// Records `id`'s context tokens from a freshly fetched newest message page (e.g. `prefetch_session`
/// landing in the page pool for an unvisited subagent). When `only_if_absent` is true, avoids
/// overwriting a newer live value with an older in-flight page.
pub fn note_messages(host: &mut dyn SubagentsHost, id: &str, messages: &[Message], only_if_absent: bool) -> bool {
    let revert = host.session_info(id).and_then(SessionInfo::revert);
    let next = messages_context(messages, revert);
    note_context(host, id, next, only_if_absent)
}

/// Records `id`'s context tokens from its merged resident transcript.
pub fn note_transcript(host: &mut dyn SubagentsHost, id: &str) -> bool {
    let revert = host.session_info(id).and_then(SessionInfo::revert);
    let Some(next) = host.transcript(id).map(|t| messages_context(&t.messages, revert)) else {
        return false;
    };
    note_context(host, id, next, false)
}

/// Activity state and context token summary (`"Thinking · 42k ctx"`) for a subagent row.
pub(crate) fn subagent_meta(host: &dyn SubagentsHost, id: &str) -> Option<String> {
    let state = host.subagent_state(id);
    // Read the tracked live context slot first so open activity rows subscribe to live
    // `session.step.ended` and prefetch updates even though `host.transcript(id)` is untracked.
    let live_ctx = host.subagent_context(id);
    let ctx = host
        .transcript(id)
        .and_then(|t| {
            let revert = host.session_info(id).and_then(SessionInfo::revert);
            messages_context(&t.messages, revert)
        })
        .or(live_ctx);
    let ctx_label = ctx.map(|c| format!("{} ctx", session_view::compaction::compact(c)));
    match (state, ctx_label) {
        (Some(st), Some(c)) => Some(format!("{st} \u{00b7} {c}")),
        (Some(st), None) => Some(st.to_owned()),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    }
}
