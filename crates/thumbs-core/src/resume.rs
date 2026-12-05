//! Resuming a session from its trace.  The trace is the only thing a session
//! saves (the SOW's one source of truth), so the conversation is rebuilt from
//! it: the last model call's request holds every message up to that call, and
//! its response and the events after it say what happened next.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use thumbs_proto::{Event, EventKind};

use crate::config::SessionConfig;
use crate::model::{ChatMessage, ChatRequest, ChatResponse, Role};
use crate::session::{push_user, truncate};
use crate::trace::Blobs;

/// What a resumed session starts from.
pub(crate) struct History {
    /// The old trace, so late attachers still replay all of it.
    pub events: Vec<Event>,
    /// The conversation, system prompt first, or empty when the session never
    /// called its model and the current prompt should be used.
    pub convo: Vec<ChatMessage>,
    pub cwd: Option<PathBuf>,
}

pub(crate) fn load(
    trace_dir: &Path,
    session: &str,
    blobs: &Blobs,
    cfg: &SessionConfig,
) -> anyhow::Result<History> {
    let path = trace_dir.join(format!("{session}.jsonl"));
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("can't resume {session}: no trace at {}", path.display()))?;
    let events: Vec<Event> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    if events.is_empty() {
        bail!("can't resume {session}: {} has no events", path.display());
    }
    let cwd = events.iter().find_map(|e| match &e.kind {
        EventKind::SessionOpened { cwd, .. } => Some(PathBuf::from(cwd)),
        _ => None,
    });
    let convo = rebuild(&events, blobs, cfg)?;
    Ok(History { events, convo, cwd })
}

/// The conversation as the loop would hold it after the last traced event.
pub(crate) fn rebuild(
    events: &[Event],
    blobs: &Blobs,
    cfg: &SessionConfig,
) -> anyhow::Result<Vec<ChatMessage>> {
    let last_call = events
        .iter()
        .rposition(|e| matches!(e.kind, EventKind::ModelCalled { .. }));
    let mut convo = Vec::new();
    let mut rest = events;
    if let Some(i) = last_call {
        let e = &events[i];
        let EventKind::ModelCalled {
            req, resp, finish, ..
        } = &e.kind
        else {
            unreachable!("rposition matched a model call");
        };
        let bytes = blobs
            .get(req)
            .with_context(|| format!("can't resume: the request blob {req} is missing"))?;
        let req: ChatRequest = serde_json::from_slice(&bytes)
            .with_context(|| format!("can't resume: the request blob {req} isn't a request"))?;
        convo = req.messages;
        rest = &events[i + 1..];
        // An interrupted call's response is the partial text, which the loop
        // drops too.
        let resp: Option<ChatResponse> = (finish != "interrupted")
            .then(|| blobs.get(resp))
            .flatten()
            .and_then(|b| serde_json::from_slice(&b).ok());
        // A nudge after the call means the loop dropped its reply, which was
        // all thinking (`on_length = "nudge"`).
        if let Some(r) = resp
            && !rest.iter().any(|e| nudge(e).is_some())
        {
            answer(&mut convo, e.seq, r, rest, blobs, cfg);
        }
    }
    for e in rest {
        if let EventKind::InboxReceived { from, text, .. } = &e.kind {
            let text = if from == "user" {
                text.clone()
            } else {
                format!("[from {from}] {text}")
            };
            push_user(&mut convo, text);
        } else if let Some(text) = nudge(e) {
            push_user(&mut convo, text.to_string());
        }
    }
    Ok(convo)
}

/// The text of a message the loop itself sent the model as the user.
fn nudge(e: &Event) -> Option<&str> {
    match &e.kind {
        EventKind::Message {
            role,
            text,
            from: Some(from),
        } if role == "user" && from == "thumbs" => Some(text),
        _ => None,
    }
}

/// Appends the model's reply and, for each tool call, what the loop told the
/// model it returned.
fn answer(
    convo: &mut Vec<ChatMessage>,
    mc: u64,
    r: ChatResponse,
    after: &[Event],
    blobs: &Blobs,
    cfg: &SessionConfig,
) {
    let mut calls = r.tool_calls;
    for (i, c) in calls.iter_mut().enumerate() {
        if c.id.is_empty() {
            c.id = format!("call_{mc}_{i}");
        }
    }
    convo.push(ChatMessage {
        tool_calls: calls.clone(),
        reasoning: r.reasoning,
        ..ChatMessage::new(Role::Assistant, r.text)
    });
    for c in calls {
        let returned = after.iter().find_map(|e| match &e.kind {
            EventKind::ToolReturned {
                call_id,
                ok,
                preview,
                output,
                ..
            } if *call_id == c.id => Some((*ok, preview, output)),
            _ => None,
        });
        let content = match returned {
            Some((ok, preview, output)) => {
                let full = blobs
                    .get(output)
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_else(|| preview.clone());
                let body = truncate(&full, cfg.tool_output_limit);
                if ok || !cfg.error_prefix {
                    body
                } else {
                    format!("error: {body}")
                }
            }
            None => "cancelled".to_string(),
        };
        convo.push(ChatMessage {
            tool_call_id: Some(c.id),
            ..ChatMessage::new(Role::Tool, content)
        });
    }
}
