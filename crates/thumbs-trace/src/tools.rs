//! Tools that let an agent read its own traces: list, search, show, why and
//! stats.  Output is short plain text a small model can follow.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;

use crate::analyze::{
    calls, explain, render_at, render_calls, render_list, render_stats, render_summary,
    render_tree, stats,
};
use crate::read::{load, load_all};
use crate::search::{TraceQuery, render_hits, search};

/// Most a tool returns, so one call can't flood a small model's context.
const MAX_OUT: usize = 5000;

pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(TraceList),
        Arc::new(TraceSearch),
        Arc::new(TraceShow),
        Arc::new(TraceWhy),
        Arc::new(TraceStats),
    ]
}

fn spec(name: &str, description: &str, input_schema: Value) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        input_schema,
        version: 1,
        source: "builtin".into(),
        domains: vec![],
        chest: None,
        keywords: String::new(),
    }
}

fn reply(r: anyhow::Result<String>) -> ToolResult {
    match r {
        Ok(s) if s.trim().is_empty() => ToolResult::ok("nothing found"),
        Ok(s) => ToolResult::ok(cap(s)),
        Err(e) => ToolResult::err(e.to_string()),
    }
}

/// Keeps the head of long output and says how much was cut, so the model
/// knows to narrow its question.
fn cap(s: String) -> String {
    if s.len() <= MAX_OUT {
        return s;
    }
    let mut end = MAX_OUT;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let rest = s[end..].lines().count();
    format!("{}\n... {rest} more lines cut; narrow the query", &s[..end])
}

fn str_arg(input: &Value, k: &str) -> Option<String> {
    input
        .get(k)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Which session a call is about: `None` for every session.  Absent, or a
/// word a model uses for itself, means the caller's own session.
fn which_session(input: &Value, cx: &ToolCx) -> Option<String> {
    match str_arg(input, "session").as_deref().map(str::trim) {
        Some("all" | "*") => None,
        None | Some("self" | "me" | "this" | "current" | "mine" | "own") => {
            Some(cx.session.clone())
        }
        Some(s) => Some(s.to_string()),
    }
}

/// Like [`which_session`] for tools that read one session.
fn one_session(input: &Value, cx: &ToolCx) -> String {
    which_session(input, cx).unwrap_or_else(|| cx.session.clone())
}

fn flag(input: &Value, k: &str) -> bool {
    match input.get(k) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "true",
        _ => false,
    }
}

fn u64_arg(input: &Value, k: &str) -> Option<u64> {
    input
        .get(k)
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
}

pub struct TraceList;

