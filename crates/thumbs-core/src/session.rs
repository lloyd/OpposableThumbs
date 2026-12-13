//! A session and its loop (rule 12): one inbox, read before every model call,
//! an urgent message cutting off the call in flight, tools run concurrently,
//! and slow ones handed back as jobs.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use thumbs_proto::{
    Event, EventKind, Seq, ServerMsg, SessionId, SessionInfo, SessionState, ToolSpec, Work,
};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

use crate::config::{Loading, OnLength, Reasoning, Scope, SessionConfig};
use crate::model::{ChatMessage, ChatRequest, Model, Role, ToolCall, Usage};
use crate::node::{Check, Node};
use crate::search::TOOL_CALL;
use crate::tool::{Effect, FILE_TOOLS, ToolResult};
use crate::trace::{Blobs, TraceFile, now_rfc3339};
use crate::verify::{self, Track};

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
    /// its result: how many times each came out exactly that way, how many
    /// of those in a row with no file changed between, and `changes` at the
    /// last of them.
    seen: Mutex<HashMap<CallKey, (u32, u32, u64)>>,
    /// This turn's reads that worked, by name and normalized arguments, since
    /// the last call that may have written (`tools.cache_reads`).
    pub(crate) reads: Mutex<HashMap<ReadKey, crate::tool::ToolResult>>,
    /// One lock per read key, so two scripts making the same read at once
    /// make it once: the second waits and takes the first's result.
    /// Results kept whole when only their start went to the model; `r1` is
    /// the first (`tools.keep_big_results`).
    pub(crate) kept: Mutex<Vec<String>>,
    pub(crate) reading: Mutex<HashMap<ReadKey, Arc<tokio::sync::Mutex<()>>>>,
    /// Failures in a row this turn, by tool, since its last success, and
    /// `changes` when the first of them came back.
    streak: Mutex<HashMap<String, (u32, u64)>>,
    /// Reads this turn by tool, for the note that a list may do it in one.
    fanout: Mutex<HashMap<String, u32>>,
    /// The goal the last turn worked toward, by name.
    goal: Mutex<Option<String>>,
    /// Calls that changed or may have changed files, so a guard can tell
    /// whether anything moved since a failure.
    changes: AtomicU64,
    /// Where in the conversation the current turn began: `reasoning = turn`
    /// sends back thinking from there on.
    turn_from: AtomicUsize,
    /// Turns, steps and tokens spent in finished turns, against the budget.
    spent: Mutex<(u32, u32, u64)>,
    opened: Instant,
    /// Set once the session is closed; it runs no more turns.
    closed: AtomicBool,
    /// A caller waiting on this session's next reply, which goes there
    /// instead of to the parent's inbox (`Host::ask_agent`).
    answer: Mutex<Option<tokio::sync::oneshot::Sender<String>>>,
}

/// A call as tool name, normalized arguments and a hash of its result.
type CallKey = (String, String, u64);

/// A finished call's `ok` and effect, or None for one that became a job.
type Outcome = Option<(bool, Effect)>;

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
    /// Whether this turn already got the output-limit nudge.
    nudged: bool,
    /// Failed calls to file-changing tools in a row (`guards.retry_fail_stop`).
    fails: u32,
    /// Model calls this turn whose stream broke, each asked again.
    broken: u32,
    /// The guard that stopped this turn, while it gets its reply step.
    wrapping: Option<&'static str>,
    /// `code_run` scripts this turn that ran without an error.
    scripts: u32,
    /// The turn's reply, kept while the keep step saves scripts.
    kept: Option<String>,
    /// Steps the keep step has taken.
    keeping: u32,
    track: Track,
}

