//! A session and its loop (rule 12): one inbox, read before every model call,
//! an urgent message cutting off the call in flight, tools run concurrently,
//! and slow ones handed back as jobs.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use thumbs_proto::{
    Event, EventKind, Seq, ServerMsg, SessionId, SessionInfo, SessionState, ToolSpec,
};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

use crate::config::{Loading, Scope, SessionConfig};
use crate::model::{ChatMessage, ChatRequest, Model, Role, ToolCall, Usage};
use crate::node::{Check, Node};
use crate::search::TOOL_CALL;
use crate::tool::ToolResult;
use crate::trace::{Blobs, TraceFile, now_rfc3339};

/// Something for the session to read before its next model call.
pub(crate) struct InboxMsg {
    pub from: String,
    pub text: String,
    pub urgent: bool,
    /// The `inbox.received` event, so what it causes can point back to it.
    pub seq: Seq,
    /// A quiet message joins the conversation without starting a turn, such
    /// as a registry change the session may care about.
    pub quiet: bool,
    /// For a registry change: the tool, so sessions that never saw it skip it.
    pub tool: Option<String>,
}

/// The event kinds a client asked for, all when `None`.
pub(crate) type Filter = Arc<Mutex<Option<HashSet<String>>>>;

pub(crate) struct Subscriber {
    pub conn: u64,
    pub tx: UnboundedSender<ServerMsg>,
    pub filter: Filter,
}

impl Subscriber {
    /// False once the client has gone, so the bus can drop it.
    fn send(&self, e: &Event) -> bool {
        let wanted = self
            .filter
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|f| f.contains(e.kind.name()));
        !wanted || self.tx.send(ServerMsg::Event(e.clone())).is_ok()
    }
}

#[derive(Default)]
struct Bus {
    last: Seq,
    log: Vec<Event>,
    subs: Vec<Subscriber>,
}

pub(crate) struct Session {
    pub id: SessionId,
    pub cwd: PathBuf,
    pub parent: Option<SessionId>,
    pub name: Option<String>,
    pub created_at: String,
    pub config: SessionConfig,
    pub model: Result<Arc<dyn Model>, String>,
    /// The tool list, fixed at open (rule 11).
    pub loaded: Vec<ToolSpec>,
    pub blobs: Blobs,
    bus: Mutex<Bus>,
    trace: TraceFile,
    inbox: UnboundedSender<InboxMsg>,
    working: AtomicBool,
    turn: AtomicU64,
    jobs: AtomicU64,
    cancel: Mutex<CancellationToken>,
    /// Tool name to the turn a search found it in.
    found: Mutex<HashMap<String, u64>>,
    /// Every call this turn, as name, normalized arguments and a hash of
    /// its result, and how many times each came out exactly that way.
    seen: Mutex<HashMap<(String, String, u64), u32>>,
    /// Failures in a row this turn, by tool, since its last success.
    streak: Mutex<HashMap<String, u32>>,
}

pub(crate) struct SessionParts {
    pub id: SessionId,
    pub cwd: PathBuf,
    pub parent: Option<SessionId>,
    pub name: Option<String>,
    pub config: SessionConfig,
    pub model: Result<Arc<dyn Model>, String>,
    pub loaded: Vec<ToolSpec>,
    pub system: String,
    pub blobs: Blobs,
    pub trace: TraceFile,
    /// A resumed session's old events and rebuilt conversation.
    pub history: Option<(Vec<Event>, Vec<ChatMessage>)>,
}

#[derive(Default)]
struct Tally {
    steps: u32,
    tokens_in: u64,
    tokens_out: u64,
    cached: u64,
}

impl Tally {
    fn add(&mut self, u: &Usage) {
        self.tokens_in += u.prompt;
        self.tokens_out += u.completion;
        self.cached += u.cached;
    }
}

