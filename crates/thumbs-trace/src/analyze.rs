//! What a trace says: the tree, why a step happened, the calls it made, and
//! the patterns across many sessions (rules 14 and 15, goal 8).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

use serde::Serialize;
use thumbs_proto::{Event, EventKind, Seq};

use crate::read::{Trace, clip};
use crate::time::human_ms;

/// One short line saying what an event was, for every text view.
pub fn describe(kind: &EventKind) -> String {
    match kind {
        EventKind::SessionOpened { model, cwd, .. } => {
            format!("session opened  model={model} cwd={cwd}")
        }
        EventKind::TurnStarted {} => "turn started".into(),
        EventKind::TurnEnded {
            reason,
            ms,
            steps,
            tokens_in,
            tokens_out,
            ..
        } => {
            format!(
                "turn ended  {reason}  {steps} steps  {}  in={tokens_in} out={tokens_out}",
                human_ms(*ms)
            )
        }
        EventKind::ModelCalled {
            tokens_in,
            tokens_out,
            cached,
            ms,
            finish,
            ..
        } => format!(
            "model  in={tokens_in} cached={cached} out={tokens_out}  {}  finish={finish}",
            human_ms(*ms)
        ),
        EventKind::TextDelta { text } => format!("delta  {}", clip(text, 60)),
        EventKind::Message { role, text, .. } => format!("{role}: {}", clip(text, 100)),
        EventKind::Ask { text } => format!("ask: {}", clip(text, 100)),
        EventKind::ToolCalled {
            tool,
            version,
            args,
            ..
        } => format!("call {tool}@{version} {}", clip(args, 90)),
        EventKind::ToolReturned {
            tool,
            ok,
            ms,
            preview,
            ..
        } => format!(
            "{} {tool}  {}  {}",
            if *ok { "ok" } else { "FAIL" },
            human_ms(*ms),
            clip(preview, 80)
        ),
        EventKind::ToolSearched {
            looking_for,
            found,
            searcher,
            ..
        } => format!(
            "search[{searcher}] \"{}\" -> {}",
            clip(looking_for, 60),
            if found.is_empty() {
                "nothing".into()
            } else {
                found.join(", ")
            }
        ),
        EventKind::ToolsChanged {
            name,
            version,
            change,
        } => format!("tools {change} {name}@{version}"),
        EventKind::InboxReceived { from, text, urgent } => {
            format!(
                "inbox{} from {from}: {}",
                if *urgent { " URGENT" } else { "" },
                clip(text, 90)
            )
        }
        EventKind::JobStarted { job, tool } => format!("job {job} started ({tool})"),
        EventKind::JobFinished { job, ok } => {
            format!("job {job} {}", if *ok { "finished" } else { "failed" })
        }
        EventKind::AgentSpawned { name, session } => format!("agent {name} spawned as {session}"),
        EventKind::Error { message } => format!("ERROR {}", clip(message, 100)),
    }
}

/// `#41 call read@1 {...}`, the one-line form of an event.
pub fn line(e: &Event) -> String {
    format!("#{} {}", e.seq, describe(&e.kind))
}

/// How deep the tree view indents before it stops, so a long chain of
/// steps stays on screen.
const MAX_INDENT: usize = 16;

/// The session as a tree, each event under its parent, children in order.
pub fn render_tree(t: &Trace) -> String {
    let mut out = String::new();
    let mut seen = HashSet::new();
    for root in t.roots() {
        tree_lines(t, root.seq, 0, &mut seen, &mut out);
    }
    if t.skipped > 0 {
        let _ = writeln!(out, "({} unreadable lines skipped)", t.skipped);
    }
    out
}

fn tree_lines(t: &Trace, seq: Seq, depth: usize, seen: &mut HashSet<Seq>, out: &mut String) {
    let Some(e) = t.get(seq) else { return };
    if !seen.insert(seq) {
        return;
    }
    let pad = "  ".repeat(depth.min(MAX_INDENT));
    let _ = writeln!(out, "{pad}{}", line(e));
    for &c in t.children(seq) {
        tree_lines(t, c, depth + 1, seen, out);
    }
}

