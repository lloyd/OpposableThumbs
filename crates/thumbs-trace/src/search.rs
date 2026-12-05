//! Finding events across traces by text, kind, tool, session and time, and
//! optionally inside the payloads they point at.

use std::collections::HashMap;
use std::path::Path;

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thumbs_proto::{Event, EventKind, Seq};

use crate::analyze::describe;
use crate::read::{Trace, blob, blob_refs, clip, load, load_all};
use crate::time::parse_ms;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TraceQuery {
    /// A substring, or a regex when `regex` is set.  Empty matches every
    /// event the filters let through.
    pub text: String,
    pub regex: bool,
    pub case_sensitive: bool,
    /// Event kinds such as `tool.called`.  Empty means all.
    pub kinds: Vec<String>,
    /// Events about this tool: its calls, results, jobs and the searches that found it.
    pub tool: Option<String>,
    pub session: Option<String>,
    /// RFC 3339 or `YYYY-MM-DD`, inclusive.
    pub since: Option<String>,
    /// RFC 3339 or `YYYY-MM-DD`, exclusive.
    pub until: Option<String>,
    /// Also look inside the blobs events point at.
    pub in_payloads: bool,
    /// At most this many hits, 0 for no limit.
    pub limit: usize,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Hit {
    pub session: String,
    pub seq: Seq,
    pub kind: String,
    pub at: String,
    /// The text around the match.
    pub snippet: String,
    /// The blob field the match was in (`req`, `resp`, `input`, `output`), if any.
    pub field: Option<String>,
}

/// Characters of context kept on each side of a match.
const CONTEXT: usize = 50;

pub fn search(dir: &Path, q: &TraceQuery) -> anyhow::Result<Vec<Hit>> {
    let re = if q.text.is_empty() {
        None
    } else {
        let pat = if q.regex {
            q.text.clone()
        } else {
            regex::escape(&q.text)
        };
        Some(
            RegexBuilder::new(&pat)
                .case_insensitive(!q.case_sensitive)
                .build()
                .map_err(|e| anyhow::anyhow!("bad pattern: {e}"))?,
        )
    };
    let since = q
        .since
        .as_deref()
        .map(|s| parse_ms(s).ok_or_else(|| anyhow::anyhow!("bad time {s}")))
        .transpose()?;
    let until = q
        .until
        .as_deref()
        .map(|s| parse_ms(s).ok_or_else(|| anyhow::anyhow!("bad time {s}")))
        .transpose()?;
    let traces: Vec<Trace> = match &q.session {
        Some(s) => vec![load(dir, s)?],
        None => load_all(dir),
    };

    let mut hits = Vec::new();
    let mut blobs: HashMap<String, Option<String>> = HashMap::new();
    for t in &traces {
        for e in &t.events {
            if !q.kinds.is_empty() && !q.kinds.iter().any(|k| k == e.kind.name()) {
                continue;
            }
            if let Some(tool) = &q.tool
                && !about_tool(&e.kind, tool)
            {
                continue;
            }
            if since.is_some() || until.is_some() {
                let Some(at) = parse_ms(&e.at) else { continue };
                if since.is_some_and(|s| at < s) || until.is_some_and(|u| at >= u) {
                    continue;
                }
            }
            let text = searchable(e);
            match &re {
                None => hits.push(hit(t, e, describe(&e.kind), None)),
                Some(re) => {
                    if let Some(snip) = snippet(re, &text) {
                        hits.push(hit(t, e, shown(re, e, snip), None));
                    }
                    if q.in_payloads {
                        for (field, r) in blob_refs(&e.kind) {
                            let body = blobs.entry(r.to_string()).or_insert_with(|| blob(dir, r));
                            if let Some(snip) = body.as_deref().and_then(|b| snippet(re, b)) {
                                hits.push(hit(t, e, snip, Some(field.to_string())));
                            }
                        }
                    }
                }
            }
            if q.limit > 0 && hits.len() >= q.limit {
                hits.truncate(q.limit);
                return Ok(hits);
            }
        }
    }
    Ok(hits)
}

/// What a hit shows: the event's one-line description, which reads the
/// same as `trace show`, plus the matching text when the line doesn't
/// already show it.
fn shown(re: &Regex, e: &Event, snip: String) -> String {
    let d = describe(&e.kind);
    if re.is_match(&d) {
        d
    } else {
        format!("{}  [match: {snip}]", clip(&d, 90))
    }
}

fn hit(t: &Trace, e: &Event, snippet: String, field: Option<String>) -> Hit {
    Hit {
        session: t.session.clone(),
        seq: e.seq,
        kind: e.kind.name().into(),
        at: e.at.clone(),
        snippet,
        field,
    }
}

fn about_tool(kind: &EventKind, name: &str) -> bool {
    match kind {
        EventKind::ToolCalled { tool, .. }
        | EventKind::ToolReturned { tool, .. }
        | EventKind::JobStarted { tool, .. } => tool == name,
        EventKind::ToolSearched { found, .. } => found.iter().any(|f| f == name),
        EventKind::ToolsChanged { name: n, .. } => n == name,
        _ => false,
    }
}

/// Fields that are ids and hashes rather than anything a person reads, so
/// a search for `bash` doesn't hit a blob ref that happens to contain it.
const OPAQUE: [&str; 9] = [
    "kind",
    "call_id",
    "input",
    "output",
    "req",
    "resp",
    "prompt_hash",
    "tools_hash",
    "version",
];

/// The event's kind and every string and number in it, space separated, so
/// a search matches what a person reads rather than JSON escapes.
fn searchable(e: &Event) -> String {
    let mut out = e.kind.name().to_string();
    fn walk(v: &Value, out: &mut String) {
        match v {
            Value::String(s) => {
                out.push(' ');
                out.push_str(s);
            }
            Value::Number(n) => {
                out.push(' ');
                out.push_str(&n.to_string());
            }
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            Value::Object(o) => o
                .iter()
                .filter(|(k, _)| !OPAQUE.contains(&k.as_str()))
                .for_each(|(_, v)| walk(v, out)),
            _ => {}
        }
    }
    walk(&serde_json::to_value(&e.kind).unwrap_or_default(), &mut out);
    out
}

fn snippet(re: &Regex, text: &str) -> Option<String> {
    let m = re.find(text)?;
    let start = floor_char(text, m.start().saturating_sub(CONTEXT));
    let end = ceil_char(text, (m.end() + CONTEXT).min(text.len()));
    let mut s = clip(&text[start..end], 3 * CONTEXT + m.as_str().chars().count());
    if start > 0 {
        s.insert(0, '…');
    }
    if end < text.len() && !s.ends_with('…') {
        s.push('…');
    }
    Some(s)
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

pub fn render_hits(hits: &[Hit]) -> String {
    let mut o = String::new();
    for h in hits {
        let field = h
            .field
            .as_deref()
            .map(|f| format!(" [{f}]"))
            .unwrap_or_default();
        o.push_str(&format!(
            "{} #{} {}{}  {}\n",
            h.session, h.seq, h.kind, field, h.snippet
        ));
    }
    o
}