enum Step {
    /// Call the model again; the seq is what caused the next call.
    Again(Seq),
    Done(Seq, String),
    Stop(Seq, &'static str),
}

impl Session {
    pub fn start(p: SessionParts, node: Weak<Node>) -> Arc<Session> {
        let (tx, rx) = mpsc::unbounded_channel();
        let (log, mut convo) = p.history.unwrap_or_default();
        if convo.is_empty() {
            convo.push(ChatMessage::new(Role::System, p.system));
        }
        let bus = Bus {
            last: log.iter().map(|e| e.seq).max().unwrap_or(0),
            log,
            subs: Vec::new(),
        };
        let s = Arc::new(Session {
            id: p.id,
            cwd: p.cwd,
            parent: p.parent,
            name: p.name,
            created_at: now_rfc3339(),
            config: p.config,
            model: p.model,
            loaded: p.loaded,
            blobs: p.blobs,
            bus: Mutex::new(bus),
            trace: p.trace,
            inbox: tx,
            working: AtomicBool::new(false),
            turn: AtomicU64::new(0),
            jobs: AtomicU64::new(0),
            cancel: Mutex::new(CancellationToken::new()),
            found: Mutex::new(HashMap::new()),
            seen: Mutex::new(HashMap::new()),
            streak: Mutex::new(HashMap::new()),
        });
        tokio::spawn(s.clone().run(node, rx, convo));
        s
    }

    /// Every event goes through here: numbered, traced, kept for replay and
    /// sent to each subscriber, all under one lock so every client sees the
    /// same order (rule 4).  Deltas reuse the last seq and aren't traced.
    pub fn emit(&self, parent: Option<Seq>, kind: EventKind) -> Seq {
        let mut bus = self.bus.lock().unwrap();
        let traced = kind.traced();
        if traced {
            bus.last += 1;
        }
        let ev = Event {
            seq: bus.last,
            parent,
            session: self.id.clone(),
            at: now_rfc3339(),
            kind,
        };
        if traced {
            self.trace.write(&ev);
        }
        bus.subs.retain(|s| s.send(&ev));
        let seq = ev.seq;
        if traced {
            bus.log.push(ev);
        }
        seq
    }

    /// Replays from `from`, sends `live`, then streams, with no gap or
    /// repeat because the bus lock is held across all three.
    pub fn attach(&self, sub: Subscriber, from: Seq) {
        let mut bus = self.bus.lock().unwrap();
        bus.subs.retain(|s| s.conn != sub.conn);
        let start = (from.saturating_sub(1) as usize).min(bus.log.len());
        for e in &bus.log[start..] {
            sub.send(e);
        }
        let _ = sub.tx.send(ServerMsg::Live {
            session: self.id.clone(),
            seq: bus.last,
        });
        bus.subs.push(sub);
    }

    pub fn detach(&self, conn: u64) {
        self.bus.lock().unwrap().subs.retain(|s| s.conn != conn);
    }

    pub fn events(&self) -> Vec<Event> {
        self.bus.lock().unwrap().log.clone()
    }

    pub fn info(&self) -> SessionInfo {
        SessionInfo {
            id: self.id.clone(),
            cwd: self.cwd.display().to_string(),
            model: self.config.model.model.clone(),
            state: if self.working.load(Ordering::SeqCst) {
                SessionState::Working
            } else {
                SessionState::Idle
            },
            parent: self.parent.clone(),
            name: self.name.clone(),
            created_at: self.created_at.clone(),
            last_seq: self.bus.lock().unwrap().last,
        }
    }

    /// How this session signs messages to other sessions.
    pub fn label(&self) -> String {
        format!("agent:{}", self.name.as_deref().unwrap_or(&self.id))
    }

    pub fn post(&self, from: &str, text: &str, urgent: bool, parent: Option<Seq>) -> Seq {
        let seq = self.emit(
            parent,
            EventKind::InboxReceived {
                from: from.into(),
                text: text.into(),
                urgent,
            },
        );
        let _ = self.inbox.send(InboxMsg {
            from: from.into(),
            text: text.into(),
            urgent,
            seq,
            quiet: false,
            tool: None,
        });
        seq
    }

    pub fn note_tool_change(&self, tool: &str, text: String) {
        let _ = self.inbox.send(InboxMsg {
            from: "registry".into(),
            text,
            urgent: false,
            seq: 0,
            quiet: true,
            tool: Some(tool.into()),
        });
    }

    pub fn cancel(&self) {
        self.cancel.lock().unwrap().cancel();
    }

