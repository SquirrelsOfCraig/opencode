//! The open session tree's running background jobs (`packages/app/src/session/requests/model.ts`,
//! `packages/app/src/session/requests/background.ts`, anomalyco/opencode#64790, #64966).
//!
//! Uses `opencode_kit::model::JobTracker` per server scope so in-flight `experimental.job.updated`
//! events merge over late HTTP list responses (`merge_job_list`), older servers returning
//! 404/405/501 cache `JobLoadPhase::Unsupported` until reconnect, and multi-server switches never
//! bleed jobs or capability state across servers.

use std::collections::BTreeMap;

use opencode_kit::model::{
    JobInfo, JobStatus, JobTracker, JobTrackerEffect, JobTrackerEvent, Message, Part, ToolStatus, is_job_event,
    parse_job_updated,
};
use serde_json::Value;

use crate::activity::{Event as ActivityEvent, ScriptEndStatus, ScriptPhase};
use crate::shells::{JobListReply, SubagentJob, SubagentRequest};
use crate::{SubagentsHost, ancestors};

/// A background Code Mode script of the open session, for the activity list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Script {
    /// Its job's id.
    pub id: String,
    /// The session that started it.
    pub session: String,
    /// The first non-blank line of its `execute` call's `code`, or its job id.
    pub label: String,
    pub started: i64,
}

/// Active server's job tracker (read-only).
pub fn tracker(host: &dyn SubagentsHost) -> Option<&JobTracker> {
    host.shells().jobs.get(host.server_scope())
}

fn dispatch(host: &mut dyn SubagentsHost, event: JobTrackerEvent) {
    let scope = host.server_scope().to_owned();
    let effects = host.shells_mut().jobs.entry(scope).or_default().step(event);
    for effect in effects {
        match effect {
            JobTrackerEffect::List { attempt, session } => host.spawn_shell_request(SubagentJob::Server {
                request: SubagentRequest::ListJobs { attempt, session },
                sync_if_headless: true,
            }),
        }
    }
}

/// Lists the running jobs in `session`'s tree when a session opens or reconnects.
pub fn list(host: &mut dyn SubagentsHost, session: &str) {
    if session.is_empty() || !host.is_live() {
        return;
    }
    if tracker(host).is_some_and(JobTracker::is_unsupported) {
        return;
    }
    dispatch(host, JobTrackerEvent::Opened { session: session.to_owned() });
}

/// Clears the active server's cached jobs and `Unsupported` state on reconnect so a restarted
/// or upgraded server is probed afresh.
pub fn reset(host: &mut dyn SubagentsHost) {
    let scope = host.server_scope().to_owned();
    if host.shells().jobs.get(&scope).is_some_and(|t| !t.is_empty() || t.is_loading() || t.is_unsupported()) {
        host.shells_mut().jobs.entry(scope).or_default().step(JobTrackerEvent::Reset);
    }
}

/// Applies one `experimental.job.updated` SSE event; returns whether tracked job state changed.
pub fn event(host: &mut dyn SubagentsHost, ty: &str, data: &Value) -> bool {
    if !is_job_event(ty) {
        return false;
    }
    let Some(info) = parse_job_updated(data) else { return false };
    // The terminal job update may be the only evidence of exit after an abort.
    let retired = !info.is_running() && matches!(&info.kind, opencode_kit::model::JobKind::Shell { shell_id, .. }
        if crate::shells::retire(host, shell_id));
    let changes = tracker(host).map_or_else(|| info.is_running(), |t| t.would_change(&info));
    if !changes {
        return retired;
    }
    let terminal = (!info.is_running() && info.is_codemode()).then(|| {
        let status = match info.status {
            JobStatus::Completed => ScriptEndStatus::Completed,
            JobStatus::Error => ScriptEndStatus::Failed,
            JobStatus::Cancelled | JobStatus::Running | JobStatus::Unknown(_) => ScriptEndStatus::Stopped,
        };
        (info.id.clone(), status, info.time.completed.unwrap_or_else(|| host.now_ms()))
    });
    dispatch(host, JobTrackerEvent::Updated(info));
    if let Some((id, status, completed)) = terminal
        && host.shells().activity.shown_script().is_some_and(|(sc, phase, ..)| sc.id == id && phase == ScriptPhase::Running)
    {
        crate::shells::dispatch(host, ActivityEvent::ScriptEnded { id, status, completed });
    }
    true
}

