//! The wire protocol between a node and its clients (README rules 3 and 4).
//!
//! Every transport (WebSocket text frames, stdio lines, in-process channels)
//! carries one JSON-encoded [`ClientMsg`] or [`ServerMsg`] per frame or line.
//! Changes here are additive: a field gets `#[serde(default)]`, a variant is
//! appended, nothing is renamed, so an older client keeps working.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type SessionId = String;
pub type Seq = u64;

/// The session every client lands in when it doesn't ask for another one, so
/// three UIs started with no arguments end up watching the same conversation.
pub const DEFAULT_SESSION: &str = "main";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// `filter` lists the event kinds the client wants, all when absent.
    Hello {
        client: String,
        #[serde(default)]
        filter: Option<Vec<String>>,
    },
    /// Opens a session, or returns the existing one when `session` names it.
    Open {
        #[serde(default)]
        session: Option<SessionId>,
        #[serde(default)]
        cwd: Option<String>,
        /// A `SessionConfig` as JSON.  Fields left out take the node's defaults.
        #[serde(default)]
        config: Option<Value>,
        /// The client's environment, which the session's commands run in
        /// instead of the node's.  Never traced: it holds secrets.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<BTreeMap<String, String>>,
    },
    /// Subscribes to a session, replaying its events from sequence `from`.
    Attach {
        session: SessionId,
        #[serde(default)]
        from: Seq,
    },
    Detach {
        session: SessionId,
    },
    /// User input.  Starts a turn when idle, lands in the inbox otherwise.
    Say {
        session: SessionId,
        text: String,
    },
    /// An inbox message.  `urgent` cuts off the model call in progress.
    Steer {
        session: SessionId,
        text: String,
        #[serde(default)]
        urgent: bool,
    },
    Cancel {
        session: SessionId,
    },
    Sessions,
    Tools,
    ToolsPut {
        spec: ToolSpec,
        source: ToolSource,
    },
    ToolsDrop {
        name: String,
    },
    /// What a tool runs, for a client to show: its script, command or prompt.
    ToolSource {
        name: String,
    },
    /// A site's icon, so a client can show which sites its tools reach.  The
    /// node fetches it, through its own connectors, and answers `icon`.
    Icon {
        host: String,
    },
    /// The user's answer to a `secret.asked`: the value, or none when they
    /// declined.  It goes to the vault, never into an event (rule 28).
    Secret {
        ask: String,
        #[serde(default)]
        value: Option<Hidden>,
    },
    /// The user's answer to a `confirm.asked`.  The first answer from any
    /// client settles it.
    Confirm {
        ask: String,
        allow: bool,
    },
    /// Connects, checks or drops a model account.  Every ask is answered
    /// with `accounts`, and one that takes a while with several.
    Account(AccountAsk),
}

/// What a client asks of the node's model accounts.  A provider is
/// `anthropic`, `openai`, `gemini` (API keys) or `chatgpt` (a plan).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "ask", rename_all = "snake_case")]
pub enum AccountAsk {
    Status,
    /// Checks an API key with a real request, and keeps it when it works.
    Key {
        provider: String,
        key: Hidden,
    },
    /// Starts a ChatGPT sign-in: `accounts` comes back with a url to open.
    SignIn,
    /// Gives up on the check or sign-in under way, or clears how it ended.
    Stop,
    /// Checks the key found in the user's shell, and keeps it when it works.
    Found {
        provider: String,
    },
    /// Stops offering the key found in the user's shell.
    Ignore {
        provider: String,
    },
    /// Answers with this account, and this model of it.
    Use {
        provider: String,
        model: String,
    },
    Remove {
        provider: String,
    },
}

