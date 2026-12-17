//! Explicit state machine for shells expanded inline inside a subagent's bottom dock (`reply.rs`).

/// Which running shells (if any) are currently expanded in the active subagent's running-items dock.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ReplyShells {
    #[default]
    Collapsed,
    Expanded {
        scope: String,
        session: String,
        ids: Vec<String>,
    },
}

pub enum ReplyShellEvent<'a> {
    Toggle {
        scope: &'a str,
        session: &'a str,
        shell_id: &'a str,
    },
    Sync {
        scope: &'a str,
        session: Option<&'a str>,
        running_ids: &'a [&'a str],
    },
}

impl ReplyShells {
    pub fn is_expanded(&self) -> bool {
        matches!(self, Self::Expanded { .. })
    }

    pub fn contains(
        &self,
        scope: &str,
        session: &str,
        shell_id: &str,
        same_scope: impl Fn(&str, &str) -> bool,
    ) -> bool {
        matches!(
            self,
            Self::Expanded { scope: s, session: sess, ids }
                if sess == session && same_scope(s, scope) && ids.iter().any(|id| id == shell_id)
        )
    }

    pub fn expanded_ids(
        &self,
        scope: &str,
        session: &str,
        same_scope: impl Fn(&str, &str) -> bool,
    ) -> &[String] {
        match self {
            Self::Expanded { scope: s, session: sess, ids }
                if sess == session && same_scope(s, scope) =>
            {
                ids.as_slice()
            }
            _ => &[],
        }
    }

    pub fn step(
        &mut self,
        event: ReplyShellEvent<'_>,
        same_scope: impl Fn(&str, &str) -> bool,
    ) -> bool {
        match event {
            ReplyShellEvent::Toggle { scope, session, shell_id } => match self {
                Self::Collapsed => {
                    *self = Self::Expanded {
                        scope: scope.to_owned(),
                        session: session.to_owned(),
                        ids: vec![shell_id.to_owned()],
                    };
                    true
                }
                Self::Expanded { scope: cur_scope, session: cur_session, ids } => {
                    if !same_scope(cur_scope, scope) || cur_session != session {
                        *self = Self::Expanded {
                            scope: scope.to_owned(),
                            session: session.to_owned(),
                            ids: vec![shell_id.to_owned()],
                        };
                        return true;
                    }
                    if let Some(pos) = ids.iter().position(|id| id == shell_id) {
                        ids.remove(pos);
                        if ids.is_empty() {
                            *self = Self::Collapsed;
                        }
                    } else {
                        ids.push(shell_id.to_owned());
                    }
                    true
                }
            },
            ReplyShellEvent::Sync { scope, session, running_ids } => match self {
                Self::Collapsed => false,
                Self::Expanded { scope: cur_scope, session: cur_session, ids } => {
                    if session != Some(cur_session.as_str()) || !same_scope(cur_scope, scope) {
                        *self = Self::Collapsed;
                        return true;
                    }
                    let before = ids.len();
                    ids.retain(|id| running_ids.contains(&id.as_str()));
                    if ids.is_empty() {
                        *self = Self::Collapsed;
                        return true;
                    }
                    ids.len() != before
                }
            },
        }
    }

    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Collapsed => 0,
            Self::Expanded { scope, session, ids } => scope
                .capacity()
                .saturating_add(session.capacity())
                .saturating_add(ids.capacity().saturating_mul(size_of::<String>()))
                .saturating_add(ids.iter().fold(0usize, |a, s| a.saturating_add(s.capacity()))),
        }
    }
}

/// Toggles inline shell expansion in the subagent bottom dock for `(session, shell_id)`.
pub fn toggle(host: &mut dyn crate::SubagentsHost, session: &str, shell_id: &str) {
    if !host.active_route_matches_server()
        || host.session_info(session).is_none_or(|i| i.parent.is_none())
    {
        return;
    }
    let scope = host.server_scope().to_owned();
    let mut state = std::mem::take(&mut host.shells_mut().reply);
    state.step(ReplyShellEvent::Toggle { scope: &scope, session, shell_id }, |a, b| {
        host.same_server_scope(a, b)
    });
    host.shells_mut().reply = state;
}