    pub fn has_tool_call(&self) -> bool {
        self.loaded.iter().any(|t| t.name == TOOL_CALL)
    }

    pub fn is_loaded(&self, name: &str) -> bool {
        self.loaded.iter().any(|t| t.name == name)
    }

    pub fn mark_found(&self, names: &[String]) {
        let turn = self.turn.load(Ordering::SeqCst);
        let mut found = self.found.lock().unwrap();
        for n in names {
            found.insert(n.clone(), turn);
        }
    }

    /// Whether a search found `name` recently enough for the session's scope.
    pub fn has_found(&self, name: &str) -> bool {
        let turn = self.turn.load(Ordering::SeqCst);
        self.found
            .lock()
            .unwrap()
            .get(name)
            .is_some_and(|t| self.config.tools.scope == Scope::Session || *t == turn)
    }

    /// Counts a call and its result: how many times this turn the same
    /// call has now come back the same way.  Arguments are compared as parsed
    /// JSON, so key order and spacing don't hide a repeat, and the result is
    /// part of the key, so rerunning the tests after a change isn't one.
    fn note_call(&self, call: &ToolCall, result: &ToolResult) -> u32 {
        use std::hash::{Hash, Hasher};
        let args = serde_json::from_str::<serde_json::Value>(&call.arguments)
            .map(|v| v.to_string())
            .unwrap_or_else(|_| call.arguments.clone());
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (result.ok, &result.content).hash(&mut h);
        let mut seen = self.seen.lock().unwrap();
        let n = seen
            .entry((call.name.clone(), args, h.finish()))
            .or_insert(0);
        *n += 1;
        *n
    }

    /// Counts a tool's failures in a row this turn; a success resets them.
    fn note_streak(&self, name: &str, ok: bool) -> u32 {
        let mut streak = self.streak.lock().unwrap();
        let n = streak.entry(name.to_string()).or_insert(0);
        *n = if ok { 0 } else { *n + 1 };
        *n
    }

    /// Native calls go to the tool list, plus found tools when `loading = list`
    /// put them there.
    pub fn can_call_directly(&self, name: &str) -> bool {
        self.is_loaded(name) || (self.config.tools.loading == Loading::List && self.has_found(name))
    }

    fn request_tools(&self, node: &Node) -> Vec<ToolSpec> {
        let mut tools = self.loaded.clone();
        if self.config.tools.loading == Loading::List {
            let found: Vec<String> = self.found.lock().unwrap().keys().cloned().collect();
            let mut extra: Vec<ToolSpec> = found
                .iter()
                .filter(|n| !self.is_loaded(n) && self.has_found(n))
                .filter_map(|n| node.registry().get(n).map(|e| e.spec))
                .collect();
            extra.sort_by(|a, b| a.name.cmp(&b.name));
            tools.extend(extra);
        }
        tools
    }

    async fn run(
        self: Arc<Self>,
        node: Weak<Node>,
        mut inbox: UnboundedReceiver<InboxMsg>,
        mut convo: Vec<ChatMessage>,
    ) {
        let mut pending: Vec<InboxMsg> = Vec::new();
        loop {
            while !pending.iter().any(|m| !m.quiet) {
                match inbox.recv().await {
                    Some(m) => pending.push(m),
                    None => return,
                }
            }
            let Some(node) = node.upgrade() else { return };
            self.turn(&node, &mut convo, &mut pending, &mut inbox).await;
        }
    }

    /// Adds an inbox message to the conversation, tagged with its sender.
    /// Back-to-back user messages merge, because some chat templates reject
    /// two user turns in a row.
    fn absorb(&self, convo: &mut Vec<ChatMessage>, m: InboxMsg) {
        if let Some(t) = &m.tool
            && !self.is_loaded(t)
            && !self.has_found(t)
        {
            return;
        }
        let text = if m.from == "user" {
            m.text
        } else {
            format!("[from {}] {}", m.from, m.text)
        };
        match convo.last_mut() {
            Some(last) if last.role == Role::User => {
                last.content.push_str("\n\n");
                last.content.push_str(&text);
            }
            _ => convo.push(ChatMessage::new(Role::User, text)),
        }
    }