/// The node's model accounts, without their keys.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Accounts {
    /// Whether the node answers with these.  False when its config names a
    /// model, which wins.
    #[serde(default)]
    pub managed: bool,
    /// Whether a local model answers, so nothing has to be connected.
    #[serde(default)]
    pub local: bool,
    /// The provider that answers; empty when none is connected.
    #[serde(default)]
    pub active: String,
    #[serde(default)]
    pub connected: Vec<Account>,
    /// Keys found in the user's shell and not connected.
    #[serde(default)]
    pub found: Vec<FoundKey>,
    /// The check or sign-in under way, or how the last one ended.
    #[serde(default)]
    pub attempt: Option<Attempt>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Account {
    pub provider: String,
    /// How a person tells it apart: an email, or a key's last characters.
    #[serde(default)]
    pub label: String,
    pub model: String,
    #[serde(default)]
    pub models: Vec<ModelChoice>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct ModelChoice {
    pub id: String,
    pub name: String,
    /// How Artificial Analysis rates it, when they do.  The node fills it
    /// in as it tells clients; it isn't kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<Rating>,
}

/// A model's rating by Artificial Analysis (artificialanalysis.ai), whose
/// terms ask that it be credited wherever it's shown.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Rating {
    /// Their Intelligence Index.
    pub intelligence: f64,
    /// US dollars for one task of the index, which counts what a model
    /// writes as well as its price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_task: Option<f64>,
    /// US dollars per million input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<f64>,
    /// US dollars per million output tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct FoundKey {
    pub provider: String,
    /// The env var that holds it.
    pub var: String,
    /// Its last four characters.
    pub ends: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Attempt {
    /// Counts up, so a client opens each attempt's url once.
    #[serde(default)]
    pub id: u64,
    pub provider: String,
    /// `browser`, `checking`, `done` or `failed`.
    pub state: String,
    /// What the user opens to sign in.
    #[serde(default)]
    pub url: Option<String>,
    /// Why it failed.
    #[serde(default)]
    pub error: Option<String>,
    /// How long the test request took.
    #[serde(default)]
    pub ms: Option<u64>,
}

/// A secret on the wire.  It prints as stars, so a log of client messages
/// can't show it.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(transparent)]
pub struct Hidden(pub String);

impl std::fmt::Debug for Hidden {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("\"***\"")
    }
}

/// The protocol this build speaks.  A client that finds a node speaking
/// another says so, rather than misread it.
pub const PROTOCOL: u32 = 1;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Welcome {
        node: String,
        version: String,
        sessions: Vec<SessionInfo>,
        /// Which protocol the node speaks ([`PROTOCOL`]); 0 is one from
        /// before it said.
        #[serde(default)]
        protocol: u32,
    },
    Opened {
        session: SessionInfo,
    },
    Event(Event),
    /// Sent once a replay requested by `attach` has caught up to live.
    /// `open` names the secret prompts still waiting on an answer, so a
    /// client shows those and not ones the replay asked and nobody settled.
    Live {
        session: SessionId,
        seq: Seq,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        open: Vec<String>,
    },
    Sessions {
        sessions: Vec<SessionInfo>,
    },
    Tools {
        tools: Vec<ToolSpec>,
    },
    /// The answer to `tool_source`: `language` is `lua`, `sh` or `prompt`,
    /// and `source` is none for a tool built into the node.
    ToolSource {
        name: String,
        language: String,
        source: Option<String>,
        /// Every call of the tool in the node's traces, oldest first, so a
        /// client can say how it has run in every session, not just its own.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        runs: Vec<ToolRun>,
    },
    /// The answer to `icon`: the image base64-encoded with its MIME type,
    /// or both empty when the site has none the node could read.
    Icon {
        host: String,
        #[serde(default)]
        mime: String,
        #[serde(default)]
        data: String,
    },
    Error {
        message: String,
    },
    /// The answer to `account`, sent again whenever it changes.
    Accounts(Box<Accounts>),
}

/// One call of a tool, as a trace recorded it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolRun {
    pub session: SessionId,
    /// When it returned: RFC 3339, UTC.
    pub at: String,
    pub ms: u64,
    pub ok: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SessionInfo {
    pub id: SessionId,
    pub cwd: String,
    pub model: String,
    pub state: SessionState,
    #[serde(default)]
    pub parent: Option<SessionId>,
    #[serde(default)]
    pub name: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub last_seq: Seq,
    #[serde(default)]
    pub work: Box<Work>,
}

/// What a session has done, for a client that lists sessions without
/// replaying each one.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Work {
    /// What the user last asked, cut to a couple of hundred characters.
    #[serde(default)]
    pub asked: Option<String>,
    /// Finished turns, and the time they took.
    #[serde(default)]
    pub turns: u32,
    #[serde(default)]
    pub ms: u64,
    /// When something last happened: RFC 3339, UTC.
    #[serde(default)]
    pub at: String,
    /// The goals its turns worked toward, oldest first, each with its own
    /// turns and time, so work reads goal by goal and not chat by chat.
    #[serde(default)]
    pub goals: Vec<GoalWork>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct GoalWork {
    pub title: String,
    /// The turn it began with, counted from 0.
    pub first_turn: u32,
    pub turns: u32,
    pub ms: u64,
    /// When its last turn ended, or it began: RFC 3339, UTC.
    pub at: String,
}