/// One step in full, with its parent, its children and `around` events on
/// either side in trace order.
pub fn render_at(t: &Trace, at: Seq, around: usize) -> anyhow::Result<String> {
    let i = t
        .index_of(at)
        .ok_or_else(|| anyhow::anyhow!("no event #{at} in {}", t.session))?;
    let e = &t.events[i];
    let mut out = String::new();
    let lo = i.saturating_sub(around);
    let hi = (i + around + 1).min(t.events.len());
    for (j, n) in t.events[lo..hi].iter().enumerate() {
        let mark = if lo + j == i { ">" } else { " " };
        let _ = writeln!(out, "{mark} {}", line(n));
    }
    let _ = writeln!(out, "\n#{} {} at {}", e.seq, e.kind.name(), e.at);
    match e.parent.and_then(|p| t.get(p)) {
        Some(p) => {
            let _ = writeln!(out, "parent: {}", line(p));
        }
        None => {
            let _ = writeln!(out, "parent: none (root)");
        }
    }
    for &c in t.children(at) {
        if let Some(c) = t.get(c) {
            let _ = writeln!(out, "child:  {}", line(c));
        }
    }
    let fields = serde_json::to_value(&e.kind).unwrap_or_default();
    if let Some(obj) = fields.as_object() {
        for (k, v) in obj.iter().filter(|(k, _)| *k != "kind") {
            let v = match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let _ = writeln!(out, "  {k}: {}", clip(&v, 400));
        }
    }
    Ok(out)
}

/// The chain of causes from `seq` back to its root, root first.
pub fn why(t: &Trace, seq: Seq) -> anyhow::Result<Vec<&Event>> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut cur = Some(seq);
    while let Some(s) = cur {
        let Some(e) = t.get(s) else {
            if chain.is_empty() {
                anyhow::bail!("no event #{seq} in {}", t.session);
            }
            break;
        };
        if !seen.insert(s) {
            break;
        }
        chain.push(e);
        cur = e.parent;
    }
    chain.reverse();
    Ok(chain)
}

pub fn render_why(chain: &[&Event]) -> String {
    let mut out = String::new();
    for (i, e) in chain.iter().enumerate() {
        let arrow = if i == 0 {
            String::new()
        } else {
            format!("{}└ ", "  ".repeat(i - 1))
        };
        let _ = writeln!(out, "{arrow}{}", line(e));
    }
    out
}

/// One tool call, joined with its result.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Call {
    pub seq: Seq,
    pub call_id: String,
    pub tool: String,
    pub version: u32,
    pub args: String,
    pub at: String,
    /// `None` while the call hasn't returned.
    pub ok: Option<bool>,
    pub ms: u64,
    pub preview: String,
    pub returned_seq: Option<Seq>,
}

pub fn calls(t: &Trace) -> Vec<Call> {
    let mut out: Vec<Call> = Vec::new();
    let mut open: HashMap<&str, usize> = HashMap::new();
    for e in &t.events {
        match &e.kind {
            EventKind::ToolCalled {
                call_id,
                tool,
                version,
                args,
                ..
            } => {
                open.insert(call_id, out.len());
                out.push(Call {
                    seq: e.seq,
                    call_id: call_id.clone(),
                    tool: tool.clone(),
                    version: *version,
                    args: args.clone(),
                    at: e.at.clone(),
                    ok: None,
                    ms: 0,
                    preview: String::new(),
                    returned_seq: None,
                });
            }
            EventKind::ToolReturned {
                call_id,
                ok,
                ms,
                preview,
                ..
            } => {
                if let Some(i) = open.remove(call_id.as_str()) {
                    let c = &mut out[i];
                    c.ok = Some(*ok);
                    c.ms = *ms;
                    c.preview = preview.clone();
                    c.returned_seq = Some(e.seq);
                }
            }
            _ => {}
        }
    }
    out
}

pub fn render_calls(calls: &[Call]) -> String {
    let mut out = String::new();
    for c in calls {
        let status = match c.ok {
            Some(true) => "ok  ",
            Some(false) => "FAIL",
            None => "... ",
        };
        let _ = writeln!(
            out,
            "#{:<5} {status} {:>7}  {}@{} {}",
            c.seq,
            human_ms(c.ms),
            c.tool,
            c.version,
            clip(&c.args, 80)
        );
    }
    out
}

