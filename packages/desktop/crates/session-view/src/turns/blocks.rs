//! Standalone turn block renderers (`ThoughtRow`, `TimelineEventRow`, `AssistantContent`,
//! `SessionReadToolGroup`, `FileGroup`, `timeline-subagent`) and shared thought/file-run
//! layout helpers used by [`super::view::group`].

use std::fmt::Write as _;

use opencode_kit::model::{Message, Part, Transcript};
use rune::{El, col};

use super::view::{ROW_MIN_H, TRIGGER_INSET, group};
use super::{Calls, Step, call, script_change};
use crate::TimelineHost;
use crate::activity::{event_row, events, label as activity};
use crate::detail::Category;
use crate::disclosure::{Disclosure, Disclosures};
use crate::palette::Pal;
use crate::style::{ReasoningTokens, ThoughtPart, ThoughtStreamMeta, reasoning_in_row};
use crate::tools::script::ScriptOutputMeta;

/// Between a script and its own file changes inside an open group: 16 (`--timeline-gap-s`).
const SCRIPT_CHANGE_GAP: f32 = crate::timeline::rhythm::S;

/// Fixed-capacity UTF-8 stack writer for probe-only `&str` key lookups.
/// Falls back to a heap `String` via [`with_key`] whenever a formatted key exceeds 128 bytes,
/// so long keys never truncate or collide.
struct StackKey {
    buf: [u8; 128],
    len: usize,
    overflow: bool,
}

impl StackKey {
    #[inline]
    fn new() -> Self {
        Self {
            buf: [0u8; 128],
            len: 0,
            overflow: false,
        }
    }

    #[inline]
    fn as_str(&self) -> Option<&str> {
        if self.overflow {
            return None;
        }
        std::str::from_utf8(&self.buf[..self.len]).ok()
    }
}

impl std::fmt::Write for StackKey {
    #[inline]
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        if self.overflow || self.len.saturating_add(bytes.len()) > self.buf.len() {
            self.overflow = true;
            return Err(std::fmt::Error);
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        Ok(())
    }
}

/// Formats `args` into a 128-byte stack buffer for probe-only `&str` lookups, falling back to
/// a heap `String` only when the formatted key exceeds 128 bytes.
#[inline]
pub(super) fn with_key<R>(args: std::fmt::Arguments<'_>, f: impl FnOnce(&str) -> R) -> R {
    let mut buf = StackKey::new();
    if std::fmt::write(&mut buf, args).is_ok()
        && let Some(s) = buf.as_str()
    {
        return f(s);
    }
    let owned = std::fmt::format(args);
    f(&owned)
}

/// Whether a `file_like` step draws a bordered file card (0 pt overhang) rather than a 28 pt
/// pending trigger (6 pt overhang). Every script `Step::Change` (both diff accordions and 32 pt
/// bordered `counts_row` cards, `timeline-next.css:54-65`) is a bordered card.
pub(super) fn file_step_is_card(st: &Step) -> bool {
    match st {
        Step::Change { .. } => true,
        st => st.tool_ref().is_some_and(|t| t.summary().draws_card()),
    }
}

/// Whether a run of `file_like` steps starts with a bordered card (0 pt top overhang).
pub fn file_run_head_is_card(steps: &[Step]) -> bool {
    let Some(first) = steps.first() else {
        return false;
    };
    if script_change(first) {
        file_step_is_card(first)
    } else {
        steps
            .iter()
            .take_while(|st| !script_change(st))
            .any(file_step_is_card)
    }
}