/// Applies the reply to `SubagentRequest::ListJobs`.
pub(crate) fn listed(host: &mut dyn SubagentsHost, attempt: u64, reply: JobListReply) {
    let event = match reply {
        JobListReply::Supported(jobs) => {
            let in_tree_ids = tracker(host).map_or_else(Vec::new, |t| {
                t.loading_tree_job_ids(attempt, |id| {
                    host.session_info(id).and_then(|info| info.parent.as_deref())
                })
            });
            JobTrackerEvent::Listed { attempt, jobs, in_tree_ids }
        }
        JobListReply::Unsupported => JobTrackerEvent::Unsupported { attempt },
        JobListReply::Failed => JobTrackerEvent::ListFailed { attempt },
    };
    dispatch(host, event);
}

/// Running jobs on the active server.
pub fn running(host: &dyn SubagentsHost) -> impl Iterator<Item = &JobInfo> {
    tracker(host).into_iter().flat_map(JobTracker::running)
}

/// Running jobs in `session`'s tree: its own and those of every descendant session.
pub fn owned_by<'a>(host: &'a dyn SubagentsHost, session: &'a str) -> impl Iterator<Item = &'a JobInfo> + 'a {
    running(host).filter(move |j| ancestors(host, j.owner()).take(32).any(|a| a == session))
}

#[derive(Clone)]
enum ScriptScanEntry {
    Call { mi: usize, pi: usize, job_id: String, label: Option<String> },
    Finished { mi: usize, job_id: String },
}

impl ScriptScanEntry {
    fn mi(&self) -> usize {
        match self {
            Self::Call { mi, .. } | Self::Finished { mi, .. } => *mi,
        }
    }
}

thread_local! {
    static SCRIPT_CALLS: std::cell::RefCell<crate::cache::TranscriptScanCache<ScriptScanEntry>> =
        std::cell::RefCell::new(crate::cache::TranscriptScanCache::new());
}

