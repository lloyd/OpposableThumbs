//! Loading traces: `<dir>/<session>.jsonl`, one event per line, with big
//! payloads in `<dir>/blobs/<sha256 hex>` (rule 14).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use thumbs_proto::{Event, EventKind, Seq};

use crate::time::parse_ms;

/// One session's events in trace order, indexed by sequence number.
#[derive(Clone, Debug, Default)]
pub struct Trace {
    pub session: String,
    pub events: Vec<Event>,
    /// Lines that didn't parse, such as a half-written last line of a
    /// session that's still running.
    pub skipped: usize,
    by_seq: HashMap<Seq, usize>,
    children: HashMap<Seq, Vec<Seq>>,
}

impl Trace {
    pub fn new(session: impl Into<String>, events: Vec<Event>) -> Self {
        let mut t = Trace {
            session: session.into(),
            events,
            ..Default::default()
        };
        t.index();
        t
    }

    fn index(&mut self) {
        self.by_seq = self
            .events
            .iter()
            .enumerate()
            .map(|(i, e)| (e.seq, i))
            .collect();
        self.children.clear();
        for e in &self.events {
            if let Some(p) = e.parent.filter(|p| self.by_seq.contains_key(p)) {
                self.children.entry(p).or_default().push(e.seq);
            }
        }
    }

    pub fn get(&self, seq: Seq) -> Option<&Event> {
        self.by_seq.get(&seq).map(|&i| &self.events[i])
    }

    /// The position of `seq` in [`Trace::events`].
    pub fn index_of(&self, seq: Seq) -> Option<usize> {
        self.by_seq.get(&seq).copied()
    }

    pub fn children(&self, seq: Seq) -> &[Seq] {
        self.children.get(&seq).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Events with no parent, or whose parent isn't in this trace.
    pub fn roots(&self) -> impl Iterator<Item = &Event> {
        self.events
            .iter()
            .filter(|e| e.parent.is_none_or(|p| !self.by_seq.contains_key(&p)))
    }

    pub fn first_ms(&self) -> Option<i64> {
        self.events.iter().find_map(|e| parse_ms(&e.at))
    }

    pub fn last_ms(&self) -> Option<i64> {
        self.events.iter().rev().find_map(|e| parse_ms(&e.at))
    }
}

pub fn trace_path(dir: &Path, session: &str) -> PathBuf {
    dir.join(format!("{session}.jsonl"))
}

pub fn load(dir: &Path, session: &str) -> anyhow::Result<Trace> {
    let path = trace_path(dir, session);
    let text = fs::read_to_string(&path)
        .map_err(|e| anyhow::anyhow!("can't read trace {}: {e}", path.display()))?;
    let mut events = Vec::new();
    let mut skipped = 0;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        match parse_line(line) {
            Some(e) => events.push(e),
            None => skipped += 1,
        }
    }
    let mut t = Trace::new(session, events);
    t.skipped = skipped;
    Ok(t)
}

/// One trace line.  `session.opened` carries its parent session in a field
/// named `parent`, which flattens onto the event's own `parent`, so the
/// line holds that key twice and strict parsing refuses it.  The fallback
/// reads the line loosely, where the last `parent` (the session's) wins, and
/// takes the event as a root, which `session.opened` always is.
pub fn parse_line(line: &str) -> Option<Event> {
    if let Ok(e) = serde_json::from_str::<Event>(line) {
        return Some(e);
    }
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let kind: EventKind = serde_json::from_value(v.clone()).ok()?;
    let parent = match kind {
        EventKind::SessionOpened { .. } => None,
        _ => v.get("parent").and_then(serde_json::Value::as_u64),
    };
    Some(Event {
        seq: v.get("seq")?.as_u64()?,
        parent,
        session: v.get("s")?.as_str()?.to_string(),
        at: v.get("at")?.as_str()?.to_string(),
        kind,
    })
}

/// Session ids with a trace in `dir`, in no particular order.
pub fn session_ids(dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            name.strip_suffix(".jsonl").map(str::to_string)
        })
        .collect()
}

/// Every trace in `dir`, newest first.
pub fn load_all(dir: &Path) -> Vec<Trace> {
    let mut traces: Vec<Trace> = session_ids(dir)
        .iter()
        .filter_map(|s| load(dir, s).ok())
        .collect();
    traces.sort_by(|a, b| {
        b.last_ms()
            .cmp(&a.last_ms())
            .then(a.session.cmp(&b.session))
    });
    traces
}

/// A blob's contents for a `blob:<hex>` ref (or a bare hex name).  Refs that
/// try to leave the blob store get nothing.
pub fn blob(dir: &Path, r: &str) -> Option<String> {
    let hex = r.strip_prefix("blob:").unwrap_or(r);
    if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let bytes = fs::read(dir.join("blobs").join(hex)).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The blob refs an event carries, with the field each sits in.
pub fn blob_refs(kind: &EventKind) -> Vec<(&'static str, &str)> {
    let refs = match kind {
        EventKind::ModelCalled { req, resp, .. } => {
            vec![("req", req.as_str()), ("resp", resp.as_str())]
        }
        EventKind::ToolCalled { input, .. } => vec![("input", input.as_str())],
        EventKind::ToolReturned { output, .. } => vec![("output", output.as_str())],
        _ => vec![],
    };
    refs.into_iter()
        .filter(|(_, r)| r.starts_with("blob:"))
        .collect()
}

/// One line of `thumbs trace ls`.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct SessionSummary {
    pub session: String,
    pub events: usize,
    pub started: String,
    pub ended: String,
    pub wall_ms: u64,
    pub model: String,
    pub cwd: String,
    pub parent: Option<String>,
    pub turns: u64,
    pub model_calls: u64,
    pub tool_calls: u64,
    pub errors: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cached: u64,
    /// The first thing the user said, cut short, so a list reads like a list of tasks.
    pub title: String,
}

pub fn summarize(t: &Trace) -> SessionSummary {
    let mut s = SessionSummary {
        session: t.session.clone(),
        events: t.events.len(),
        started: t.events.first().map(|e| e.at.clone()).unwrap_or_default(),
        ended: t.events.last().map(|e| e.at.clone()).unwrap_or_default(),
        ..Default::default()
    };
    if let (Some(a), Some(b)) = (t.first_ms(), t.last_ms()) {
        s.wall_ms = (b - a).max(0) as u64;
    }
    for e in &t.events {
        match &e.kind {
            EventKind::SessionOpened {
                cwd, model, parent, ..
            } => {
                s.model = model.clone();
                s.cwd = cwd.clone();
                s.parent = parent.clone();
            }
            EventKind::TurnStarted {} => s.turns += 1,
            EventKind::ModelCalled {
                tokens_in,
                tokens_out,
                cached,
                ..
            } => {
                s.model_calls += 1;
                s.tokens_in += tokens_in;
                s.tokens_out += tokens_out;
                s.cached += cached;
            }
            EventKind::ToolCalled { .. } => s.tool_calls += 1,
            EventKind::ToolReturned { ok: false, .. } | EventKind::Error { .. } => s.errors += 1,
            EventKind::InboxReceived { text, .. } if s.title.is_empty() => s.title = clip(text, 80),
            EventKind::Message { role, text, .. } if role == "user" && s.title.is_empty() => {
                s.title = clip(text, 80)
            }
            _ => {}
        }
    }
    s
}

/// Every session in `dir`, newest first.
pub fn list(dir: &Path) -> Vec<SessionSummary> {
    load_all(dir).iter().map(summarize).collect()
}

/// One line of text, at most `max` characters, with an ellipsis when cut.
pub fn clip(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut out: String = flat.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}
