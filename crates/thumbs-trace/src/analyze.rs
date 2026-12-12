//! What a trace says: the tree, why a step happened, the calls it made, and
//! the patterns across many sessions (rules 14 and 15, goal 9).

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
        EventKind::Goal { title, new } => {
            format!("goal  {}{title}", if *new { "new: " } else { "" })
        }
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
        EventKind::SessionClosed { reason } => format!("session closed: {reason}"),
        EventKind::ScriptStep { what, text, .. } => format!("script {what}  {}", clip(text, 100)),
        EventKind::SecretAsked {
            connection, name, ..
        } => format!("secret asked  {connection} {name}"),
        EventKind::SecretSettled { ask, given } => {
            format!(
                "secret {ask} {}",
                if *given { "given" } else { "not given" }
            )
        }
        EventKind::ConfirmAsked {
            connection, what, ..
        } => format!("confirm asked  {connection} {what}"),
        EventKind::ConfirmSettled { ask, allowed } => {
            format!("{ask} {}", if *allowed { "allowed" } else { "refused" })
        }
        EventKind::Error { message } => format!("ERROR {}", clip(message, 100)),
        EventKind::VerifyRan {
            why,
            exit,
            passed,
            failed,
            score,
            best,
            ms,
            ..
        } => format!(
            "verify ({why})  exit={}  {passed} passed {failed} failed  score={score:.3} best={best:.3}  {}",
            exit.map_or("none".into(), |c| c.to_string()),
            human_ms(*ms)
        ),
        EventKind::FilesRestored { files, score, from } => {
            format!("restored {} ({from:.3} -> {score:.3})", files.join(", "))
        }
    }
}

/// `#41 call read@1 {...}`, the one-line form of an event.
pub fn line(e: &Event) -> String {
    format!("#{} {}", e.seq, describe(&e.kind))
}

/// How deep the tree view indents before it stops, so a long chain of
/// steps stays on screen.
const MAX_INDENT: usize = 16;

/// The session as a tree, each event under its parent.  A run of events
/// that each have one child (a turn's steps, mostly) stays at one depth;
/// only a branch indents, drawn with `├` and `└`, so a 200-step session
/// reads as a list with the forks showing instead of a staircase.  A
/// blank line separates trees with different roots, such as an urgent
/// message that arrived mid-turn, so a root never reads as a step.
pub fn render_tree(t: &Trace) -> String {
    let mut out = String::new();
    let mut seen = HashSet::new();
    for root in t.roots() {
        if !out.is_empty() && !seen.contains(&root.seq) {
            out.push('\n');
        }
        tree_lines(t, root.seq, "", "", &mut seen, &mut out);
    }
    if t.skipped > 0 {
        let _ = writeln!(out, "({} unreadable lines skipped)", t.skipped);
    }
    out
}