/// Drops expanded subagent-dock shells when leaving the subagent, switching servers, or when
/// shells finish running. No-op without bumping `SHELLS` when already settled.
pub(super) fn sync_host(host: &mut dyn crate::SubagentsHost) -> bool {
    if !host.shells().reply.is_expanded() {
        return false;
    }
    let active_subagent = host
        .active_route_matches_server()
        .then(|| host.active_session_id())
        .flatten()
        .filter(|id| host.session_info(id).is_some_and(|i| i.parent.is_some()))
        .map(str::to_owned);
    let scope = host.server_scope().to_owned();
    let needs_change = match &host.shells().reply {
        ReplyShells::Collapsed => false,
        ReplyShells::Expanded { scope: cur_scope, session: cur_session, ids } => {
            if active_subagent.as_deref() != Some(cur_session.as_str())
                || !host.same_server_scope(cur_scope, &scope)
            {
                true
            } else {
                let running = super::running_for(host, cur_session);
                ids.iter().any(|id| !running.iter().any(|sh| sh.id == *id))
            }
        }
    };
    if !needs_change {
        return false;
    }
    let running_ids: Vec<String> = active_subagent
        .as_deref()
        .map(|sid| super::running_for(host, sid).into_iter().map(|sh| sh.id.clone()).collect())
        .unwrap_or_default();
    let running_refs: Vec<&str> = running_ids.iter().map(String::as_str).collect();
    let mut state = std::mem::take(&mut host.shells_mut().reply);
    let changed = state.step(
        ReplyShellEvent::Sync {
            scope: &scope,
            session: active_subagent.as_deref(),
            running_ids: &running_refs,
        },
        |a, b| host.same_server_scope(a, b),
    );
    host.shells_mut().reply = state;
    changed
}

/// Appends any running shell currently expanded in subagent `id`'s bottom dock into `out`,
/// deduplicating against timeline shell consoles already in `out`.
pub(super) fn append_followed(
    host: &dyn crate::SubagentsHost,
    id: &str,
    out: &mut Vec<(String, String, bool)>,
) {
    if host.session_info(id).is_none_or(|i| i.parent.is_none()) {
        return;
    }
    let scope = host.server_scope();
    let expanded = host.shells().reply.expanded_ids(scope, id, |a, b| host.same_server_scope(a, b));
    if expanded.is_empty() {
        return;
    }
    for sh in super::running_for(host, id) {
        if !expanded.iter().any(|eid| eid == &sh.id) {
            continue;
        }
        if let Some(existing) = out.iter_mut().find(|(s, ..)| *s == sh.id) {
            existing.2 = true;
            if existing.1.is_empty() && !sh.directory.is_empty() {
                existing.1 = sh.directory.clone();
            }
        } else {
            out.push((sh.id.clone(), sh.directory.clone(), true));
        }
    }
}

/// Drops `Due::FollowWait` timers whose `(scope, id, generation)` is no longer actively shown.
pub(super) fn prune_follow_timers(host: &mut dyn crate::SubagentsHost) {
    let has_stale = {
        let sh = host.shells();
        sh.timers.iter().any(|(_, d)| {
            matches!(
                d,
                super::Due::FollowWait { scope, id, generation, .. }
                    if !sh.follow.is_showing(scope, id, *generation)
            )
        })
    };
    if !has_stale {
        return;
    }
    let sh = host.shells_mut();
    let follow = &sh.follow;
    sh.timers.retain(|(_, d)| {
        !matches!(
            d,
            super::Due::FollowWait { scope, id, generation, .. }
                if !follow.is_showing(scope, id, *generation)
        )
    });
}