/// Whether a run of `file_like` steps ends with a bordered card or a flat `Output` row (0 pt
/// trigger bottom overhang).
pub(super) fn file_run_foot_is_flush<Id>(
    steps: &[Step],
    output_after: &std::collections::HashMap<String, ScriptOutputMeta<Id>>,
) -> bool {
    let Some(last) = steps.last() else {
        return false;
    };
    if let Step::Change {
        msg, script, index, ..
    } = last
        && !output_after.is_empty()
        && with_key(format_args!("{msg}-{script}-file-{index}"), |k| {
            output_after.contains_key(k)
        })
    {
        return true;
    }
    if script_change(last) {
        file_step_is_card(last)
    } else {
        steps
            .iter()
            .rev()
            .take_while(|st| !script_change(st))
            .any(file_step_is_card)
    }
}

/// Whether a thought run is expanded with non-empty text (and thus shows its body and pins its
/// sticky header).
fn thought_is_open_in(expanded: &Disclosures, default_open: bool, steps: &[Step]) -> bool {
    let Some(Step::Thought { msg, index, .. }) = steps.first() else {
        return false;
    };
    if !steps
        .iter()
        .any(|st| matches!(st, Step::Thought { body, .. } if !body.is_blank()))
    {
        return false;
    }
    // Shutting, it still holds its open padding until the fold lands, so nothing under it jumps
    // 400 ms before it moves.
    with_key(format_args!("r-{msg}-{index}"), |key| {
        expanded.get(key).map_or(default_open, |d| {
            d.open() || matches!(d, Disclosure::Shutting { .. })
        })
    })
}

#[inline(never)]
fn has_open_thought_in(expanded: &Disclosures, default_open: bool, steps: &[Step]) -> bool {
    let mut i = 0;
    while i < steps.len() {
        if matches!(steps[i], Step::Thought { .. }) {
            let n = steps[i..]
                .iter()
                .take_while(|st| matches!(st, Step::Thought { .. }))
                .count();
            if thought_is_open_in(expanded, default_open, &steps[i..i + n]) {
                return true;
            }
            i += n;
        } else {
            i += 1;
        }
    }
    false
}

/// Whether any run of thoughts in `steps` is expanded with non-empty text.
pub(super) fn has_open_thought<S: TimelineHost>(s: &S, steps: &[Step]) -> bool {
    has_open_thought_in(
        s.expanded(),
        s.timeline_detail().expanded(Category::Thinking),
        steps,
    )
}

/// Visual bottom overhang of a standalone `Block::Calls` row (`rhythm` expects `TRIGGER_INSET`).
fn calls_foot<S: TimelineHost, Id>(
    s: &S,
    session: &str,
    live: bool,
    kind: Calls,
    steps: &[Step],
    after_changes: bool,
    output_after: &std::collections::HashMap<String, ScriptOutputMeta<Id>>,
) -> f32 {
    match kind {
        Calls::Reads => TRIGGER_INSET,
        Calls::Files => {
            if file_run_foot_is_flush(steps, output_after) {
                0.0
            } else {
                TRIGGER_INSET
            }
        }
        Calls::One => {
            let Some(first) = steps.first() else {
                return TRIGGER_INSET;
            };
            let has_images = first.tool_ref().is_some_and(|t| !t.files.is_empty());
            if has_images {
                return 0.0;
            }
            let cx = crate::tools::Ctx {
                session,
                live,
                sticky: 0.0,
            };
            if call(first).is_some_and(|c| crate::tools::shows_body_with(s, cx, &c, after_changes))
            {
                0.0
            } else {
                TRIGGER_INSET
            }
        }
    }
}