impl Work {
    pub fn of(events: &[Event]) -> Work {
        let mut work = Work {
            at: events.last().map(|e| e.at.clone()).unwrap_or_default(),
            ..Work::default()
        };
        let mut started = 0u32;
        let mut ended: Vec<(u64, String)> = Vec::new();
        for e in events {
            match &e.kind {
                EventKind::InboxReceived { from, text, .. } if from == "user" => {
                    work.asked = Some(text.chars().take(200).collect());
                }
                EventKind::TurnStarted {} => started += 1,
                EventKind::TurnEnded { ms, .. } => {
                    work.turns += 1;
                    work.ms += ms;
                    ended.push((*ms, e.at.clone()));
                }
                // A goal is named beside its turn, so it may land after the
                // turn ends; it belongs to the turn that started before it.
                EventKind::Goal { title, new } => {
                    let turn = started.saturating_sub(1);
                    match work.goals.last_mut() {
                        Some(g) if !new => g.title = title.clone(),
                        _ => work.goals.push(GoalWork {
                            title: title.clone(),
                            first_turn: turn,
                            at: e.at.clone(),
                            ..GoalWork::default()
                        }),
                    }
                }
                _ => {}
            }
        }
        let starts: Vec<u32> = work.goals.iter().map(|g| g.first_turn).collect();
        for (i, g) in work.goals.iter_mut().enumerate() {
            let to = starts.get(i + 1).copied().unwrap_or(u32::MAX) as usize;
            for (ms, at) in ended.iter().take(to).skip(g.first_turn as usize) {
                g.turns += 1;
                g.ms += ms;
                g.at = at.clone();
            }
        }
        work
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    Working,
}

/// One line of a session's trace, and one event on the wire (rule 14).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Event {
    pub seq: Seq,
    pub parent: Option<Seq>,
    #[serde(rename = "s")]
    pub session: SessionId,
    /// RFC 3339 with milliseconds, UTC.
    pub at: String,
    #[serde(flatten)]
    pub kind: EventKind,
}