/// Patterns across many sessions: what `thumbs trace stats <dir>` prints.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Stats {
    pub sessions: u64,
    /// Sessions that ran at least one turn.
    pub tasks: u64,
    pub turns: u64,
    pub model_calls: u64,
    pub tool_calls: u64,
    pub calls_per_turn: f64,
    pub calls_per_task: f64,
    pub errors: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cached: u64,
    /// cached / tokens_in.
    pub cache_hit_rate: f64,
    pub wall_ms: u64,
    pub model_ms: u64,
    pub tools: Vec<ToolStat>,
    /// The most common runs of 2 and 3 consecutive calls within a turn.
    pub ngrams: Vec<NGram>,
    /// A failed call and the call that came right after it.
    pub retries: Vec<Retry>,
    pub searches: u64,
    /// Searches with at least one found tool that the session went on to call.
    pub search_hits: u64,
    pub search_hit_rate: f64,
    /// Tools a search found that the session never called afterwards.
    pub searched_unused: Vec<Count>,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct ToolStat {
    pub tool: String,
    pub calls: u64,
    pub errors: u64,
    pub error_rate: f64,
    pub total_ms: u64,
    pub mean_ms: f64,
    pub max_ms: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct NGram {
    pub tools: Vec<String>,
    pub count: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Retry {
    pub failed: String,
    pub next: String,
    pub count: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Count {
    pub name: String,
    pub count: u64,
}

const TOP: usize = 10;

pub fn stats(traces: &[Trace]) -> Stats {
    let mut s = Stats {
        sessions: traces.len() as u64,
        ..Default::default()
    };
    let mut tools: BTreeMap<String, ToolStat> = BTreeMap::new();
    let mut grams: HashMap<Vec<String>, u64> = HashMap::new();
    let mut retries: HashMap<(String, String), u64> = HashMap::new();
    let mut unused: HashMap<String, u64> = HashMap::new();

    for t in traces {
        if let (Some(a), Some(b)) = (t.first_ms(), t.last_ms()) {
            s.wall_ms += (b - a).max(0) as u64;
        }
        let mut turns_here = 0;
        for e in &t.events {
            match &e.kind {
                EventKind::TurnStarted {} => turns_here += 1,
                EventKind::ModelCalled {
                    tokens_in,
                    tokens_out,
                    cached,
                    ms,
                    ..
                } => {
                    s.model_calls += 1;
                    s.tokens_in += tokens_in;
                    s.tokens_out += tokens_out;
                    s.cached += cached;
                    s.model_ms += ms;
                }
                EventKind::Error { .. } => s.errors += 1,
                _ => {}
            }
        }
        s.turns += turns_here;
        if turns_here > 0 {
            s.tasks += 1;
        }

        let cs = calls(t);
        s.tool_calls += cs.len() as u64;
        for c in &cs {
            let ts = tools.entry(c.tool.clone()).or_insert_with(|| ToolStat {
                tool: c.tool.clone(),
                ..Default::default()
            });
            ts.calls += 1;
            ts.total_ms += c.ms;
            ts.max_ms = ts.max_ms.max(c.ms);
            if c.ok == Some(false) {
                ts.errors += 1;
                s.errors += 1;
            }
        }
        for w in cs.windows(2) {
            if w[0].ok == Some(false) {
                *retries
                    .entry((w[0].tool.clone(), w[1].tool.clone()))
                    .or_default() += 1;
            }
        }
        for turn in calls_by_turn(t, &cs) {
            for n in 2..=3 {
                for w in turn.windows(n) {
                    *grams.entry(w.to_vec()).or_default() += 1;
                }
            }
        }

        let called_after = |seq: Seq, name: &str| cs.iter().any(|c| c.seq > seq && c.tool == name);
        for e in &t.events {
            if let EventKind::ToolSearched { found, .. } = &e.kind {
                s.searches += 1;
                if found.iter().any(|f| called_after(e.seq, f)) {
                    s.search_hits += 1;
                }
                for f in found.iter().filter(|f| !called_after(e.seq, f)) {
                    *unused.entry(f.clone()).or_default() += 1;
                }
            }
        }
    }

    s.calls_per_turn = ratio(s.tool_calls, s.turns);
    s.calls_per_task = ratio(s.tool_calls, s.tasks);
    s.cache_hit_rate = ratio(s.cached, s.tokens_in);
    s.search_hit_rate = ratio(s.search_hits, s.searches);
    s.tools = tools
        .into_values()
        .map(|mut t| {
            t.error_rate = ratio(t.errors, t.calls);
            t.mean_ms = ratio(t.total_ms, t.calls);
            t
        })
        .collect();
    s.tools
        .sort_by(|a, b| b.calls.cmp(&a.calls).then(a.tool.cmp(&b.tool)));
    s.ngrams = top(grams.into_iter().filter(|(_, c)| *c > 1))
        .into_iter()
        .map(|(tools, count)| NGram { tools, count })
        .collect();
    s.retries = top(retries.into_iter())
        .into_iter()
        .map(|((failed, next), count)| Retry {
            failed,
            next,
            count,
        })
        .collect();
    s.searched_unused = top(unused.into_iter())
        .into_iter()
        .map(|(name, count)| Count { name, count })
        .collect();
    s
}

/// The tool names called in each turn, in order.  Calls before the first
/// turn starts count as a turn of their own.
fn calls_by_turn(t: &Trace, cs: &[Call]) -> Vec<Vec<String>> {
    let starts: Vec<Seq> = t
        .events
        .iter()
        .filter(|e| matches!(e.kind, EventKind::TurnStarted {}))
        .map(|e| e.seq)
        .collect();
    let mut turns: Vec<Vec<String>> = vec![Vec::new(); starts.len() + 1];
    for c in cs {
        let i = starts.partition_point(|&s| s < c.seq);
        turns[i].push(c.tool.clone());
    }
    turns
}

/// The `TOP` most frequent entries, ties broken by key so output is stable.
fn top<K: Ord>(it: impl Iterator<Item = (K, u64)>) -> Vec<(K, u64)> {
    let mut v: Vec<(K, u64)> = it.collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v.truncate(TOP);
    v
}

pub fn ratio(a: u64, b: u64) -> f64 {
    if b == 0 { 0.0 } else { a as f64 / b as f64 }
}

pub fn pct(r: f64) -> String {
    format!("{:.0}%", r * 100.0)
}

pub fn render_stats(s: &Stats) -> String {
    let mut o = String::new();
    let _ = writeln!(
        o,
        "sessions {}  tasks {}  turns {}  model calls {}  tool calls {}  errors {}",
        s.sessions, s.tasks, s.turns, s.model_calls, s.tool_calls, s.errors
    );
    let _ = writeln!(
        o,
        "calls/turn {:.1}  calls/task {:.1}  wall {}  model time {}",
        s.calls_per_turn,
        s.calls_per_task,
        human_ms(s.wall_ms),
        human_ms(s.model_ms)
    );
    let _ = writeln!(
        o,
        "tokens in {}  out {}  cached {}  cache hit {}",
        s.tokens_in,
        s.tokens_out,
        s.cached,
        pct(s.cache_hit_rate)
    );
    if s.searches > 0 {
        let _ = writeln!(
            o,
            "searches {}  hit {} ({})",
            s.searches,
            s.search_hits,
            pct(s.search_hit_rate)
        );
    }
    if !s.tools.is_empty() {
        let _ = writeln!(o, "\ntools (calls  errors  mean  max)");
        for t in &s.tools {
            let _ = writeln!(
                o,
                "  {:<20} {:>5}  {:>4} {:>4}  {:>7}  {:>7}",
                t.tool,
                t.calls,
                t.errors,
                pct(t.error_rate),
                human_ms(t.mean_ms.round() as u64),
                human_ms(t.max_ms)
            );
        }
    }
    if !s.ngrams.is_empty() {
        let _ = writeln!(o, "\ncommon sequences");
        for g in &s.ngrams {
            let _ = writeln!(o, "  {:>4}x  {}", g.count, g.tools.join(" > "));
        }
    }
    if !s.retries.is_empty() {
        let _ = writeln!(o, "\nafter a failure");
        for r in &s.retries {
            let _ = writeln!(o, "  {:>4}x  {} failed > {}", r.count, r.failed, r.next);
        }
    }
    if !s.searched_unused.is_empty() {
        let _ = writeln!(o, "\nsearched but unused");
        for c in &s.searched_unused {
            let _ = writeln!(o, "  {:>4}x  {}", c.count, c.name);
        }
    }
    o
}

/// One line per session for `thumbs trace ls`.
pub fn render_list(list: &[crate::SessionSummary]) -> String {
    let mut o = String::new();
    for s in list {
        let started = s.started.get(..19).unwrap_or(&s.started).replace('T', " ");
        let _ = writeln!(
            o,
            "{:<14} {started}  {:>3} turns {:>4} calls {:>7}  {}",
            s.session,
            s.turns,
            s.tool_calls,
            human_ms(s.wall_ms),
            s.title
        );
    }
    o
}