    async fn turn(
        self: &Arc<Self>,
        node: &Arc<Node>,
        convo: &mut Vec<ChatMessage>,
        pending: &mut Vec<InboxMsg>,
        inbox: &mut UnboundedReceiver<InboxMsg>,
    ) {
        let token = CancellationToken::new();
        *self.cancel.lock().unwrap() = token.clone();
        self.turn.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().clear();
        self.streak.lock().unwrap().clear();
        self.working.store(true, Ordering::SeqCst);
        let t0 = Instant::now();
        let first = pending.iter().find(|m| !m.quiet).map(|m| m.seq);
        let mut cause = self.emit(first, EventKind::TurnStarted {});
        let mut tally = Tally::default();
        let mut text = String::new();
        let reason = loop {
            while let Ok(m) = inbox.try_recv() {
                pending.push(m);
            }
            for m in pending.drain(..) {
                if tally.steps > 0 && !m.quiet {
                    cause = m.seq;
                }
                self.absorb(convo, m);
            }
            if token.is_cancelled() {
                break "cancelled";
            }
            if tally.steps >= self.config.max_steps {
                break "max_steps";
            }
            tally.steps += 1;
            match self
                .step(node, convo, pending, inbox, &token, cause, &mut tally)
                .await
            {
                Step::Again(seq) => cause = seq,
                Step::Done(seq, t) => {
                    cause = seq;
                    text = t;
                    break "done";
                }
                Step::Stop(seq, why) => {
                    cause = seq;
                    break why;
                }
            }
        };
        self.emit(
            Some(cause),
            EventKind::TurnEnded {
                reason: reason.into(),
                ms: t0.elapsed().as_millis() as u64,
                steps: tally.steps,
                tokens_in: tally.tokens_in,
                tokens_out: tally.tokens_out,
                cached: tally.cached,
            },
        );
        self.working.store(false, Ordering::SeqCst);
        if let Some(parent) = self.parent.as_deref().and_then(|p| node.session(p)) {
            let reply = if text.is_empty() {
                format!("(turn ended: {reason}, no reply)")
            } else {
                text
            };
            parent.post(&self.label(), &reply, false, None);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn step(
        self: &Arc<Self>,
        node: &Arc<Node>,
        convo: &mut Vec<ChatMessage>,
        pending: &mut Vec<InboxMsg>,
        inbox: &mut UnboundedReceiver<InboxMsg>,
        token: &CancellationToken,
        cause: Seq,
        tally: &mut Tally,
    ) -> Step {
        let model = match &self.model {
            Ok(m) => m.clone(),
            Err(e) => {
                let message =
                    format!("no model: {e}. Fix [model] in the config and open a new session.");
                return Step::Stop(
                    self.emit(Some(cause), EventKind::Error { message }),
                    "error",
                );
            }
        };
        let req = ChatRequest {
            messages: convo.clone(),
            tools: self.request_tools(node),
        };
        let t0 = Instant::now();
        let mut partial = String::new();
        let outcome = {
            let me = self.clone();
            let mut on_delta = |d: &str| {
                partial.push_str(d);
                me.emit(Some(cause), EventKind::TextDelta { text: d.into() });
            };
            let fut = model.complete(&req, &mut on_delta);
            tokio::pin!(fut);
            loop {
                tokio::select! {
                    r = &mut fut => break Some(r),
                    _ = token.cancelled() => return Step::Stop(cause, "cancelled"),
                    Some(m) = inbox.recv() => {
                        let urgent = m.urgent;
                        pending.push(m);
                        if urgent {
                            break None;
                        }
                    }
                }
            }
        };
        let ms = t0.elapsed().as_millis() as u64;
        let req_blob = self
            .blobs
            .put(&serde_json::to_vec(&req).unwrap_or_default());
        let resp = match outcome {
            None => {
                let seq = self.emit(
                    Some(cause),
                    EventKind::ModelCalled {
                        model: model.name(),
                        req: req_blob,
                        resp: self.blobs.put(partial.as_bytes()),
                        tokens_in: 0,
                        tokens_out: 0,
                        cached: 0,
                        ms,
                        ttft_ms: 0,
                        finish: "interrupted".into(),
                    },
                );
                return Step::Again(seq);
            }
            Some(Err(e)) => {
                let message = format!("model call failed: {e:#}");
                return Step::Stop(
                    self.emit(Some(cause), EventKind::Error { message }),
                    "error",
                );
            }
            Some(Ok(r)) => r,
        };
        tally.add(&resp.usage);
        let mc = self.emit(
            Some(cause),
            EventKind::ModelCalled {
                model: model.name(),
                req: req_blob,
                resp: self
                    .blobs
                    .put(&serde_json::to_vec(&resp).unwrap_or_default()),
                tokens_in: resp.usage.prompt,
                tokens_out: resp.usage.completion,
                cached: resp.usage.cached,
                ms,
                ttft_ms: resp.ttft_ms,
                finish: resp.finish.clone(),
            },
        );
        let mut calls = resp.tool_calls.clone();
        for (i, c) in calls.iter_mut().enumerate() {
            if c.id.is_empty() {
                c.id = format!("call_{mc}_{i}");
            }
        }
        convo.push(ChatMessage {
            role: Role::Assistant,
            content: resp.text.clone(),
            tool_calls: calls.clone(),
            tool_call_id: None,
        });
        let mut last = mc;
        if !resp.text.is_empty() {
            let msg = EventKind::Message {
                role: "assistant".into(),
                text: resp.text.clone(),
                from: None,
            };
            last = self.emit(Some(mc), msg);
        }
        if calls.is_empty() {
            return Step::Done(last, resp.text);
        }
        let (results, last, stop) = self
            .run_tools(node, mc, &calls, pending, inbox, token)
            .await;
        for (c, content) in calls.iter().zip(results) {
            convo.push(ChatMessage {
                role: Role::Tool,
                content,
                tool_calls: vec![],
                tool_call_id: Some(c.id.clone()),
            });
        }
        match stop {
            Some(why) => Step::Stop(last, why),
            None => Step::Again(last),
        }
    }

    /// Runs one step's tool calls at once.  Whatever hasn't finished by
    /// `job_after_ms`, or when an urgent message lands, becomes a job: the
    /// model hears "started job" now and gets the result in its inbox later.
    /// Also says whether the turn should stop: cancelled, or stuck repeating
    /// a call that keeps coming back the same.
    async fn run_tools(
        self: &Arc<Self>,
        node: &Arc<Node>,
        mc: Seq,
        calls: &[ToolCall],
        pending: &mut Vec<InboxMsg>,
        inbox: &mut UnboundedReceiver<InboxMsg>,
        token: &CancellationToken,
    ) -> (Vec<String>, Seq, Option<&'static str>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        for (i, c) in calls.iter().enumerate() {
            let (node, me, c, tx, cancel) = (
                node.clone(),
                self.clone(),
                c.clone(),
                tx.clone(),
                token.child_token(),
            );
            tokio::spawn(async move {
                let r = node
                    .run_call(
                        &me,
                        mc,
                        c.id.clone(),
                        &c.name,
                        &c.arguments,
                        Check::Loaded,
                        cancel,
                    )
                    .await;
                let _ = tx.send((i, r));
            });
        }
        drop(tx);
        let deadline = tokio::time::sleep(Duration::from_millis(self.config.job_after_ms));
        tokio::pin!(deadline);
        let mut results: Vec<Option<ToolResult>> = vec![None; calls.len()];
        let (mut last, mut left, mut cancelled) = (mc, calls.len(), false);
        while left > 0 {
            tokio::select! {
                Some((i, (r, seq))) = rx.recv() => {
                    results[i] = Some(r);
                    last = last.max(seq);
                    left -= 1;
                }
                _ = &mut deadline => break,
                _ = token.cancelled() => {
                    cancelled = true;
                    break;
                }
                Some(m) = inbox.recv() => {
                    let urgent = m.urgent;
                    pending.push(m);
                    if urgent {
                        break;
                    }
                }
            }
        }
        let limit = self.config.tool_output_limit;
        let g = &self.config.guards;
        let reached = |n: u32, at: u32| at > 0 && n >= at;
        let err = if self.config.error_prefix {
            "error: "
        } else {
            ""
        };
        let mut stuck = false;
        let mut jobs = HashMap::new();
        let mut out = Vec::with_capacity(calls.len());
        for (i, r) in results.into_iter().enumerate() {
            out.push(match r {
                Some(r) => {
                    let name = &calls[i].name;
                    let n = self.note_call(&calls[i], &r);
                    let streak = self.note_streak(name, r.ok);
                    stuck |= reached(n, g.stuck_after) || reached(streak, g.streak_stuck);
                    let text = truncate(&r.content, limit);
                    match (r.ok, g.repeats && n > 1) {
                        (true, false) => text,
                        (true, true) => SAME_AGAIN.to_string(),
                        (false, true) => format!("{err}{text}{REPEATED}"),
                        (false, false) if reached(streak, g.streak_note) => format!(
                            "{err}{text}\n[That is {streak} failed {name} calls in a row. Stop and \
                             look again at what you're changing, or take another approach.]"
                        ),
                        (false, false) => format!("{err}{text}"),
                    }
                }
                None if cancelled => "cancelled".to_string(),
                None => {
                    let job = format!("j{}", self.jobs.fetch_add(1, Ordering::SeqCst) + 1);
                    let tool = calls[i].name.clone();
                    let js = self.emit(Some(mc), EventKind::JobStarted { job: job.clone(), tool: tool.clone() });
                    last = last.max(js);
                    let note = format!(
                        "started job {job}: {tool} is still running. Its result will arrive as a message from job:{job}."
                    );
                    jobs.insert(i, (job, js, tool));
                    note
                }
            });
        }
        if !jobs.is_empty() {
            let me = self.clone();
            tokio::spawn(async move {
                while let Some((i, (r, _))) = rx.recv().await {
                    let Some((job, js, tool)) = jobs.remove(&i) else {
                        continue;
                    };
                    let jf = me.emit(
                        Some(js),
                        EventKind::JobFinished {
                            job: job.clone(),
                            ok: r.ok,
                        },
                    );
                    let how = if r.ok { "finished" } else { "failed" };
                    let text =
                        format!("job {job} ({tool}) {how}:\n{}", truncate(&r.content, limit));
                    me.post(&format!("job:{job}"), &text, false, Some(jf));
                }
            });
        }
        let stop = if cancelled {
            Some("cancelled")
        } else if stuck {
            Some("stuck")
        } else {
            None
        };
        (out, last, stop)
    }
}

/// Small models repeat a call word for word, a failing edit or a read of a
/// file that hasn't changed, and each repeat costs a whole model call on a
/// context that only grows.  The second time a call comes back the same way
/// the model is told so, and a repeated success isn't sent again in full.
/// After `guards.stuck_after` times the turn ends as "stuck": the model isn't
/// taking in what it gets back, and whoever drives the session can say
/// something new.  The same goes for one tool failing again and again with
/// small changes to its input, the way a model retries an edit whose oldText
/// it misremembers (`guards.streak_note` and `guards.streak_stuck`).
const REPEATED: &str = "\n[This exact call already failed the same way earlier in this turn. \
Don't repeat it: look again at what you're changing (read the file, run the command), or take \
another approach.]";
const SAME_AGAIN: &str = "[Same result as the last time you made this exact call this turn; \
nothing has changed since. Use what you already have, or do something different.]";

/// Cuts `s` to `limit` bytes on a char boundary, saying so.
pub fn truncate(s: &str, limit: usize) -> String {
    if s.len() <= limit {
        return s.to_string();
    }
    let mut cut = limit;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n[output truncated: showing the first {cut} of {} bytes]",
        &s[..cut],
        s.len()
    )
}

/// The start of `s`, for event previews.
pub fn preview(s: &str) -> String {
    const MAX: usize = 300;
    if s.len() <= MAX {
        return s.to_string();
    }
    let mut cut = MAX;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}...", &s[..cut])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_notes_the_cut() {
        assert_eq!(truncate("short", 10), "short");
        let t = truncate("héllo world", 2);
        assert!(t.starts_with("h\n[output truncated"));
        assert!(t.contains("of 12 bytes"));
    }
}