#[async_trait]
impl Tool for TraceList {
    fn spec(&self) -> ToolSpec {
        spec(
            "trace_list",
            "List recorded sessions, newest first, one per line: id, start time, turns, tool calls, wall time and the first user message. Use an id with trace_show to see what a session did.",
            json!({"type": "object", "properties": {"limit": {"type": "integer", "description": "most sessions to list, default 30"}}}),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let limit = u64_arg(&input, "limit").unwrap_or(30) as usize;
        let (mut list, empty): (Vec<_>, Vec<_>) = crate::list(&cx.host.trace_dir())
            .into_iter()
            .partition(|s| s.turns > 0 || s.session == cx.session);
        list.truncate(limit);
        let mut out = format!("(you are session {})\n{}", cx.session, render_list(&list));
        if !empty.is_empty() {
            out.push_str(&format!(
                "({} sessions with no turns not shown)\n",
                empty.len()
            ));
        }
        reply(Ok(out))
    }
}

pub struct TraceSearch;

#[async_trait]
impl Tool for TraceSearch {
    fn spec(&self) -> ToolSpec {
        spec(
            "trace_search",
            "Search traces for text (case-insensitive substring) in your own session, another one, or all of them. Each hit is `session #seq kind  what happened`; pass the seq to trace_show or trace_why.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "text to find; empty or * lists every event the filters allow"},
                    "kind": {"type": "string", "description": "only this event kind, e.g. tool.called, tool.returned, message, error"},
                    "tool": {"type": "string", "description": "only events about this tool"},
                    "session": {"type": "string", "description": "a session id, or \"all\" for every session; your own session when absent"},
                    "in_payloads": {"type": "boolean", "description": "also search full tool inputs, outputs and model requests"},
                    "limit": {"type": "integer", "description": "most hits, default 40"}
                },
                "required": ["query"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        // Small models reach for a glob to mean "everything"; a literal `*`
        // would match nothing, so it means what they meant.
        let text = str_arg(&input, "query")
            .filter(|q| !matches!(q.trim(), "*" | ".*" | "**"))
            .unwrap_or_default();
        let q = TraceQuery {
            text,
            kinds: str_arg(&input, "kind").into_iter().collect(),
            tool: str_arg(&input, "tool"),
            session: which_session(&input, &cx),
            in_payloads: input
                .get("in_payloads")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            limit: u64_arg(&input, "limit").unwrap_or(40) as usize,
            ..Default::default()
        };
        let own = cx.session.clone();
        let call = cx.call_seq;
        reply(search(&cx.host.trace_dir(), &q).map(|hits| {
            // The search itself is in the caller's trace by now; finding it
            // only confuses the question.
            let hits: Vec<_> = hits
                .into_iter()
                .filter(|h| !(h.session == own && h.seq >= call))
                .collect();
            if hits.is_empty() {
                "nothing found. Try a shorter query or no kind filter, or trace_show to read a session turn by turn.".into()
            } else {
                format!("(you are session {own})\n{}", render_hits(&hits))
            }
        }))
    }
}

pub struct TraceShow;

#[async_trait]
impl Tool for TraceShow {
    fn spec(&self) -> ToolSpec {
        spec(
            "trace_show",
            "What a session did, turn by turn: what the user asked, every tool call with ok or FAIL (and the error), searches, messages and the answer, each with its #seq. Leave session out for your own session. `at` shows one event in full; `calls: true` lists only tool calls; `tree: true` shows every event under its cause.",
            json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string", "description": "session id from trace_list; your own session when absent"},
                    "at": {"type": "integer", "description": "a #seq: show that event in full with its parent, children and neighbors"},
                    "around": {"type": "integer", "description": "neighbors on each side of `at`, default 3"},
                    "calls": {"type": "boolean", "description": "list tool calls one per line"},
                    "tree": {"type": "boolean", "description": "every event as a tree of causes"}
                }
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let session = one_session(&input, &cx);
        let r = load(&cx.host.trace_dir(), &session).and_then(|t| match u64_arg(&input, "at") {
            Some(at) => render_at(&t, at, u64_arg(&input, "around").unwrap_or(3) as usize)
                .map(|s| s + &full_payload(&cx.host.trace_dir(), &t, at)),
            None if flag(&input, "calls") => Ok(render_calls(&calls(&t))),
            None if flag(&input, "tree") => Ok(render_tree(&t)),
            None => Ok(render_summary(&t)),
        });
        reply(r)
    }
}

/// Most of a payload `trace_show at` adds after the event.
const PAYLOAD: usize = 1500;

/// The whole input or output a tool event points at, since the event line
/// only keeps a preview and the answer to "why did it fail" is often in
/// the part that was cut.
fn full_payload(dir: &Path, t: &crate::read::Trace, at: u64) -> String {
    let Some(e) = t.get(at) else {
        return String::new();
    };
    let (label, r) = match &e.kind {
        thumbs_proto::EventKind::ToolCalled { input, .. } => ("full input", input),
        thumbs_proto::EventKind::ToolReturned { output, .. } => ("full output", output),
        _ => return String::new(),
    };
    match crate::read::blob(dir, r) {
        Some(body) => {
            let mut end = body.len().min(PAYLOAD);
            while !body.is_char_boundary(end) {
                end -= 1;
            }
            let more = if end < body.len() {
                format!("\n... {} more bytes", body.len() - end)
            } else {
                String::new()
            };
            format!("\n{label}:\n{}{more}\n", &body[..end])
        }
        None => String::new(),
    }
}

pub struct TraceWhy;

/// Calls of one tool `trace_why` explains before it stops.
const WHY_CALLS: usize = 3;

#[async_trait]
impl Tool for TraceWhy {
    fn spec(&self) -> ToolSpec {
        spec(
            "trace_why",
            "Explain why something happened: the message that caused it, the step right before it, the calls earlier in that turn and, for a tool call, its result. Give `seq` (a #seq from trace_show) or `tool` (explains that tool's last calls). Leave session out for your own session.",
            json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string", "description": "session id; your own session when absent"},
                    "seq": {"type": "integer", "description": "sequence number of the event"},
                    "tool": {"type": "string", "description": "a tool name such as bash: explain its last calls instead of one seq"}
                }
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let session = one_session(&input, &cx);
        let t = match load(&cx.host.trace_dir(), &session) {
            Ok(t) => t,
            Err(e) => return ToolResult::err(e.to_string()),
        };
        if let Some(seq) = u64_arg(&input, "seq") {
            return reply(explain(&t, seq));
        }
        let Some(tool) = str_arg(&input, "tool") else {
            return ToolResult::err(
                "give seq (an event's #seq from trace_show) or tool (a tool name such as bash)",
            );
        };
        let cs: Vec<_> = calls(&t).into_iter().filter(|c| c.tool == tool).collect();
        if cs.is_empty() {
            return ToolResult::ok(format!("session {session} never called {tool}"));
        }
        let mut out = format!(
            "{tool} was called {} times in session {session}\n",
            cs.len()
        );
        let skip = cs.len().saturating_sub(WHY_CALLS);
        if skip > 0 {
            out.push_str(&format!("(explaining the last {WHY_CALLS})\n"));
        }
        for c in &cs[skip..] {
            match explain(&t, c.seq) {
                Ok(s) => {
                    out.push('\n');
                    out.push_str(&s);
                }
                Err(e) => return ToolResult::err(e.to_string()),
            }
        }
        reply(Ok(out))
    }
}

pub struct TraceStats;

#[async_trait]
impl Tool for TraceStats {
    fn spec(&self) -> ToolSpec {
        spec(
            "trace_stats",
            "Numbers for your own session, another one, or all of them: turns, tool calls, errors and latency per tool, common call sequences, what follows a failure, tokens, prompt cache hit rate, search hit rate.",
            json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string", "description": "a session id, or \"all\" for every session; your own session when absent"}
                }
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let dir = cx.host.trace_dir();
        let session = which_session(&input, &cx);
        reply(stats_for(&dir, session.as_deref()).map(|s| match &session {
            Some(id) => format!("session {id}\n{s}"),
            None => format!("all sessions\n{s}"),
        }))
    }
}

fn stats_for(dir: &Path, session: Option<&str>) -> anyhow::Result<String> {
    let traces = match session {
        Some(s) => vec![load(dir, s)?],
        None => load_all(dir),
    };
    Ok(render_stats(&stats(&traces)))
}