fn scan_script_calls(messages: &[Message], from: usize, out: &mut Vec<ScriptScanEntry>) {
    for (offset, m) in messages[from..].iter().enumerate() {
        let mi = from + offset;
        match m {
            Message::Notice(n) => {
                if let opencode_kit::model::NoticeKind::Job { id, .. } = &n.kind {
                    out.push(ScriptScanEntry::Finished { mi, job_id: id.clone() });
                }
            }
            Message::Assistant(a) => {
                for (pi, p) in a.parts.iter().enumerate() {
                    if let Part::Tool(t) = p
                        && t.status == ToolStatus::Completed
                        && t.name == "execute"
                        && let Some(job) = t.payload.summary().job_id_str()
                    {
                        out.push(ScriptScanEntry::Call {
                            mi,
                            pi,
                            job_id: job.to_owned(),
                            label: t.payload.summary().input.code_first_line().map(str::to_owned),
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

fn script_calls_for(host: &dyn SubagentsHost, id: &str) -> Vec<ScriptScanEntry> {
    SCRIPT_CALLS.with_borrow_mut(|c| c.scan(host, id, ScriptScanEntry::mi, scan_script_calls))
}

/// The open session's own Code Mode scripts running in the background, oldest first
/// (`requests/background.ts`'s `scripts`). Each completed `execute` call carrying `metadata.jobID`
/// names the job by the first non-blank line of `input.code`.
pub fn scripts(host: &dyn SubagentsHost, id: &str) -> Vec<Script> {
    let running: Vec<&JobInfo> = running(host).filter(|j| j.is_codemode() && j.session_id == id).collect();
    if running.is_empty() {
        return Vec::new();
    }
    let entries = script_calls_for(host, id);
    let mut named: BTreeMap<&str, Option<&str>> = BTreeMap::new();
    let mut finished = std::collections::HashSet::new();
    for e in &entries {
        match e {
            ScriptScanEntry::Call { job_id, label, .. } => {
                named.insert(job_id.as_str(), label.as_deref());
            }
            ScriptScanEntry::Finished { job_id, .. } => {
                finished.insert(job_id.as_str());
            }
        }
    }
    // Every script runs as a job, so one still in the foreground only counts once its `execute`
    // call has ended with the job's id (opencode#65303).
    let mut out: Vec<Script> = running
        .into_iter()
        .filter(|j| named.contains_key(j.id.as_str()) && !finished.contains(j.id.as_str()))
        .map(|j| Script {
            id: j.id.clone(),
            session: id.to_owned(),
            label: named.get(j.id.as_str()).copied().flatten().map_or_else(|| j.id.clone(), str::to_owned),
            started: j.time.started,
        })
        .collect();
    out.sort_by(|a, b| (a.started, &a.id).cmp(&(b.started, &b.id)));
    out
}

const MAX_SCRIPT_PREVIEW_BYTES: usize = 8192;

/// Materializes the initiating `execute` call's `code` for background script `job_id` on demand
/// (only when its activity row is opened), normalized and bounded for the detail popover.
pub fn script_code(host: &dyn SubagentsHost, session: &str, job_id: &str) -> Option<String> {
    let entries = script_calls_for(host, session);
    let (mi, pi) = entries.iter().rev().find_map(|e| match e {
        ScriptScanEntry::Call { mi, pi, job_id: j, .. } if j == job_id => Some((*mi, *pi)),
        _ => None,
    })?;
    let t = host.transcript(session)?;
    let Message::Assistant(a) = t.messages.get(mi)? else { return None };
    let Part::Tool(tool) = a.parts.get(pi)? else { return None };
    let input = tool.payload.input();
    let raw = input["code"].as_str()?;
    Some(format_script_preview(raw))
}

fn format_script_preview(raw: &str) -> String {
    let trimmed = raw.trim_end();
    let prefix = &trimmed[..trimmed.floor_char_boundary(MAX_SCRIPT_PREVIEW_BYTES.saturating_mul(2))];
    let mut was_truncated = trimmed.len() > prefix.len();
    let normalized = prefix.replace("\r\n", "\n").replace('\r', "\n").replace('\t', "  ");
    let lines: Vec<&str> = normalized.trim_end().lines().skip_while(|l| l.trim().is_empty()).collect();
    let indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.bytes().take_while(|b| *b == b' ').count())
        .min()
        .unwrap_or(0);
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let stripped = if line.trim().is_empty() {
            ""
        } else {
            line.get(indent..).unwrap_or(line).trim_end()
        };
        out.push_str(stripped);
        if out.len() > MAX_SCRIPT_PREVIEW_BYTES {
            out.truncate(out.floor_char_boundary(MAX_SCRIPT_PREVIEW_BYTES));
            was_truncated = true;
            break;
        }
    }
    if was_truncated {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('…');
    }
    out
}

/// First non-blank line of a script, trimmed.
pub fn first_line(code: Option<&str>) -> Option<String> {
    code?.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_owned)
}

/// Commands of running shells inside a foreground `execute` call's `metadata.toolCalls`
/// (`executeShellCommands` in `requests/background.ts`).
pub fn script_shell_commands(payload: &opencode_kit::model::ToolPayload) -> Vec<&str> {
    payload
        .summary()
        .execute()
        .map(|e| e.running_shell_commands.iter().map(AsRef::as_ref).collect())
        .unwrap_or_default()
}