/// `blob:<sha256 hex>`, a payload in the content-addressed store beside the trace.
pub type BlobRef = String;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind")]
pub enum EventKind {
    #[serde(rename = "session.opened")]
    SessionOpened {
        cwd: String,
        model: String,
        prompt_hash: String,
        tools_hash: String,
        config: Value,
        /// The session that spawned this one.  Its own key, because `parent`
        /// is the event's causal parent and both share one flattened object.
        #[serde(default, rename = "parent_session")]
        parent: Option<SessionId>,
    },
    #[serde(rename = "turn.started")]
    TurnStarted {},
    /// What the person is after, in a few words, and whether this turn
    /// starts a goal of its own or carries on the one before.  Sessions are
    /// read goal by goal, so each has a name to find it by.
    #[serde(rename = "goal")]
    Goal { title: String, new: bool },
    #[serde(rename = "turn.ended")]
    TurnEnded {
        reason: String,
        ms: u64,
        steps: u32,
        tokens_in: u64,
        tokens_out: u64,
        #[serde(default)]
        cached: u64,
    },
    #[serde(rename = "model.called")]
    ModelCalled {
        model: String,
        req: BlobRef,
        resp: BlobRef,
        tokens_in: u64,
        tokens_out: u64,
        /// Prompt tokens served from the model's cache (rule 11).
        #[serde(default)]
        cached: u64,
        ms: u64,
        #[serde(default)]
        ttft_ms: u64,
        finish: String,
    },
    /// Streamed text.  Sent to clients, never written to the trace (rule 14).
    #[serde(rename = "text.delta")]
    TextDelta { text: String },
    /// A finished message.  `role` is `assistant` or `user`.
    #[serde(rename = "message")]
    Message {
        role: String,
        text: String,
        #[serde(default)]
        from: Option<String>,
    },
    #[serde(rename = "ask")]
    Ask { text: String },
    #[serde(rename = "tool.called")]
    ToolCalled {
        call_id: String,
        tool: String,
        version: u32,
        /// The arguments, cut to a few hundred bytes for display.
        args: String,
        input: BlobRef,
    },
    #[serde(rename = "tool.returned")]
    ToolReturned {
        call_id: String,
        tool: String,
        ok: bool,
        ms: u64,
        /// The result, cut to a few hundred bytes for display.
        preview: String,
        output: BlobRef,
        bytes: u64,
        /// What the call did that the loop's guards count: `changed` (files
        /// written), `ran` (a command ran) or empty.  An ablation reads it to
        /// tell which guard ended a turn and why.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        effect: String,
    },
    #[serde(rename = "tool.searched")]
    ToolSearched {
        looking_for: String,
        #[serde(default)]
        goal: String,
        #[serde(default)]
        domains: Vec<String>,
        searcher: String,
        found: Vec<String>,
    },
    #[serde(rename = "tools.changed")]
    ToolsChanged {
        name: String,
        version: u32,
        change: String,
    },
    #[serde(rename = "inbox.received")]
    InboxReceived {
        from: String,
        text: String,
        #[serde(default)]
        urgent: bool,
    },
    #[serde(rename = "job.started")]
    JobStarted { job: String, tool: String },
    #[serde(rename = "job.finished")]
    JobFinished { job: String, ok: bool },
    #[serde(rename = "agent.spawned")]
    AgentSpawned { name: String, session: SessionId },
    /// The session ended for good: stopped by its parent, out of budget, or
    /// closed with its parent.  Its trace stays.
    #[serde(rename = "session.closed")]
    SessionClosed { reason: String },
    #[serde(rename = "error")]
    Error { message: String },
    /// One thing a Lua extension's script did: an HTTP exchange, a denied
    /// request, a store read or write, a log line, or the run's end with what
    /// it spent (rule 29).  `what` says which; bodies go to `body`.
    /// The harness wants a token, key or password for a connection, and
    /// asks whoever is watching: a client shows its own prompt and answers
    /// with a `secret` message.  The value never comes back as an event.
    #[serde(rename = "secret.asked")]
    SecretAsked {
        ask: String,
        connection: String,
        name: String,
        why: String,
        hidden: bool,
    },
    /// A secret prompt is over: the user answered (`given`) or declined,
    /// or nobody did in time.  A client takes its prompt down.
    #[serde(rename = "secret.settled")]
    SecretSettled { ask: String, given: bool },
    /// A script is about to change something on a site: `what` is the
    /// request, as `METHOD host/path`.  Every client shows it, and the
    /// first `confirm` message decides.  Nothing is sent until then.
    #[serde(rename = "confirm.asked")]
    ConfirmAsked {
        ask: String,
        connection: String,
        what: String,
    },
    /// A write's prompt is over: someone allowed it, or refused, or nobody
    /// answered in time.  A client takes its prompt down.
    #[serde(rename = "confirm.settled")]
    ConfirmSettled { ask: String, allowed: bool },
    #[serde(rename = "script.step")]
    ScriptStep {
        what: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<BlobRef>,
    },
    /// The harness's own test run (`[verify]`).  Not a tool call: the model
    /// never asked for it or sees it, so it stays out of every count of the
    /// model's calls.
    #[serde(rename = "verify.ran")]
    VerifyRan {
        /// `start` (the turn's baseline), `change` (after a file changed) or
        /// `end` (a command may have changed files since the last run).
        why: String,
        command: String,
        /// None when it timed out, was cancelled or couldn't start.
        #[serde(default)]
        exit: Option<i32>,
        passed: u32,
        failed: u32,
        score: f64,
        /// The best score this turn, this run's included.
        best: f64,
        ms: u64,
        output: BlobRef,
    },
    /// `[verify] restore_best` put files back as they were at the turn's
    /// best score.
    #[serde(rename = "files.restored")]
    FilesRestored {
        files: Vec<String>,
        /// The best score, which the files are back at.
        score: f64,
        /// The score they had before.
        from: f64,
    },
}

impl EventKind {
    /// The dotted name used in traces and client filters, such as `tool.called`.
    pub fn name(&self) -> &'static str {
        match self {
            EventKind::SessionOpened { .. } => "session.opened",
            EventKind::TurnStarted {} => "turn.started",
            EventKind::Goal { .. } => "goal",
            EventKind::TurnEnded { .. } => "turn.ended",
            EventKind::ModelCalled { .. } => "model.called",
            EventKind::TextDelta { .. } => "text.delta",
            EventKind::Message { .. } => "message",
            EventKind::Ask { .. } => "ask",
            EventKind::ToolCalled { .. } => "tool.called",
            EventKind::ToolReturned { .. } => "tool.returned",
            EventKind::ToolSearched { .. } => "tool.searched",
            EventKind::ToolsChanged { .. } => "tools.changed",
            EventKind::InboxReceived { .. } => "inbox.received",
            EventKind::JobStarted { .. } => "job.started",
            EventKind::JobFinished { .. } => "job.finished",
            EventKind::AgentSpawned { .. } => "agent.spawned",
            EventKind::SessionClosed { .. } => "session.closed",
            EventKind::Error { .. } => "error",
            EventKind::ScriptStep { .. } => "script.step",
            EventKind::SecretAsked { .. } => "secret.asked",
            EventKind::SecretSettled { .. } => "secret.settled",
            EventKind::ConfirmAsked { .. } => "confirm.asked",
            EventKind::ConfirmSettled { .. } => "confirm.settled",
            EventKind::VerifyRan { .. } => "verify.ran",
            EventKind::FilesRestored { .. } => "files.restored",
        }
    }

    /// Whether this event is written to the trace.  Only deltas aren't.
    pub fn traced(&self) -> bool {
        !matches!(self, EventKind::TextDelta { .. })
    }
}

