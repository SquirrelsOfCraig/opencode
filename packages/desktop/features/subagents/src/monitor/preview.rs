//! Transcript preview extraction for the Subagent Monitor cards, including active
//! `wait_agent` status, formatted `send_message` / `wait_agent` tool summaries, and
//! incoming `agent-message` synthetic notices.

use std::borrow::Cow;

use opencode_kit::model::{Message, NoticeKind, Part, ToolStatus, Transcript};

use crate::SubagentsHost;

/// Tail lines shown for assistant response text inside a card preview.
const TEXT_TAIL_LINES: usize = 9;
/// Tail lines shown for reasoning snippet inside a card preview.
const REASONING_TAIL_LINES: usize = 3;
/// Maximum recent tool calls shown per card.
const MAX_RECENT_TOOLS: usize = 3;
/// Maximum messages walked backward from the tail of a transcript per card.
const MAX_SCAN_MESSAGES: usize = 24;
/// Maximum characters kept for inline inter-agent message previews.
const MAX_MSG_PREVIEW_CHARS: usize = 110;

/// Snapshot of the latest stream activity extracted from a subagent's `Transcript`.
pub(super) struct StreamPreview {
    /// Human-readable target label if the subagent currently has a `Pending` or `Running`
    /// `wait_agent` tool call.
    pub(super) waiting_on: Option<String>,
    /// Latest incoming inter-agent message (`agent-message`) in the tail of the transcript.
    pub(super) incoming_message: Option<IncomingMessage>,
    pub(super) tools: Vec<ToolPreview>,
    pub(super) reasoning: Option<String>,
    pub(super) reasoning_active: bool,
    pub(super) text: Option<String>,
    pub(super) has_messages: bool,
}

pub(super) struct IncomingMessage {
    pub(super) sender: String,
    pub(super) body: String,
}

pub(super) enum ToolKind {
    Generic { name: String, title: String },
    WaitAgent { target: String },
    SendMessage { target: String, message: String },
}

pub(super) struct ToolPreview {
    pub(super) kind: ToolKind,
    pub(super) status: ToolStatus,
}