/// Computes effective `(thinking, took_ms, tokens)` for a single or multi-part thought run,
/// lazily calling `now_second_ms` only when actively streaming an unfinished part with `started > 0`.
pub(crate) fn thought_header_stats(
    steps: &[Step<'_>],
    live: bool,
    thinking: bool,
    now_second_ms: impl FnOnce() -> i64,
) -> (bool, Option<i64>, Option<ReasoningTokens>) {
    let mut any_unfinished = false;
    let mut any_unfinished_started = false;
    let mut exact_sum = 0u64;
    let mut est_bytes = 0usize;
    let mut prev_msg = "";
    for st in steps {
        if let Step::Thought {
            msg,
            body,
            took_ms,
            started,
            tokens,
            ..
        } = st
        {
            if took_ms.is_none() {
                any_unfinished = true;
                if *started > 0 {
                    any_unfinished_started = true;
                }
            }
            if *msg != prev_msg {
                prev_msg = msg;
                if let Some(t) = tokens {
                    exact_sum = exact_sum.saturating_add(*t);
                }
            }
            if tokens.is_none() && !body.is_blank() {
                est_bytes = est_bytes.saturating_add(body.len());
            }
        }
    }
    let eff_thinking = thinking || (live && any_unfinished);
    if !eff_thinking {
        let took_ms: Option<i64> = steps
            .iter()
            .map(|st| match st {
                Step::Thought { took_ms, .. } => *took_ms,
                _ => None,
            })
            .sum();
        let tokens = (exact_sum > 0).then_some(ReasoningTokens::Exact(exact_sum));
        return (false, took_ms, tokens);
    }
    let now_ms = any_unfinished_started.then(now_second_ms);
    let mut sum = 0i64;
    let mut has_ms = false;
    let mut all_thoughts = true;
    for st in steps {
        match st {
            Step::Thought {
                took_ms, started, ..
            } => {
                if let Some(ms) = took_ms {
                    sum = sum.saturating_add(*ms);
                    has_ms = true;
                } else if *started > 0
                    && let Some(now) = now_ms
                {
                    sum = sum.saturating_add((now - *started).max(0));
                    has_ms = true;
                }
            }
            _ => {
                all_thoughts = false;
            }
        }
    }
    let live_ms = (all_thoughts && has_ms).then_some(sum);
    let live_tokens = if est_bytes > 0 {
        let est = (est_bytes as u64).div_ceil(4);
        Some(ReasoningTokens::Estimated(exact_sum.saturating_add(est)))
    } else if exact_sum > 0 {
        Some(ReasoningTokens::Exact(exact_sum))
    } else {
        None
    };
    (true, live_ms, live_tokens)
}

/// Thoughts one after another (`ThoughtRow`, anomalyco/opencode#66349): "Thought" and how long
/// they took together, opening to each in turn; one thought is the same row. Untouched, it opens
/// wherever Timeline detail expands thinking, live and settled alike. It reads Thinking while the
/// model is writing one of them (`live`, the turn runs), or while the row stands at the end of a
/// running turn (`thinking`: `TimelineRow.Thinking`). Its first thought's key holds it open or
/// shut (`row.tsx`: `group.refs[0].partID`), in a group and on its own row alike.
pub fn thoughts<S: TimelineHost>(
    s: &S,
    p: &Pal,
    steps: &[Step],
    live: bool,
    thinking: bool,
    fade: f32,
) -> El {
    thoughts_in_row(
        s,
        p,
        steps,
        &[],
        live,
        thinking,
        fade,
        crate::style::sticky_top(),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn thoughts_in_row<S: TimelineHost>(s: &S, p: &Pal, steps: &[Step], stream_meta: &[ThoughtStreamMeta], live: bool, thinking: bool, fade: f32, sticky: f32, row_key: Option<&str>) -> El {
    let Some(Step::Thought { msg, index, body: first_body, took_ms: first_took, .. }) = steps.first() else { return col() };
    let (thinking, took_ms, tokens) =
        thought_header_stats(steps, live, thinking, || s.now_second_ms());
    let (single_part, many_parts);
    let parts: &[ThoughtPart] = if steps.len() == 1 {
        single_part = [ThoughtPart { body: first_body, streaming: live && first_took.is_none() }];
        &single_part
    } else {
        many_parts = steps
            .iter()
            .filter_map(|st| match st {
                Step::Thought { body, took_ms, .. } => Some(ThoughtPart {
                    body,
                    streaming: live && took_ms.is_none(),
                }),
                _ => None,
            })
            .collect::<Vec<_>>();
        &many_parts
    };
    with_key(format_args!("r-{msg}-{index}"), |key| {
        let open = crate::disclosure::is_open(s, key, s.timeline_detail().expanded(Category::Thinking));
        reasoning_in_row::<S>(s, p, key, row_key, parts, stream_meta, took_ms, tokens, thinking, open, fade, sticky).key(key)
    })
}

/// An events row on its own (`TimelineEventRow`), keyed `key`: subagents and background shells
/// launched together, or reporting back one after another.
pub fn events<S: TimelineHost>(s: &S, p: &Pal, session: &str, key: &str, steps: &[Step]) -> El {
    let open = s.expanded().contains(key);
    let list: Vec<events::Event> = steps.iter().filter_map(activity::step_event).collect();
    let hint = list.iter().filter(|e| e.title.is_some()).count() as f32 * ROW_MIN_H;
    event_row::view(
        s,
        p,
        session,
        key,
        &list,
        open,
        crate::disclosure::toggle_group_with::<S>(key.to_owned(), hint),
        crate::disclosure::collapse_group::<S>(key.to_owned()),
    )
}

/// Renders a non-text [`super::Block`] at `block` inside `blocks` with cross-block script output
/// placement (`opencode#66509`).
#[allow(clippy::too_many_arguments)]
pub fn block_row<S: TimelineHost>(
    s: &S,
    p: &Pal,
    session: &str,
    blocks: &[super::Block<'_>],
    block: usize,
    turn: std::ops::Range<usize>,
    live: bool,
    fade: f32,
    pt: f32,
    flat: bool,
) -> El {
    let placement = super::script_output_for_blocks(blocks, flat);
    match blocks.get(block) {
        Some(super::Block::Group { key, steps, at }) => group(
            s,
            p,
            session,
            key,
            steps,
            at,
            turn,
            live,
            fade,
            &placement.after_changes,
        )
        .pt(pt),
        Some(super::Block::Events { key, steps, .. }) => events(s, p, session, key, steps).pt(pt),
        Some(super::Block::Subagent { step, .. }) => subagent(s, p, session, step, block).pt(pt),
        Some(super::Block::Question {
            id,
            status,
            payload,
            ..
        }) => crate::question_row::view(s, p, session, id, status, payload).pt(pt),
        Some(super::Block::Secret {
            id,
            status,
            payload,
            ..
        }) => crate::tools::secret::view(s, p, session, id, status, payload).pt(pt),
        Some(super::Block::Thought {
            steps,
            live: thinking,
            ..
        }) => thought_row(s, p, steps, live, *thinking, fade, pt),
        Some(super::Block::Calls { kind, steps, .. }) => {
            let after = *kind == Calls::One
                && steps
                    .first()
                    .and_then(Step::tool_ref)
                    .is_some_and(|t| placement.after_changes.contains(t.id));
            calls_row(
                s,
                p,
                session,
                *kind,
                steps,
                live,
                after,
                &placement.output_after,
                pt,
            )
        }
        _ => col(),
    }
}

/// Standalone thought block with its bottom overhang trim applied (`Block::Thought`).
pub fn thought_row<S: TimelineHost>(
    s: &S,
    p: &Pal,
    steps: &[Step],
    live: bool,
    thinking: bool,
    fade: f32,
    pt: f32,
) -> El {
    thought_row_with_stream(s, p, steps, &[], live, thinking, fade, pt)
}

/// Like [`thought_row`], threading per-part incremental Markdown streaming metadata into
/// [`crate::style::reasoning_body`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn thought_row_with_stream<S: TimelineHost>(
    s: &S,
    p: &Pal,
    steps: &[Step],
    stream_meta: &[ThoughtStreamMeta],
    live: bool,
    thinking: bool,
    fade: f32,
    pt: f32,
) -> El {
    let inner = thoughts_in_row(
        s,
        p,
        steps,
        stream_meta,
        live,
        live && thinking,
        fade,
        crate::style::sticky_top(),
        None,
    );
    col().w_full().pt(pt).child(inner)
}

/// Standalone calls block with its bottom overhang trim applied (`Block::Calls`).
#[allow(clippy::too_many_arguments)]
pub fn calls_row<S: TimelineHost>(
    s: &S,
    p: &Pal,
    session: &str,
    kind: Calls,
    steps: &[Step],
    live: bool,
    after_changes: bool,
    output_after: &std::collections::HashMap<String, ScriptOutputMeta<&str>>,
    pt: f32,
) -> El {
    let foot = calls_foot(s, session, live, kind, steps, after_changes, output_after);
    calls(
        s,
        p,
        session,
        kind,
        steps,
        live,
        after_changes,
        output_after,
    )
    .pt(pt)
    .pb((TRIGGER_INSET - foot).max(0.0))
}

#[inline(never)]
fn find_turn_media_for_tool(t: &Transcript, tool_id: &str) -> Option<Vec<String>> {
    let idx = t.messages.iter().position(|m| match m {
        Message::Assistant(a) => a
            .parts
            .iter()
            .any(|part| matches!(part, Part::Tool(tp) if &*tp.id == tool_id)),
        Message::Note { step, .. } => step
            .parts
            .iter()
            .any(|part| matches!(part, Part::Tool(tp) if &*tp.id == tool_id)),
        _ => false,
    })?;
    let range = crate::media::turn::turn_range(t, idx);
    Some(crate::media::turn::turn_media(&t.messages[range], "", &[]))
}

/// Calls on their own row (`AssistantContent`, `SessionReadToolGroup`, `FileGroup`), drawn as
/// they draw in a group: one call, plain reads sharing a line, or edits sharing a file card.
#[allow(clippy::too_many_arguments)]
pub fn calls<S: TimelineHost>(
    s: &S,
    p: &Pal,
    session: &str,
    kind: Calls,
    steps: &[Step],
    live: bool,
    after_changes: bool,
    output_after: &std::collections::HashMap<String, ScriptOutputMeta<&str>>,
) -> El {
    let cx = crate::tools::Ctx {
        session,
        live,
        sticky: crate::style::sticky_top(),
    };
    if kind == Calls::Files {
        return file_runs(s, p, cx, steps, output_after);
    }
    let calls: Vec<crate::tools::Call> = steps.iter().filter_map(call).collect();
    let Some(first) = calls.first() else {
        return col();
    };
    match kind {
        Calls::Reads => with_key(format_args!("reads-{}", first.id), |k| {
            col()
                .key(k)
                .w_full()
                .child(crate::tools::cached_reads(s, p, cx, &calls, 0.0))
        }),
        Calls::Files => col(),
        Calls::One => {
            let files = steps[0].tool_ref().map_or(&[][..], |t| t.files);
            let skip_files =
                crate::tools::media::own_media(first.name, first.status, first.payload);
            let gal = if files.is_empty() || skip_files {
                None
            } else if s.transcript_media() {
                let cfg = crate::media::Config::read(true, s.knobs());
                let named = if cfg.dedupe == crate::media::Dedupe::Reply {
                    s.with_transcript(session, |t| find_turn_media_for_tool(t, first.id))
                        .flatten()
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                with_key(format_args!("step-images-{}", first.id), |k| {
                    crate::media::tools::gallery_for_tool(s, p, k, files, &named)
                })
            } else {
                with_key(format_args!("step-images-{}", first.id), |k| {
                    crate::images::gallery(s, p, k, files, false, 0.0, None)
                })
            };
            with_key(format_args!("step-{}", first.id), |k| {
                col()
                    .key(k)
                    .w_full()
                    .child(crate::tools::view_with(s, p, cx, first, after_changes))
                    .children(gal.map(|g| g.pt(SCRIPT_CHANGE_GAP)))
            })
        }
    }
}

/// A subagent's event on its row (`timeline-subagent`): nothing while its call is still being
/// written.
pub fn subagent<S: TimelineHost>(s: &S, p: &Pal, session: &str, step: &Step, stagger: usize) -> El {
    let call = step.tool_ref().map(|t| (t.id, t.status));
    activity::step_event(step).map_or_else(col, |e| {
        event_row::subagent_with(s, p, session, &e, call, stagger)
    })
}

/// Formats `prefix` followed by what keys a row of files (its first call's id, or its first change's).
pub(super) fn prefixed_file_key(prefix: &str, st: &Step) -> String {
    let mut out = String::with_capacity(prefix.len() + 32);
    out.push_str(prefix);
    match st {
        Step::Change {
            msg, script, index, ..
        } => {
            write!(out, "{msg}-{script}-file-{index}").ok();
        }
        st => {
            if let Some(t) = st.tool_ref() {
                out.push_str(t.id);
            }
        }
    }
    out
}

fn with_prefixed_file_key<R>(prefix: &str, st: &Step, f: impl FnOnce(&str) -> R) -> R {
    match st {
        Step::Change {
            msg, script, index, ..
        } => with_key(format_args!("{prefix}{msg}-{script}-file-{index}"), f),
        st => {
            let id = st.tool_ref().map_or("", |t| t.id);
            with_key(format_args!("{prefix}{id}"), f)
        }
    }
}

type ScriptChangeItem<'a> = (
    &'a str,
    &'a str,
    usize,
    &'a opencode_kit::model::ToolFileSummary,
    &'a opencode_kit::model::ToolPayload,
);

#[inline(never)]
fn collect_script_changes<'a>(run: &'a [Step<'a>]) -> Vec<ScriptChangeItem<'a>> {
    run.iter()
        .filter_map(|st| match st {
            Step::Change {
                msg,
                script,
                index,
                file,
                payload,
            } => Some((*msg, *script, *index, *file, *payload)),
            _ => None,
        })
        .collect()
}

/// Edits and a script's changes in one row, as runs in the order they happened
/// (`session-ui/src/tools/file-runs.ts`'s `fileRuns`, `FileChangeRuns`): calls one after another
/// share one card of files, and each script's changes follow as its own cards
/// ([`crate::tools::script::changes`]).
pub(super) fn file_runs_owned<S: TimelineHost>(
    s: &S,
    p: &Pal,
    cx: crate::tools::Ctx,
    steps: &[Step],
    output_after: &std::collections::HashMap<String, ScriptOutputMeta>,
) -> El {
    file_runs(s, p, cx, steps, output_after)
}

fn file_runs<S: TimelineHost, Id: AsRef<str>>(
    s: &S,
    p: &Pal,
    cx: crate::tools::Ctx,
    steps: &[Step],
    output_after: &std::collections::HashMap<String, ScriptOutputMeta<Id>>,
) -> El {
    let Some(first) = steps.first() else {
        return col();
    };
    let mut out = with_prefixed_file_key("files-", first, |k| col().key(k))
        .w_full()
        .gap(crate::tools::script::CARD_GAP);
    let mut i = 0;
    while i < steps.len() {
        let changes = script_change(&steps[i]);
        let n = steps[i..]
            .iter()
            .take_while(|st| script_change(st) == changes)
            .count();
        let run = &steps[i..i + n];
        out = out.child(if changes {
            let list = collect_script_changes(run);
            let el = crate::tools::script::changes(s, p, cx, &list, output_after);
            with_prefixed_file_key("run-", &run[0], |k| el.key(k))
        } else {
            let calls: Vec<crate::tools::Call> = run.iter().filter_map(call).collect();
            with_prefixed_file_key("run-", &run[0], |k| {
                col()
                    .key(k)
                    .w_full()
                    .child(crate::tools::cached(s, p, cx, &calls, || {
                        crate::tools::file_group(s, p, cx, &calls)
                    }))
            })
        });
        i += n;
    }
    out
}