/// Broken streams a turn asks again after before it gives up.
const MAX_BROKEN: u32 = 2;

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
        // A resumed session counts on from its old turns, so a guard that
        // only acts after the first turn knows a retry when it sees one.
        let past = log
            .iter()
            .filter(|e| matches!(e.kind, EventKind::TurnStarted {}))
            .count() as u64;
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
            turn: AtomicU64::new(past),
            jobs: AtomicU64::new(0),
            cancel: Mutex::new(CancellationToken::new()),
            found: Mutex::new(HashMap::new()),
            seen: Mutex::new(HashMap::new()),
            reads: Mutex::new(HashMap::new()),
            reading: Mutex::new(HashMap::new()),
            kept: Mutex::new(Vec::new()),
            streak: Mutex::new(HashMap::new()),
            fanout: Mutex::new(HashMap::new()),
            goal: Mutex::new(None),
            changes: AtomicU64::new(0),
            turn_from: AtomicUsize::new(0),
            spent: Mutex::new((0, 0, 0)),
            opened: Instant::now(),
            closed: AtomicBool::new(false),
            answer: Mutex::new(None),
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
    pub fn attach(&self, sub: Subscriber, from: Seq, open: Vec<String>) {
        let mut bus = self.bus.lock().unwrap();
        bus.subs.retain(|s| s.conn != sub.conn);
        let start = (from.saturating_sub(1) as usize).min(bus.log.len());
        for e in &bus.log[start..] {
            sub.send(e);
        }
        let _ = sub.tx.send(ServerMsg::Live {
            session: self.id.clone(),
            seq: bus.last,
            open,
        });
        bus.subs.push(sub);
    }

    /// Whether any client is attached.
    pub fn watched(&self) -> bool {
        !self.bus.lock().unwrap().subs.is_empty()
    }

    pub fn detach(&self, conn: u64) {
        self.bus.lock().unwrap().subs.retain(|s| s.conn != conn);
    }

    pub fn events(&self) -> Vec<Event> {
        self.bus.lock().unwrap().log.clone()
    }

    pub fn info(&self) -> SessionInfo {
        let bus = self.bus.lock().unwrap();
        SessionInfo {
            id: self.id.clone(),
            cwd: self.cwd.display().to_string(),
            // The model's own name, since what answers can change under a
            // session whose config leaves it to the node.
            model: self
                .model
                .as_ref()
                .map_or_else(|_| self.config.model.model.clone(), |m| m.name()),
            state: if self.working.load(Ordering::SeqCst) {
                SessionState::Working
            } else {
                SessionState::Idle
            },
            parent: self.parent.clone(),
            name: self.name.clone(),
            created_at: self.created_at.clone(),
            last_seq: bus.last,
            work: Box::new(Work::of(&bus.log)),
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

    /// Ends the session for good: its turn stops, it runs no more, and it
    /// says why.  Returns false if it was already closed.
    pub fn close(&self, reason: &str) -> bool {
        if self.closed.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.cancel();
        self.emit(
            None,
            EventKind::SessionClosed {
                reason: reason.into(),
            },
        );
        // Wakes the loop so it sees the flag and ends.
        self.note_tool_change("", String::new());
        true
    }

    /// Sends the next reply to `to` rather than to the parent.
    pub fn answer_to(&self, to: tokio::sync::oneshot::Sender<String>) {
        *self.answer.lock().unwrap() = Some(to);
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn deadline(&self) -> Option<Instant> {
        let m = self
            .config
            .budget
            .minutes
            .filter(|m| m.is_finite() && *m > 0.0)?;
        Some(self.opened + Duration::from_secs_f64((m * 60.0).min(1e9)))
    }

    /// The part of the budget this turn has used up, if any, counting what
    /// earlier turns spent.
    fn over_budget(&self, tally: &Tally) -> Option<&'static str> {
        let b = &self.config.budget;
        let (_, steps, tokens) = *self.spent.lock().unwrap();
        if b.steps.is_some_and(|max| steps + tally.steps >= max) {
            return Some("budget: steps");
        }
        if b.tokens
            .is_some_and(|max| tokens + tally.tokens_in + tally.tokens_out >= max)
        {
            return Some("budget: tokens");
        }
        if self.deadline().is_some_and(|d| Instant::now() >= d) {
            return Some("budget: minutes");
        }
        None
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
    /// call has now come back the same way, and how many of those in a row
    /// with no file changed between.  Arguments are compared as parsed JSON,
    /// so key order and spacing don't hide a repeat, and the result is part
    /// of the key, so rerunning the tests after a change isn't one.
    fn note_call(&self, call: &ToolCall, result: &ToolResult) -> (u32, u32) {
        use std::hash::{Hash, Hasher};
        let args = serde_json::from_str::<serde_json::Value>(&call.arguments)
            .map(|v| v.to_string())
            .unwrap_or_else(|_| call.arguments.clone());
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (result.ok, &result.content).hash(&mut h);
        let changes = self.changes.load(Ordering::SeqCst);
        let mut seen = self.seen.lock().unwrap();
        let (n, idle, at) = seen
            .entry((call.name.clone(), args, h.finish()))
            .or_insert((0, 0, changes));
        *n += 1;
        *idle = if *at == changes { *idle + 1 } else { 1 };
        *at = changes;
        (*n, *idle)
    }

    /// Keeps a big result whole and gives the model its start and its id.
    fn keep_result(&self, content: &str) -> String {
        let mut kept = self.kept.lock().unwrap();
        kept.push(content.to_string());
        let id = kept.len();
        let mut cut = KEPT_HEAD.min(content.len());
        while !content.is_char_boundary(cut) {
            cut -= 1;
        }
        format!(
            "{}\n[{} bytes in all; only the start is shown. The whole result is kept as \
             `results.r{id}`: a code_run script can read it there, parsed when it's JSON. Work on it \
             in a script rather than calling again.]",
            &content[..cut],
            content.len()
        )
    }

    /// Counts a tool's failures in a row this turn; a success resets them.
    /// The note for the `FANOUT_NOTE`th read of one tool this turn, made a
    /// call at a time by the model, as fetching records one by one by id
    /// spends a call on each where a list or search would fetch them all.
    fn fanned(&self, call: &ToolCall) -> Option<String> {
        let name = match call.name.as_str() {
            TOOL_CALL => serde_json::from_str::<serde_json::Value>(&call.arguments)
                .ok()?
                .get("name")?
                .as_str()?
                .to_string(),
            n => n.to_string(),
        };
        if !crate::node::is_get(&name) {
            return None;
        }
        let mut fan = self.fanout.lock().unwrap();
        let n = fan.entry(name.clone()).or_default();
        *n += 1;
        (*n == FANOUT_NOTE).then(|| {
            format!(
                "[That is {n} {name} calls this turn. If you need more records like these, a list or \
                 search tool may return them all in one call: use it rather than one call per record.]"
            )
        })
    }

    /// Also says whether no file has changed since the streak began.
    fn note_streak(&self, name: &str, ok: bool) -> (u32, bool) {
        let changes = self.changes.load(Ordering::SeqCst);
        let mut streak = self.streak.lock().unwrap();
        let (n, since) = streak.entry(name.to_string()).or_insert((0, changes));
        if ok {
            *n = 0;
        } else {
            if *n == 0 {
                *since = changes;
            }
            *n += 1;
        }
        (*n, *since == changes)
    }

    /// The conversation as the model gets it, with reasoning only on the
    /// messages `config.reasoning` sends it back with.  `Turn` counts from
    /// where the turn began, not the last user-role message, so a steering
    /// message, a job's result or the length nudge doesn't strip the turn's
    /// own plan or change a prefix the server has cached.
    fn outgoing(&self, convo: &[ChatMessage]) -> Vec<ChatMessage> {
        let since = match self.config.reasoning {
            Reasoning::Keep => 0,
            Reasoning::Turn => self.turn_from.load(Ordering::SeqCst).min(convo.len()),
            Reasoning::Drop => convo.len(),
        };
        let mut out = convo.to_vec();
        for m in &mut out[..since] {
            m.reasoning.clear();
        }
        out
    }

    /// Native calls go to the tool list, plus found tools when `loading = list`
    /// put them there.
    /// Whether `tools.hide` keeps `name` from this session: hidden, and not
    /// one it starts with.
    pub fn hides(&self, name: &str) -> bool {
        let t = &self.config.tools;
        t.hide.as_ref().is_some_and(|h| h.iter().any(|n| n == name))
            && !matches!(&t.start, crate::config::ToolStart::List(l) if l.iter().any(|n| n == name))
    }

    /// A found tool answers a direct call too, whatever `loading` says:
    /// models call by name what a search showed them, and turning that away
    /// only costs a step to make the same call again through tool_call.
    pub fn can_call_directly(&self, name: &str) -> bool {
        self.is_loaded(name) || self.has_found(name)
    }

    fn request_tools(&self, node: &Node) -> Vec<ToolSpec> {
        let mut tools = self.loaded.clone();
        if self.config.tools.loading == Loading::List {
            let found: Vec<String> = self.found.lock().unwrap().keys().cloned().collect();
            let mut extra: Vec<ToolSpec> = found
                .iter()
                .filter(|n| !self.is_loaded(n) && self.has_found(n))
                .filter_map(|n| node.registry().get(n).map(|e| e.full_spec()))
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
                if self.is_closed() {
                    return;
                }
                match inbox.recv().await {
                    Some(m) => pending.push(m),
                    None => return,
                }
            }
            if self.is_closed() {
                return;
            }
            let Some(node) = node.upgrade() else { return };
            self.turn(&node, &mut convo, &mut pending, &mut inbox).await;
        }
    }

    /// Adds an inbox message to the conversation, tagged with its sender.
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
        push_user(convo, text);
    }

    /// Names the goal behind `asked` beside the turn, never in its way:
    /// one short model call, and nothing if it fails.
    fn name_goal(self: &Arc<Self>, parent: Seq, asked: String) {
        let Ok(model) = self.model.clone() else {
            return;
        };
        let me = self.clone();
        tokio::spawn(async move {
            let before = me.goal.lock().unwrap().clone();
            let asked: String = asked.chars().take(1500).collect();
            let req = ChatRequest {
                messages: vec![
                    ChatMessage::new(Role::System, GOAL_PROMPT),
                    ChatMessage::new(
                        Role::User,
                        format!(
                            "Goal so far: {}\nNew message: {asked}",
                            before.as_deref().unwrap_or("none")
                        ),
                    ),
                ],
                tools: vec![],
            };
            let Ok(r) = model.complete(&req, &mut |_: &str| {}).await else {
                return;
            };
            let Some((new, title)) = read_goal(&r.text, before.is_none()) else {
                return;
            };
            *me.goal.lock().unwrap() = Some(title.clone());
            me.emit(Some(parent), EventKind::Goal { title, new });
        });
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
        self.fanout.lock().unwrap().clear();
        self.streak.lock().unwrap().clear();
        self.turn_from.store(convo.len(), Ordering::SeqCst);
        self.working.store(true, Ordering::SeqCst);
        let t0 = Instant::now();
        let first = pending.iter().find(|m| !m.quiet).map(|m| m.seq);
        let mut cause = self.emit(first, EventKind::TurnStarted {});
        let user = pending.iter().find(|m| !m.quiet && m.from == "user");
        if let Some(m) = user.filter(|_| self.config.goals == Some(true)) {
            self.name_goal(cause, m.text.clone());
        }
        let mut tally = Tally::default();
        // What a read said last turn may not hold now.
        self.reads.lock().unwrap().clear();
        self.verify_start(cause, &token, &mut tally.track, pending, inbox)
            .await;
        let mut text = String::new();
        // Wall time runs out mid-call too: the timer cancels the turn.
        let timer = self.deadline().map(|d| {
            let t = token.clone();
            tokio::spawn(async move {
                tokio::time::sleep_until(d.into()).await;
                t.cancel();
            })
        });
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
            if let Some(why) = self.over_budget(&tally) {
                break why;
            }
            if token.is_cancelled() {
                break "cancelled";
            }
            if tally.steps >= self.config.max_steps && tally.wrapping.is_none() {
                break "max_steps";
            }
            // The keep step ends after a few steps whatever it's doing: the
            // reply is already made.
            if tally.kept.is_some() {
                tally.keeping += 1;
                if tally.keeping > KEEP_STEPS {
                    text = tally.kept.take().unwrap_or_default();
                    break "done";
                }
            }
            // Neither the reply step nor the keep step is a step of the work.
            if tally.wrapping.is_none() && tally.kept.is_none() {
                tally.steps += 1;
            }
            match self
                .step(node, convo, pending, inbox, &token, cause, &mut tally)
                .await
            {
                Step::Again(seq) => cause = seq,
                Step::Done(seq, t)
                    if tally.kept.is_none()
                        && tally.wrapping.is_none()
                        && tally.scripts > 0
                        && self.config.keep_scripts
                        && self.is_loaded("code_save") =>
                {
                    tally.kept = Some(t);
                    push_user(convo, KEEP_SCRIPTS.into());
                    let msg = EventKind::Message {
                        role: "user".into(),
                        text: KEEP_SCRIPTS.into(),
                        from: Some("thumbs".into()),
                    };
                    cause = self.emit(Some(seq), msg);
                }
                Step::Done(seq, t) => {
                    cause = seq;
                    text = tally.kept.take().unwrap_or(t);
                    break tally.wrapping.unwrap_or("done");
                }
                Step::Stop(seq, why)
                    if why.starts_with("stuck")
                        && self.config.guards.reply_on_stuck
                        && tally.wrapping.is_none() =>
                {
                    tally.wrapping = Some(why);
                    push_user(convo, STUCK_REPLY.into());
                    let msg = EventKind::Message {
                        role: "user".into(),
                        text: STUCK_REPLY.into(),
                        from: Some("thumbs".into()),
                    };
                    cause = self.emit(Some(seq), msg);
                }
                Step::Stop(seq, why) => {
                    cause = seq;
                    break tally.wrapping.unwrap_or(why);
                }
            }
        };
        if let Some(t) = timer {
            t.abort();
        }
        let reason = match reason {
            "cancelled" if self.deadline().is_some_and(|d| Instant::now() >= d) => {
                "budget: minutes"
            }
            r => r,
        };
        cause = self
            .verify_end(cause, &token, &mut tally.track, pending, inbox)
            .await;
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
        node.note_usage(&self.id);
        let turns = {
            let mut spent = self.spent.lock().unwrap();
            spent.0 += 1;
            spent.1 += tally.steps;
            spent.2 += tally.tokens_in + tally.tokens_out;
            spent.0
        };
        self.working.store(false, Ordering::SeqCst);
        // A session closed mid-turn was stopped: its parent asked for that.
        if self.is_closed() {
            return;
        }
        let reply = if text.is_empty() {
            format!("(turn ended: {reason}, no reply)")
        } else {
            text
        };
        let waiting = self.answer.lock().unwrap().take();
        if let Some(to) = waiting {
            let _ = to.send(reply);
        } else if let Some(parent) = self.parent.as_deref().and_then(|p| node.session(p)) {
            parent.post(&self.label(), &reply, false, None);
        }
        let out_of_turns = self.config.budget.turns.is_some_and(|max| turns >= max);
        if out_of_turns || reason.starts_with("budget") {
            let why = if out_of_turns {
                "budget: turns"
            } else {
                reason
            };
            node.close_session(&self.id, why);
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
            messages: self.outgoing(convo),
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
                let seq = self.emit(Some(cause), EventKind::Error { message });
                // A stream that broke mid-response says nothing about the
                // request, so ask again, but not forever.
                if e.downcast_ref::<crate::model::StreamBroke>().is_some()
                    && tally.broken < MAX_BROKEN
                {
                    tally.broken += 1;
                    return Step::Again(seq);
                }
                return Step::Stop(seq, "error");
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
            reasoning: resp.reasoning.clone(),
        });
        let mut last = mc;
        if !resp.text.is_empty() {
            let msg = EventKind::Message {
                role: "assistant".into(),
                text: resp.text.clone(),
                // Said while keeping scripts, after the reply: not the reply.
                from: tally.kept.is_some().then(|| KEEP_FROM.into()),
            };
            last = self.emit(Some(mc), msg);
        }
        // Only a reply that is all thinking: one with text may be a long
        // answer, cut off where the reader can still use it.
        if calls.is_empty()
            && resp.text.is_empty()
            && resp.finish == "length"
            && self.config.on_length == OnLength::Nudge
            && !tally.nudged
        {
            tally.nudged = true;
            // The thinking that ran out of room is what the nudge asks the
            // model to cut short, so the empty reply doesn't go back.
            convo.pop();
            push_user(convo, LENGTH_NUDGE.into());
            let msg = EventKind::Message {
                role: "user".into(),
                text: LENGTH_NUDGE.into(),
                from: Some("thumbs".into()),
            };
            return Step::Again(self.emit(Some(last), msg));
        }
        // The reply step's calls would undo the stop that asked for it.
        if calls.is_empty() || tally.wrapping.is_some() {
            // A call with no result would break the next turn's request.
            if let Some(m) = convo.last_mut() {
                m.tool_calls.clear();
            }
            return Step::Done(last, resp.text);
        }
        let (results, last, stop, done) = self
            .run_tools(node, mc, &calls, pending, inbox, token)
            .await;
        tally.scripts += calls
            .iter()
            .zip(&done)
            .filter(|(c, d)| c.name == "code_run" && d.is_some_and(|(ok, _)| ok))
            .count() as u32;
        for (c, content) in calls.iter().zip(results) {
            convo.push(ChatMessage {
                tool_call_id: Some(c.id.clone()),
                ..ChatMessage::new(Role::Tool, content)
            });
        }
        let (last, stop) = match stop {
            Some("cancelled") => (last, stop),
            _ => {
                self.after_tools(&calls, &done, last, stop, token, tally, pending, inbox)
                    .await
            }
        };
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
    ) -> (Vec<String>, Seq, Option<&'static str>, Vec<Outcome>) {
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
        let mut stuck = None;
        let done: Vec<Outcome> = results
            .iter()
            .map(|r| r.as_ref().map(|r| (r.ok, r.effect)))
            .collect();
        let fine = |r: &ToolResult| r.ok || (r.effect == Effect::Ran && !g.exit_code_streak);
        // Calls made side by side are one try: the model hasn't seen any of
        // their errors yet, so a tool's streak moves once a step, and any
        // call of it that worked resets it.
        let mut worked: HashMap<&str, bool> = HashMap::new();
        for (call, r) in calls.iter().zip(&results) {
            if let Some(r) = r {
                *worked.entry(call.name.as_str()).or_default() |= fine(r);
            }
        }
        let mut streaks: HashMap<&str, (u32, bool)> = HashMap::new();
        let mut jobs = HashMap::new();
        let mut out = Vec::with_capacity(calls.len());
        for (i, r) in results.into_iter().enumerate() {
            out.push(match r {
                Some(r) => {
                    let name = &calls[i].name;
                    let (n, idle_n) = self.note_call(&calls[i], &r);
                    // A command can change files too, and a guard that missed
                    // that would stop a turn that is getting somewhere.
                    if r.effect != Effect::None {
                        self.changes.fetch_add(1, Ordering::SeqCst);
                    }
                    let fine = fine(&r);
                    let (streak, idle) = *streaks
                        .entry(name.as_str())
                        .or_insert_with(|| self.note_streak(name, worked[name.as_str()]));
                    // The guard that fired goes in the turn's end reason, by
                    // its config key, so an ablation can count each one.
                    let fired = [
                        (reached(n, g.stuck_after), "stuck: stuck_after"),
                        (!fine && reached(idle_n, g.stuck_after_fail), "stuck: stuck_after_fail"),
                        (reached(streak, g.streak_stuck), "stuck: streak_stuck"),
                        (idle && reached(streak, g.streak_idle_stuck), "stuck: streak_idle_stuck"),
                    ];
                    stuck = stuck.or(fired.iter().find(|f| f.0).map(|f| f.1));
                    let big = self.config.tools.keep_big_results;
                    let text = if r.ok && big > 0 && r.content.len() > big && self.is_loaded("code_run") {
                        self.keep_result(&r.content)
                    } else {
                        truncate(&r.content, limit)
                    };
                    match (r.ok, g.repeats && n > 1) {
                        (true, false) => {
                            let mut text = text;
                            for note in [utc_times(&r.content), self.fanned(&calls[i])].into_iter().flatten() {
                                text = format!("{text}\n{note}");
                            }
                            text
                        }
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
        let stop = if cancelled { Some("cancelled") } else { stuck };
        (out, last, stop, done)
    }

    /// The stop rules that look at a whole step's results: `retry_fail_stop`,
    /// `[verify]` and `end_after_write`.  A full pass outranks whatever else
    /// ended the turn, since it's the best news; then the per-call guards
    /// already in `stuck`.  A cancel during the verify run still ends the
    /// turn "cancelled".
    #[allow(clippy::too_many_arguments)]
    async fn after_tools(
        &self,
        calls: &[ToolCall],
        done: &[Outcome],
        mut last: Seq,
        stuck: Option<&'static str>,
        token: &CancellationToken,
        tally: &mut Tally,
        pending: &mut Vec<InboxMsg>,
        inbox: &mut UnboundedReceiver<InboxMsg>,
    ) -> (Seq, Option<&'static str>) {
        let mut wrote = false;
        let mut changed = false;
        for (c, d) in calls.iter().zip(done) {
            let Some((ok, effect)) = *d else { continue };
            let file_tool = FILE_TOOLS.contains(&c.name.as_str());
            tally.fails = if file_tool && !ok { tally.fails + 1 } else { 0 };
            changed |= effect == Effect::Changed;
            wrote |= ok && effect == Effect::Changed && c.name == "write";
            tally.track.stale |= effect == Effect::Ran;
        }
        let n = self.config.guards.retry_fail_stop;
        let retry = (n > 0 && tally.fails >= n && self.turn.load(Ordering::SeqCst) > 1)
            .then_some("stuck: retry_fail_stop");
        let mut checked = None;
        if changed
            && let Some((seq, why)) = self
                .verify_change(last, token, &mut tally.track, pending, inbox)
                .await
        {
            last = seq;
            checked = why;
        }
        if token.is_cancelled() {
            return (last, Some("cancelled"));
        }
        let jobs = done.iter().any(Option::is_none);
        let wrote =
            (self.config.end_after_write && wrote && !jobs).then_some("done: end_after_write");
        let passed = checked.filter(|w| *w == VERIFY_PASSED);
        (last, passed.or(stuck).or(retry).or(checked).or(wrote))
    }

    /// Runs `[verify] command` and traces it.  None when it's unset.  The
    /// loop waits for it, as for a model call, since what it says decides
    /// whether there is a next step.  A cancel stops it, and so does an
    /// urgent message, as it would a model call: a steer shouldn't wait out
    /// a test run.  Either way the run says nothing about the files.
    async fn verify_run(
        &self,
        parent: Seq,
        why: &str,
        token: &CancellationToken,
        track: &Track,
        pending: &mut Vec<InboxMsg>,
        inbox: &mut UnboundedReceiver<InboxMsg>,
    ) -> Option<(Seq, verify::Run, verify::Score)> {
        let v = &self.config.verify;
        let command = v.command.as_deref()?;
        let timeout = Duration::from_secs(v.timeout_secs);
        let stop = token.child_token();
        let fut = verify::run(command, &self.cwd, timeout, &stop);
        tokio::pin!(fut);
        let run = loop {
            tokio::select! {
                r = &mut fut => break r,
                Some(m) = inbox.recv() => {
                    if m.urgent {
                        stop.cancel();
                    }
                    pending.push(m);
                }
            }
        };
        let score = verify::score(v.score, &run);
        let seq = self.emit(
            Some(parent),
            EventKind::VerifyRan {
                why: why.into(),
                command: command.into(),
                exit: run.exit,
                passed: score.passed,
                failed: score.failed,
                score: score.score,
                best: track.best.max(score.score),
                ms: run.ms,
                output: self.blobs.put(run.output.as_bytes()),
            },
        );
        Some((seq, run, score))
    }

    /// The turn's baseline: what the files score before the model touches
    /// them, and with `restore_best` the files themselves, since a turn that
    /// only makes things worse should end where it began.  Skipped when
    /// nothing would read it.  A baseline that says nothing scores 0, and
    /// the files are kept all the same.
    async fn verify_start(
        &self,
        parent: Seq,
        token: &CancellationToken,
        track: &mut Track,
        pending: &mut Vec<InboxMsg>,
        inbox: &mut UnboundedReceiver<InboxMsg>,
    ) {
        let v = &self.config.verify;
        if v.command.is_none() || !(v.restore_best || v.stop_after_no_gain > 0) {
            return;
        }
        let files = if v.restore_best {
            self.snapshot().await
        } else {
            None
        };
        let score = match self
            .verify_run(parent, "start", token, track, pending, inbox)
            .await
        {
            Some((_, run, s)) if run.known => s.score,
            _ => 0.0,
        };
        *track = Track {
            best: score,
            files,
            last: score,
            ..Track::default()
        };
    }

    /// After a step that changed a file: a full pass ends the turn, a new
    /// best is kept, and once anything passes, `stop_after_no_gain` changes
    /// in a row that don't beat it end the turn too.  A timeout scores 0
    /// and counts as a change that didn't help.  A run that says nothing
    /// leaves the files unscored, so the turn's end scores them again.
    async fn verify_change(
        &self,
        parent: Seq,
        token: &CancellationToken,
        track: &mut Track,
        pending: &mut Vec<InboxMsg>,
        inbox: &mut UnboundedReceiver<InboxMsg>,
    ) -> Option<(Seq, Option<&'static str>)> {
        let (seq, run, s) = self
            .verify_run(parent, "change", token, track, pending, inbox)
            .await?;
        if !run.known {
            track.stale = true;
            return Some((seq, None));
        }
        track.last = s.score;
        track.stale = false;
        let k = self.config.verify.stop_after_no_gain;
        if s.score > track.best {
            track.best = s.score;
            track.no_gain = 0;
            if self.config.verify.restore_best {
                track.files = self.snapshot().await;
            }
        } else if track.best > 0.0 {
            track.no_gain += 1;
        }
        let why = if run.exit == Some(0) {
            Some(VERIFY_PASSED)
        } else if k > 0 && track.no_gain >= k {
            Some("done: stop_after_no_gain")
        } else {
            None
        };
        Some((seq, why))
    }

    /// With `restore_best`, puts the best files back when the turn ends below
    /// them.  A command since the last run may have changed files, even fixed
    /// them, so the files are scored again first.  Files no run could score
    /// stay as they are, and so do a cancelled turn's: a cancel means stop
    /// touching things, and the user may want to see where it got to.
    async fn verify_end(
        &self,
        mut parent: Seq,
        token: &CancellationToken,
        track: &mut Track,
        pending: &mut Vec<InboxMsg>,
        inbox: &mut UnboundedReceiver<InboxMsg>,
    ) -> Seq {
        if !self.config.verify.restore_best || track.files.is_none() || token.is_cancelled() {
            return parent;
        }
        if track.stale
            && let Some((seq, run, s)) = self
                .verify_run(parent, "end", token, track, pending, inbox)
                .await
        {
            parent = seq;
            if run.known {
                track.last = s.score;
                track.stale = false;
            }
        }
        if track.stale || track.last >= track.best || token.is_cancelled() {
            return parent;
        }
        let files = track.files.as_ref().expect("checked above");
        let put = verify::restore(&self.cwd, files);
        if put.is_empty() {
            return parent;
        }
        self.emit(
            Some(parent),
            EventKind::FilesRestored {
                files: put,
                score: track.best,
                from: track.last,
            },
        )
    }

    async fn snapshot(&self) -> Option<verify::Files> {
        let cwd = self.cwd.clone();
        tokio::task::spawn_blocking(move || verify::snapshot(&cwd))
            .await
            .ok()
            .flatten()
    }
}

const VERIFY_PASSED: &str = "done: verify passed";

/// Small models repeat a call word for word, a failing edit or a read of a
/// file that hasn't changed, and each repeat costs a whole model call on a
/// context that only grows.  The second time a call comes back the same way
/// the model is told so, and a repeated success isn't sent again in full.
/// After `guards.stuck_after` times (`stuck_after_fail` for a failure with
/// no file changed between) the turn ends as "stuck": the model isn't taking
/// in what it gets back, and whoever drives the session can say something
/// new.  The same goes for one tool failing again and again with small
/// changes to its input, the way a model retries an edit whose oldText it
/// misremembers (`guards.streak_note` and `guards.streak_stuck`), and sooner
/// when no file changed meanwhile (`guards.streak_idle_stuck`).  A streak
/// counts steps, not calls: four lookups sent at once with the same wrong
/// option are one mistake the model hasn't seen yet.  A command
/// that ran and failed isn't part of a streak unless
/// `guards.exit_code_streak` says so.  Only the file tools say they changed
/// a file, so any command that ran counts as one that might have.
const REPEATED: &str = "\n[This exact call already failed the same way earlier in this turn. \
Don't repeat it: look again at what you're changing (read the file, run the command), or take \
another approach.]";
/// A read by tool name and normalized arguments.
pub(crate) type ReadKey = (String, String);

/// Who a keep step's messages are from, so readers of the trace can tell
/// them from the turn's reply.
pub const KEEP_FROM: &str = "keep_scripts";

/// Model calls the keep step may make before the turn ends anyway.
const KEEP_STEPS: u32 = 3;

/// Sent after the reply of a turn whose scripts ran (`keep_scripts`).  Asked
/// to save only scripts that already took args, the model kept none: its
/// scripts fix ids inline.  `code_save` tries a generalized one on the
/// example, so it is kept only if it works.
const KEEP_SCRIPTS: &str = "[Your reply is recorded and will be sent as it is. Before this turn \
ends, keep at most two tools, and only for general jobs another request could need (reading every \
page of a list, mapping names to ids across systems, a calculation over records). If a code_run \
script that worked already took what varies from args, save its exact source with code_save: that \
costs nothing. Otherwise save a version with what this request fixed (ids, names, dates, filters, \
limits, penalties, tool names) moved into args, an input schema, and small `example` args: it is \
tried once before it is kept, and every call that try makes counts. Never bake one request's \
numbers or names into a script or its description. The description says exactly what it returns, \
including the order of any list. A script that works out a plan or an answer (a schedule, an \
assignment, a spread, a best pick) lists in its description every rule it applies: capacities, \
gaps, leave, tie-breaks, orders. A later request with a rule not on that list won't use it. If one of your saved tools already does the job, \
don't add another: save the better version under that tool's name, or keep nothing. Don't call any \
other tool and don't repeat your reply. If nothing is worth keeping, reply none.]";

/// Sent when a guard stops a turn (`guards.reply_on_stuck`), so what the
/// turn found still reaches whoever asked.
const STUCK_REPLY: &str = "[The turn is stopping: the same calls kept failing. Don't call any more \
tools. Reply now with what you have: say what is done, what isn't and why, and give any answer \
you were asked for as best you can.]";
/// The get call of a turn, to one tool, past which its result says a
/// list or search may answer the rest at once.
const FANOUT_NOTE: u32 = 4;
/// The most times a result's UTC note reads out.
const UTC_MOST: usize = 12;

/// A note reading out, in UTC, the Unix times in a JSON result: fields
/// named for a time (`startsAt`, `created_at`, `due`, …) holding seconds or
/// milliseconds since 1970. Turning one into a date in its head, a model
/// can be days off; the note costs a few tokens and nothing when there is
/// none.
pub(crate) fn utc_times(content: &str) -> Option<String> {
    fn timey(key: &str) -> bool {
        let k = key.to_ascii_lowercase();
        [
            "at",
            "time",
            "timestamp",
            "date",
            "start",
            "starts",
            "end",
            "ends",
            "due",
            "until",
            "since",
            "from",
            "to",
        ]
        .iter()
        .any(|w| k == *w || k.ends_with(&format!("_{w}")))
            || ["At", "Time", "Date", "Start", "End", "Until", "Since"]
                .iter()
                .any(|w| key.ends_with(w))
    }
    fn walk(v: &serde_json::Value, key: Option<&str>, out: &mut Vec<(i64, String)>) {
        match v {
            serde_json::Value::Object(m) => m.iter().for_each(|(k, v)| walk(v, Some(k), out)),
            serde_json::Value::Array(a) => a.iter().for_each(|v| walk(v, key, out)),
            serde_json::Value::Number(n) if key.is_some_and(timey) => {
                let Some(n) = n.as_i64() else { return };
                // 2001 to 2100, in seconds or in milliseconds.
                let secs = match n {
                    1_000_000_000..=4_102_444_800 => n,
                    1_000_000_000_000..=4_102_444_800_000 if n % 1000 == 0 => n / 1000,
                    _ => return,
                };
                if out.len() < UTC_MOST && !out.iter().any(|(m, _)| *m == n) {
                    out.push((n, iso_utc(secs)));
                }
            }
            _ => {}
        }
    }
    let v: serde_json::Value = serde_json::from_str(content.trim()).ok()?;
    let mut out = Vec::new();
    walk(&v, None, &mut out);
    (!out.is_empty()).then(|| {
        let list: Vec<String> = out.iter().map(|(n, s)| format!("{n} = {s}")).collect();
        format!("[Those Unix times in UTC: {}.]", list.join(", "))
    })
}

/// Seconds since 1970 as `YYYY-MM-DDTHH:MM:SSZ`.
fn iso_utc(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

const SAME_AGAIN: &str = "[Same result as the last time you made this exact call this turn; \
nothing has changed since. Use what you already have, or do something different.]";

/// Sent once a turn when a reply spends all its output thinking
/// (`on_length = "nudge"`).  Said for any tool set, not just the bench's.
const LENGTH_NUDGE: &str = "You used up the output limit thinking, before calling a tool or \
answering. Stop planning: make your next tool call now, or give your answer.";

/// Adds a user message.  Back-to-back user messages merge, because some chat
/// templates reject two user turns in a row.
pub(crate) fn push_user(convo: &mut Vec<ChatMessage>, text: String) {
    match convo.last_mut() {
        Some(last) if last.role == Role::User => {
            last.content.push_str("\n\n");
            last.content.push_str(&text);
        }
        _ => convo.push(ChatMessage::new(Role::User, text)),
    }
}

/// Cuts `s` to `limit` bytes on a char boundary, saying so.
/// How much of a kept result the model sees.
const KEPT_HEAD: usize = 1_500;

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

const GOAL_PROMPT: &str = "You name what a person is trying to get done. Reply with two lines and \
nothing else. Line 1: same, if the new message carries on the goal so far, or new, if it starts a \
different one. Line 2: the goal in one to three plain words, sentence case, no punctuation, \
like: Fastest Strava runs";

/// (new, title) from a reply to `GOAL_PROMPT`; the first goal is always new.
fn read_goal(reply: &str, first: bool) -> Option<(bool, String)> {
    let mut lines = reply.lines().map(str::trim).filter(|l| !l.is_empty());
    let verdict = lines.next()?.to_lowercase();
    let title: String = lines
        .next()?
        .trim_matches(|c: char| c == '"' || c == '.' || c == '*')
        .split_whitespace()
        .take(6)
        .collect::<Vec<_>>()
        .join(" ");
    if title.is_empty() || !(verdict.starts_with("same") || verdict.starts_with("new")) {
        return None;
    }
    Some((first || verdict.starts_with("new"), title))
}

#[cfg(test)]
mod utc_tests {
    use super::utc_times;

    #[test]
    fn a_result_with_unix_times_reads_them_out_in_utc() {
        let r = r#"{"data": [{"id": 54, "startsAt": 1773851400, "durationMinutes": 15},
                   {"id": 55, "created_at": 1773851400000, "count": 1773851400}]}"#;
        assert_eq!(
            utc_times(r).as_deref(),
            Some(
                "[Those Unix times in UTC: 1773851400 = 2026-03-18T16:30:00Z, 1773851400000 = 2026-03-18T16:30:00Z.]"
            )
        );
        assert_eq!(utc_times(r#"{"count": 1773851400, "id": 3}"#), None);
        assert_eq!(utc_times("not json"), None);
        assert!(
            utc_times(r#"{"due": 951782400}"#).is_none(),
            "before 2001 is likely not a time"
        );
        assert_eq!(
            utc_times(r#"{"due": 1709251200}"#).as_deref(),
            Some("[Those Unix times in UTC: 1709251200 = 2024-03-01T00:00:00Z.]")
        );
    }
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

#[cfg(test)]
mod goal_tests {
    use super::read_goal;

    #[test]
    fn a_goal_reads_from_two_lines_and_the_first_is_new() {
        assert_eq!(
            read_goal("same\nFastest Strava runs", false),
            Some((false, "Fastest Strava runs".into()))
        );
        assert_eq!(
            read_goal("same\n\"Fastest Strava runs.\"", true),
            Some((true, "Fastest Strava runs".into()))
        );
        assert_eq!(
            read_goal("New\nCheck the mail", false),
            Some((true, "Check the mail".into()))
        );
        assert_eq!(read_goal("I think this is new", false), None);
        assert_eq!(read_goal("maybe\nSomething", false), None);
    }
}