pub(super) fn extract_preview(host: &dyn SubagentsHost, transcript: &Transcript) -> StreamPreview {
    let has_messages = !transcript.messages.is_empty();
    let mut waiting_on: Option<String> = None;
    let mut incoming_message: Option<IncomingMessage> = None;
    let mut tools: Vec<ToolPreview> = Vec::new();
    let mut reasoning: Option<(Cow<'_, str>, bool)> = None;
    let mut reply_text: Option<Cow<'_, str>> = None;

    // Walk backward from the latest turn until the preceding user message (bounded).
    for msg in transcript.messages.iter().rev().take(MAX_SCAN_MESSAGES) {
        match msg {
            Message::User { text, .. } => {
                if incoming_message.is_none()
                    && let Some(parsed) = parse_incoming_user_text(host, &text.as_cow())
                {
                    incoming_message = Some(parsed);
                }
                break;
            }
            Message::Notice(n) => {
                if incoming_message.is_none()
                    && let NoticeKind::Text(t) = &n.kind
                    && let Some(parsed) = parse_incoming_notice(host, t)
                {
                    incoming_message = Some(parsed);
                }
            }
            Message::Assistant(a) => {
                for part in a.parts.iter().rev() {
                    match part {
                        Part::Tool(tool) => {
                            let name = tool.name.as_str();
                            if name == "wait_agent" {
                                let input = tool.payload.input();
                                let target_id = input["sessionID"]
                                    .as_str()
                                    .or_else(|| input["recipient"].as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty());
                                let target = target_id
                                    .map(|id| resolve_session_label(host, id))
                                    .unwrap_or_else(|| "agent".to_owned());
                                if matches!(tool.status, ToolStatus::Pending | ToolStatus::Running) {
                                    if waiting_on.is_none() {
                                        waiting_on = Some(target);
                                    }
                                } else if tools.len() < MAX_RECENT_TOOLS {
                                    tools.push(ToolPreview {
                                        kind: ToolKind::WaitAgent { target },
                                        status: tool.status.clone(),
                                    });
                                }
                            } else if name == "send_message" {
                                if tools.len() < MAX_RECENT_TOOLS {
                                    let input = tool.payload.input();
                                    let target_id = input["recipient"]
                                        .as_str()
                                        .or_else(|| input["sessionID"].as_str())
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty());
                                    let target = target_id
                                        .map(|id| resolve_session_label(host, id))
                                        .unwrap_or_else(|| "agent".to_owned());
                                    let message = input["message"]
                                        .as_str()
                                        .map(|m| collapse_and_truncate(m, MAX_MSG_PREVIEW_CHARS))
                                        .unwrap_or_default();
                                    tools.push(ToolPreview {
                                        kind: ToolKind::SendMessage { target, message },
                                        status: tool.status.clone(),
                                    });
                                }
                            } else if tools.len() < MAX_RECENT_TOOLS {
                                tools.push(ToolPreview {
                                    kind: ToolKind::Generic {
                                        name: name.to_owned(),
                                        title: tool.title(),
                                    },
                                    status: tool.status.clone(),
                                });
                            }
                        }
                        Part::Reasoning { text, completed, .. } if reasoning.is_none() => {
                            if !text.is_blank() {
                                reasoning = Some((text.as_cow(), completed.get().is_none()));
                            }
                        }
                        Part::Text { text } if reply_text.is_none() => {
                            if !text.is_blank() {
                                reply_text = Some(text.as_cow());
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if reply_text.is_some()
            && reasoning.is_some()
            && tools.len() >= MAX_RECENT_TOOLS
            && incoming_message.is_some()
        {
            break;
        }
    }
    tools.reverse();

    let (reasoning_snippet, reasoning_active) = match reasoning {
        Some((s, active)) => (Some(tail_lines(s.trim(), REASONING_TAIL_LINES, 220)), active),
        None => (None, false),
    };
    let extra_rows = usize::from(waiting_on.is_some()) + usize::from(incoming_message.is_some());
    let text_lines = if (!tools.is_empty() && reasoning_snippet.is_some()) || extra_rows >= 2 {
        3
    } else if !tools.is_empty() || reasoning_snippet.is_some() || extra_rows > 0 {
        5
    } else {
        TEXT_TAIL_LINES
    };
    let text_snippet = reply_text.map(|s| tail_lines(s.trim(), text_lines, 560));

    StreamPreview {
        waiting_on,
        incoming_message,
        tools,
        reasoning: reasoning_snippet,
        reasoning_active,
        text: text_snippet,
        has_messages,
    }
}

/// Resolves a session ID to its human-readable title via `host`, falling back to a short ID
/// (last 8 chars) when the session is unknown or untitled.
pub(super) fn resolve_session_label(host: &dyn SubagentsHost, session_id: &str) -> String {
    let trimmed = session_id.trim();
    let title = host
        .session_info(trimmed)
        .or_else(|| host.monitor_sessions().iter().find(|s| s.id.as_str() == trimmed))
        .or_else(|| host.sessions().iter().find(|s| s.id.as_str() == trimmed))
        .map(|s| s.title.trim())
        .filter(|t| !t.is_empty());
    match title {
        Some(t) => t.to_owned(),
        None => short_session_id(trimmed),
    }
}

fn short_session_id(id: &str) -> String {
    let count = id.chars().count();
    if count <= 10 {
        return id.to_owned();
    }
    let skip = count - 8;
    let byte_start = id.char_indices().nth(skip).map_or(0, |(i, _)| i);
    id[byte_start..].to_owned()
}

fn parse_incoming_notice(host: &dyn SubagentsHost, text: &str) -> Option<IncomingMessage> {
    let rest = text.strip_prefix("Message from ")?.trim();
    if rest.is_empty() {
        return None;
    }
    let (raw_sender, raw_body) = match rest.split_once(": ") {
        Some((s, b)) => (s.trim(), b.trim()),
        None => (rest, ""),
    };
    let sender = if raw_sender.starts_with("ses_") {
        resolve_session_label(host, raw_sender)
    } else if let Some(info) = host
        .session_info(raw_sender)
        .or_else(|| host.monitor_sessions().iter().find(|s| s.id.as_str() == raw_sender))
        && !info.title.trim().is_empty()
    {
        info.title.trim().to_owned()
    } else {
        raw_sender.to_owned()
    };
    Some(IncomingMessage {
        sender,
        body: collapse_and_truncate(raw_body, MAX_MSG_PREVIEW_CHARS),
    })
}

fn parse_incoming_user_text(host: &dyn SubagentsHost, text: &str) -> Option<IncomingMessage> {
    let rest = text.strip_prefix("[Message from agent ")?;
    let (header, raw_body) = rest.split_once(']')?;
    let header = header.trim();
    let sender = if let Some((id_part, details)) = header.split_once(" (") {
        let details = details.trim_end_matches(')').trim();
        let title = details.split(", agent:").next().map(str::trim).filter(|t| !t.is_empty());
        match title {
            Some(t) => t.to_owned(),
            None => resolve_session_label(host, id_part.trim()),
        }
    } else {
        resolve_session_label(host, header)
    };
    Some(IncomingMessage {
        sender,
        body: collapse_and_truncate(raw_body.trim(), MAX_MSG_PREVIEW_CHARS),
    })
}

fn collapse_and_truncate(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut chars = 0usize;
    for word in raw.split_whitespace() {
        if !out.is_empty() {
            if chars + 1 >= max_chars {
                out.push('\u{2026}');
                return out;
            }
            out.push(' ');
            chars += 1;
        }
        for ch in word.chars() {
            if chars >= max_chars {
                out.push('\u{2026}');
                return out;
            }
            out.push(ch);
            chars += 1;
        }
    }
    out
}

/// Extracts the last `max_lines` non-empty lines (capped at `max_chars`) so streaming tokens
/// remain visible at the tail of each card.
fn tail_lines(s: &str, max_lines: usize, max_chars: usize) -> String {
    let mut kept: Vec<&str> = Vec::with_capacity(max_lines);
    for line in s.lines().rev() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() && kept.is_empty() {
            continue;
        }
        kept.push(trimmed);
        if kept.len() >= max_lines {
            break;
        }
    }
    kept.reverse();
    let joined = kept.join("\n");
    if joined.chars().count() <= max_chars {
        return joined;
    }
    let skip = joined.chars().count().saturating_sub(max_chars);
    let byte_start = joined.char_indices().nth(skip).map_or(0, |(i, _)| i);
    format!("\u{2026}{}", joined[byte_start..].trim_start())
}