fn tree_lines(
    t: &Trace,
    seq: Seq,
    first: &str,
    rest: &str,
    seen: &mut HashSet<Seq>,
    out: &mut String,
) {
    let mut cur = seq;
    let mut pad = first;
    loop {
        let Some(e) = t.get(cur) else { return };
        if !seen.insert(cur) {
            return;
        }
        let _ = writeln!(out, "{pad}{}", line(e));
        pad = rest;
        let kids: Vec<Seq> = t
            .children(cur)
            .iter()
            .copied()
            .filter(|k| !seen.contains(k))
            .collect();
        match kids.as_slice() {
            [] => return,
            [only] => cur = *only,
            many => {
                let deep = rest.chars().count() / 2 >= MAX_INDENT;
                for (i, &k) in many.iter().enumerate() {
                    let last = i + 1 == many.len();
                    let (f, r) = match (deep, last) {
                        (true, _) => (rest.to_string(), rest.to_string()),
                        (false, true) => (format!("{rest}└ "), format!("{rest}  ")),
                        (false, false) => (format!("{rest}├ "), format!("{rest}│ ")),
                    };
                    tree_lines(t, k, &f, &r, seen, out);
                }
                return;
            }
        }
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
        for (k, v) in obj
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "kind" | "call_id"))
        {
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

/// Steps kept from each end of a long causal chain; the middle becomes one
/// summary line, so a small model reads the cause, not the whole session.
const WHY_HEAD: usize = 2;
const WHY_TAIL: usize = 5;

/// The chain as lines, root first.  A long chain keeps its first and last
/// few steps and folds the middle into one line counting what happened.
pub fn render_why(chain: &[&Event]) -> String {
    let mut out = String::new();
    let fold = chain.len() > WHY_HEAD + WHY_TAIL + 1;
    for (i, e) in chain.iter().enumerate() {
        if fold && i == WHY_HEAD {
            let mid = &chain[WHY_HEAD..chain.len() - WHY_TAIL];
            let _ = writeln!(out, "  … {}", fold_summary(mid));
        }
        if fold && i >= WHY_HEAD && i < chain.len() - WHY_TAIL {
            continue;
        }
        let mark = if i == 0 { "" } else { "└ " };
        let _ = writeln!(out, "{}{mark}{}", if i == 0 { "" } else { "  " }, line(e));
    }
    out
}

/// "14 steps: 6 model calls, 5 tool calls (bash FAIL, read, edit, write, bash)".
fn fold_summary(mid: &[&Event]) -> String {
    let models = mid
        .iter()
        .filter(|e| matches!(e.kind, EventKind::ModelCalled { .. }))
        .count();
    let mut tools = Vec::new();
    let mut failed: HashSet<&str> = HashSet::new();
    for e in mid {
        if let EventKind::ToolReturned {
            call_id, ok: false, ..
        } = &e.kind
        {
            failed.insert(call_id);
        }
    }
    for e in mid {
        if let EventKind::ToolCalled { call_id, tool, .. } = &e.kind {
            tools.push(if failed.contains(call_id.as_str()) {
                format!("{tool} FAIL")
            } else {
                tool.clone()
            });
        }
    }
    let mut s = format!("{} steps: {models} model calls", mid.len());
    if !tools.is_empty() {
        let shown = tools.len().min(12);
        let more = if tools.len() > shown {
            format!(", +{}", tools.len() - shown)
        } else {
            String::new()
        };
        let _ = write!(
            s,
            ", {} tool calls ({}{more})",
            tools.len(),
            tools[..shown].join(", ")
        );
    }
    s
}

/// Why `seq` happened, in words a small model can repeat: what the event
/// was, the message and turn behind it, the step that led to it, what came
/// before it in the turn, and, for a tool call, how it came out.
pub fn explain(t: &Trace, seq: Seq) -> anyhow::Result<String> {
    let chain = why(t, seq)?;
    let e = *chain.last().expect("why returns at least the event");
    let mut out = String::new();
    let _ = writeln!(out, "event: {}", line(e));
    let turns = turns(t);
    let turn = turns.iter().find(|tu| tu.contains(t, seq));
    if let Some(root) = chain.iter().find(|c| {
        matches!(
            c.kind,
            EventKind::InboxReceived { .. } | EventKind::Message { .. }
        )
    }) {
        let _ = writeln!(out, "because of: {}", line(root));
    }
    if let Some(tu) = turn {
        let _ = writeln!(
            out,
            "in turn {} (started by: {})",
            tu.n,
            clip(&tu.opener, 120)
        );
    }
    if let Some(p) = e.parent.and_then(|p| t.get(p)) {
        let _ = writeln!(out, "right after: {}", line(p));
    }
    if let EventKind::ToolCalled { call_id, .. } = &e.kind {
        let cs = calls(t);
        if let Some(tu) = turn {
            let before: Vec<String> = cs
                .iter()
                .filter(|c| c.seq < seq && tu.contains(t, c.seq))
                .map(Call::short)
                .collect();
            let _ = writeln!(
                out,
                "earlier calls this turn: {}",
                if before.is_empty() {
                    "none, it was the first".to_string()
                } else {
                    before.join(", ")
                }
            );
        }
        if let Some(c) = cs.iter().find(|c| &c.call_id == call_id && c.seq == seq) {
            let res = match c.ok {
                Some(true) => format!("ok in {}: {}", human_ms(c.ms), clip(&c.preview, 160)),
                Some(false) => {
                    format!("FAILED after {}: {}", human_ms(c.ms), clip(&c.preview, 200))
                }
                None => "no result yet".into(),
            };
            let _ = writeln!(out, "result: {res}");
            if let Some(via) = &c.via {
                let _ = writeln!(out, "called through: {via}");
            }
        }
    }
    let _ = writeln!(out, "cause chain:");
    for l in render_why(&chain).lines() {
        let _ = writeln!(out, "  {l}");
    }
    Ok(out)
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
    /// The tool whose call made this one, for calls made through
    /// `tool_call` or by another tool (rule 7).
    pub via: Option<String>,
    /// The seq of that tool's `tool.called`.
    pub caller: Option<Seq>,
}

impl Call {
    /// `bash`, or `bash FAIL`, for lists of calls.
    pub fn short(&self) -> String {
        match self.ok {
            Some(false) => format!("{} FAIL", self.tool),
            _ => self.tool.clone(),
        }
    }

    /// A call made by another tool rather than by the model.
    pub fn nested(&self) -> bool {
        self.via.is_some()
    }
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
                let (via, caller) = match e.parent.and_then(|p| t.get(p)) {
                    Some(Event {
                        seq,
                        kind: EventKind::ToolCalled { tool, .. },
                        ..
                    }) => (Some(tool.clone()), Some(*seq)),
                    _ => (None, None),
                };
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
                    via,
                    caller,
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
        // A failure carries its error on the same line, because "why did
        // it fail" is the next question and the answer is usually there.
        let why = if c.ok == Some(false) {
            format!("  -> {}", clip(&c.preview, 120))
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "#{:<5} {status} {:>7}  {}@{} {}{why}",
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
        let steps = model_steps(&cs);
        for w in steps.windows(2) {
            if w[0].ok == Some(false) {
                *retries
                    .entry((w[0].tool.clone(), w[1].tool.clone()))
                    .or_default() += 1;
            }
        }
        for turn in calls_by_turn(t, &steps) {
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

/// The calls the model made itself, in order, each named for the tool that
/// did the work: a `tool_call` that ran `grep` counts as `grep`, so
/// sequences read the same whether a tool was loaded or found by search.
pub fn model_steps(cs: &[Call]) -> Vec<Call> {
    cs.iter()
        .filter(|c| !c.nested())
        .map(|c| {
            let mut c = c.clone();
            if let Some(inner) = cs.iter().find(|n| n.caller == Some(c.seq)) {
                c.tool = inner.tool.clone();
                c.ok = inner.ok.or(c.ok);
            }
            c
        })
        .collect()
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

/// One turn: from its `turn.started` to its `turn.ended`, in trace order.
/// Turns are found by position rather than by parent, because the node
/// parents `turn.ended` on the turn's last step, and an urgent message
/// starts a new branch of the tree in the middle of a turn.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Turn {
    /// 1-based.
    pub n: usize,
    pub started: Seq,
    pub ended: Option<Seq>,
    /// Positions in [`Trace::events`] of `turn.started` and of
    /// `turn.ended`, or of the last event while the turn runs.
    pub first: usize,
    pub last: usize,
    /// What started it, usually the user's message.
    pub opener: String,
    pub opener_from: String,
    /// `None` while it runs.
    pub reason: Option<String>,
    pub ms: u64,
    pub steps: u64,
    pub model_calls: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cached: u64,
    pub model_ms: u64,
    /// Time inside calls the model made; calls those calls made are inside it.
    pub tool_ms: u64,
    pub calls: u64,
    pub failed: u64,
    /// Messages that arrived during the turn, urgent or not.
    pub steers: u64,
    /// The last thing the assistant said.
    pub answer: String,
}

impl Turn {
    pub fn contains(&self, t: &Trace, seq: Seq) -> bool {
        t.index_of(seq)
            .is_some_and(|i| i >= self.first && i <= self.last)
    }
}

pub fn turns(t: &Trace) -> Vec<Turn> {
    let mut out: Vec<Turn> = Vec::new();
    let mut open = false;
    let mut last_msg: Option<(String, String)> = None;
    for (i, e) in t.events.iter().enumerate() {
        if let EventKind::TurnStarted {} = e.kind {
            let (from, text) = match e.parent.and_then(|p| t.get(p)).map(|p| &p.kind) {
                Some(EventKind::InboxReceived { from, text, .. }) => (from.clone(), text.clone()),
                Some(EventKind::Message { role, text, from }) => {
                    (from.clone().unwrap_or_else(|| role.clone()), text.clone())
                }
                _ => last_msg.clone().unwrap_or_default(),
            };
            out.push(Turn {
                n: out.len() + 1,
                started: e.seq,
                first: i,
                last: i,
                opener: text,
                opener_from: from,
                ..Default::default()
            });
            open = true;
            continue;
        }
        if !open {
            if let EventKind::InboxReceived { from, text, .. } = &e.kind {
                last_msg = Some((from.clone(), text.clone()));
            }
            continue;
        }
        let tu = out.last_mut().expect("open implies a turn");
        tu.last = i;
        match &e.kind {
            EventKind::ModelCalled {
                tokens_in,
                tokens_out,
                cached,
                ms,
                ..
            } => {
                tu.model_calls += 1;
                tu.tokens_in += tokens_in;
                tu.tokens_out += tokens_out;
                tu.cached += cached;
                tu.model_ms += ms;
            }
            EventKind::ToolCalled { .. } => tu.calls += 1,
            EventKind::ToolReturned { ok, ms, .. } => {
                if !ok {
                    tu.failed += 1;
                }
                let nested = e
                    .parent
                    .and_then(|p| t.get(p))
                    .and_then(|c| c.parent)
                    .and_then(|gp| t.get(gp))
                    .is_some_and(|gp| matches!(gp.kind, EventKind::ToolCalled { .. }));
                if !nested {
                    tu.tool_ms += ms;
                }
            }
            EventKind::InboxReceived { .. } => tu.steers += 1,
            EventKind::Message { role, text, .. } if role == "assistant" => {
                tu.answer = text.clone()
            }
            EventKind::TurnEnded {
                reason, ms, steps, ..
            } => {
                tu.ended = Some(e.seq);
                tu.reason = Some(reason.clone());
                tu.ms = *ms;
                tu.steps = u64::from(*steps);
                open = false;
            }
            _ => {}
        }
    }
    for tu in &mut out {
        if tu.ended.is_none() {
            tu.steps = tu.model_calls;
            if let (Some(a), Some(b)) = (
                crate::time::parse_ms(&t.events[tu.first].at),
                crate::time::parse_ms(&t.events[tu.last].at),
            ) {
                tu.ms = (b - a).max(0) as u64;
            }
        }
    }
    out
}

/// Calls listed per turn in the summary before the rest are counted.
const SUMMARY_CALLS: usize = 40;

/// A session told as a short story: the totals, then each turn with what
/// started it, every call (failures with their error), searches, steers
/// and the answer.  This is what an agent reads to answer questions about
/// what it did, so every line is one fact with the seq to look closer.
pub fn render_summary(t: &Trace) -> String {
    let sum = crate::read::summarize(t);
    let cs = calls(t);
    let failed = cs.iter().filter(|c| c.ok == Some(false)).count();
    let mut o = String::new();
    let _ = writeln!(
        o,
        "session {}  model {}  cwd {}",
        t.session,
        if sum.model.is_empty() {
            "?"
        } else {
            &sum.model
        },
        sum.cwd
    );
    if let Some(p) = &sum.parent {
        let _ = writeln!(o, "subagent of session {p}");
    }
    let _ = writeln!(
        o,
        "{}, {} model calls, {} tool calls ({} failed), tokens in {} ({} cached), out {}, {}",
        if sum.turns == 1 {
            "1 turn".to_string()
        } else {
            format!("{} turns", sum.turns)
        },
        sum.model_calls,
        cs.len(),
        failed,
        sum.tokens_in,
        pct(ratio(sum.cached, sum.tokens_in)),
        sum.tokens_out,
        human_ms(sum.wall_ms)
    );
    let mut by_id: HashMap<&str, &Call> = HashMap::new();
    for c in &cs {
        by_id.insert(c.call_id.as_str(), c);
    }
    for tu in turns(t) {
        let _ = writeln!(
            o,
            "\nturn {}  {}  {} steps  {}",
            tu.n,
            tu.reason.as_deref().unwrap_or("not ended"),
            tu.steps,
            human_ms(tu.ms)
        );
        if !tu.opener.is_empty() {
            let _ = writeln!(o, "  {}: {}", tu.opener_from, clip(&tu.opener, 200));
        }
        let mut shown = 0;
        let mut hidden = 0;
        for e in &t.events[tu.first..=tu.last] {
            let text = match &e.kind {
                EventKind::ToolCalled { call_id, .. } => {
                    let Some(c) = by_id.get(call_id.as_str()) else {
                        continue;
                    };
                    if shown >= SUMMARY_CALLS {
                        hidden += 1;
                        continue;
                    }
                    shown += 1;
                    let status = match c.ok {
                        Some(true) => "ok".to_string(),
                        Some(false) => format!("FAIL: {}", clip(&c.preview, 140)),
                        None => "running".into(),
                    };
                    let via = c
                        .via
                        .as_deref()
                        .map(|v| format!(" (via {v})"))
                        .unwrap_or_default();
                    format!("call {}{via} {}  {status}", c.tool, clip(&c.args, 90))
                }
                EventKind::ToolSearched {
                    looking_for, found, ..
                } => {
                    let used: Vec<&str> = found
                        .iter()
                        .filter(|f| cs.iter().any(|c| c.seq > e.seq && &c.tool == *f))
                        .map(String::as_str)
                        .collect();
                    format!(
                        "search \"{}\" found {} tools ({}), used: {}",
                        clip(looking_for, 60),
                        found.len(),
                        clip(&found.join(", "), 80),
                        if used.is_empty() {
                            "none".into()
                        } else {
                            used.join(", ")
                        }
                    )
                }
                EventKind::InboxReceived { from, text, urgent } => format!(
                    "{} from {from}: {}",
                    if *urgent { "urgent message" } else { "message" },
                    clip(text, 140)
                ),
                EventKind::ModelCalled { finish, .. } if finish == "interrupted" => {
                    "model call interrupted".into()
                }
                EventKind::AgentSpawned { name, session } => {
                    format!("spawned subagent {name} (session {session})")
                }
                EventKind::Ask { text } => format!("asked the user: {}", clip(text, 140)),
                EventKind::Error { message } => format!("ERROR {}", clip(message, 160)),
                _ => continue,
            };
            let _ = writeln!(o, "  #{} {text}", e.seq);
        }
        if hidden > 0 {
            let _ = writeln!(
                o,
                "  ... {hidden} more calls (trace_show calls=true lists them all)"
            );
        }
        if !tu.answer.is_empty() {
            let _ = writeln!(o, "  answer: {}", clip(&tu.answer, 240));
        }
    }
    o
}