/// What the model and every client see of a tool (rule 6).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default = "one")]
    pub version: u32,
    /// `builtin`, `mcp:<server>`, `wasm` or `script`.
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default)]
    pub chest: Option<String>,
    /// Words a person might use to ask for the tool, for search alone: the
    /// model never sees them, so they cost no tokens.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub keywords: String,
}

fn one() -> u32 {
    1
}

/// How a client-supplied tool runs, for `tools.put`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolSource {
    /// A shell command.  The input arrives as JSON on stdin, stdout is the result.
    Command { command: String },
    /// A text tool answered by the session's model with this prompt.
    Prompt { prompt: String },
    /// A Lua script run against a loaded adapter's host functions, with the
    /// input as `args`.
    Script { adapter: String, source: String },
    /// A code-mode Lua script (E6), whose `tools.call` reaches the registry.
    Code { source: String },
}

/// Encodes one message as a single line with no trailing newline.
pub fn to_line<T: Serialize>(msg: &T) -> String {
    serde_json::to_string(msg).expect("protocol types always serialize")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Turns add up under the goal they served, even when a goal's name
    /// lands after its turn has ended.
    #[test]
    fn work_adds_up_goal_by_goal() {
        let ev = |seq, kind| Event {
            seq,
            parent: None,
            session: "m".into(),
            at: format!("2026-12-10T10:00:{seq:02}.000Z"),
            kind,
        };
        let ended = |ms| EventKind::TurnEnded {
            reason: "done".into(),
            ms,
            steps: 1,
            tokens_in: 0,
            tokens_out: 0,
            cached: 0,
        };
        let goal = |t: &str, new| EventKind::Goal {
            title: t.into(),
            new,
        };
        let w = Work::of(&[
            ev(1, EventKind::TurnStarted {}),
            ev(2, goal("Fastest Strava runs", true)),
            ev(3, ended(100)),
            ev(4, EventKind::TurnStarted {}),
            ev(5, ended(50)),
            ev(6, goal("Fastest Strava runs", false)),
            ev(7, EventKind::TurnStarted {}),
            ev(8, ended(30)),
            ev(9, goal("Check the mail", true)),
        ]);
        let got: Vec<_> = w
            .goals
            .iter()
            .map(|g| (g.title.as_str(), g.first_turn, g.turns, g.ms))
            .collect();
        assert_eq!(
            got,
            [
                ("Fastest Strava runs", 0, 2, 150),
                ("Check the mail", 2, 1, 30)
            ]
        );
    }

    #[test]
    fn event_flattens_to_one_trace_line() {
        let e = Event {
            seq: 41,
            parent: Some(40),
            session: "a1".into(),
            at: "2026-12-04T19:30:01.120Z".into(),
            kind: EventKind::ToolCalled {
                call_id: "c1".into(),
                tool: "read".into(),
                version: 1,
                args: "{\"path\":\"src/lib.rs\"}".into(),
                input: "blob:9f2c".into(),
            },
        };
        let line = to_line(&e);
        assert!(line.contains("\"kind\":\"tool.called\""));
        assert!(line.contains("\"s\":\"a1\""));
        let back: Event = serde_json::from_str(&line).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn session_opened_round_trips_with_both_parents() {
        let e = Event {
            seq: 1,
            parent: None,
            session: "child".into(),
            at: "2026-12-04T19:30:01.120Z".into(),
            kind: EventKind::SessionOpened {
                cwd: "/tmp".into(),
                model: "m".into(),
                prompt_hash: "p".into(),
                tools_hash: "t".into(),
                config: Value::Null,
                parent: Some("main".into()),
            },
        };
        let line = to_line(&e);
        let back: Event = serde_json::from_str(&line).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn client_messages_round_trip() {
        let m: ClientMsg = serde_json::from_str(
            r#"{"type":"steer","session":"main","text":"stop","urgent":true}"#,
        )
        .unwrap();
        assert_eq!(
            m,
            ClientMsg::Steer {
                session: "main".into(),
                text: "stop".into(),
                urgent: true
            }
        );
        let a: ClientMsg = serde_json::from_str(r#"{"type":"attach","session":"main"}"#).unwrap();
        assert_eq!(
            a,
            ClientMsg::Attach {
                session: "main".into(),
                from: 0
            }
        );
    }
}
