//! The node: owns sessions, the registry and the searchers, speaks the
//! protocol to any number of clients (rules 3 and 4) and is the `Host` every
//! tool calls back into.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Value, json};
use thumbs_proto::{
    AccountAsk, ClientMsg, DEFAULT_SESSION, Event, EventKind, Seq, ServerMsg, SessionId,
    SessionInfo, ToolSource, ToolSpec,
};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

use crate::config::{Loading, ModelConfig, SessionConfig, StartMode, ToolStart, ToolWords};
use crate::model::{ChatMessage, Model};
use crate::prompt;
use crate::registry::Registry;
use crate::resume;
use crate::search::{
    self, AllSearcher, LexicalSearcher, SearchRequest, Searcher, TOOL_CALL, TOOL_SEARCH, is_builtin,
};
use crate::session::{Filter, Session, SessionParts, Subscriber, preview};
use crate::sources;
use crate::tool::{Effect, Host, SecretAsk, Tool, ToolCx, ToolResult};
use crate::trace::{Blobs, TraceFile, now_rfc3339, sha256_hex};

/// Builds a model from config.  A hook, because core never depends on the
/// model crate.
pub type ModelFactory = Arc<dyn Fn(&ModelConfig) -> anyhow::Result<Arc<dyn Model>> + Send + Sync>;

/// What a session hears when it calls a tool `tools.hide` keeps from it.
fn hidden(name: &str) -> String {
    format!("{name} is for a subagent, not this session: hand the work to the subagent that has it")
}

/// Turns a client's `tools.put` into a tool.
pub type PutHook = Arc<dyn Fn(ToolSpec, ToolSource) -> anyhow::Result<Arc<dyn Tool>> + Send + Sync>;

/// Answers a client's `account`, now or as things happen.  A hook, because
/// keys and sign-ins are no business of core's.
/// Sessions that ran before and aren't open, newest first, for a client
/// picking one to resume.  `open` picks one back up from its trace.
pub type HistoryHook = Arc<dyn Fn() -> Vec<SessionInfo> + Send + Sync>;

pub type AccountHook = Arc<dyn Fn(AccountAsk, UnboundedSender<ServerMsg>) + Send + Sync>;

/// Answers a client's `icon` with the host's icon.  A hook, because core
/// reaches no site itself (rule 34).
pub type IconHook = Arc<dyn Fn(String, UnboundedSender<ServerMsg>) + Send + Sync>;

pub struct NodeOptions {
    pub trace_dir: PathBuf,
    pub defaults: SessionConfig,
    /// The `main` session's working directory, and the default for others.
    pub cwd: PathBuf,
    pub model_factory: ModelFactory,
    /// Opens the `main` session at start, before any tool is registered.  A
    /// node that registers its tools first sets this false and calls
    /// `open_main` after, so `main`'s tool list has them (rule 11), and a
    /// one-shot run leaves it false so no empty `main` trace is left behind.
    pub main_session: bool,
}

/// What a headless turn did, for `thumbs run` and bench runners.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct TurnSummary {
    /// The last assistant message.
    pub text: String,
    pub steps: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cached: u64,
    pub ms: u64,
    pub reason: String,
}

/// Who may call a tool natively.  The model's own calls are held to the
/// session's tool list; calls from tools and `tool_call` aren't.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    Loaded,
    Any,
}

pub struct Node {
    me: Weak<Node>,
    opts: NodeOptions,
    blobs: Blobs,
    registry: Registry,
    sessions: Mutex<Vec<Arc<Session>>>,
    /// Each session's client environment, from `open` (see `session_env`).
    envs: Mutex<HashMap<SessionId, Arc<BTreeMap<String, String>>>>,
    searchers: RwLock<HashMap<String, Arc<dyn Searcher>>>,
    put_hook: RwLock<Option<PutHook>>,
    account_hook: RwLock<Option<AccountHook>>,
    history_hook: RwLock<Option<HistoryHook>>,
    icon_hook: RwLock<Option<IconHook>>,
    next_conn: AtomicU64,
    next_id: AtomicU64,
    /// Prompts shown to a client and not yet answered, by ask id: secrets
    /// (`secret-N`) and writes to confirm (`confirm-N`).
    secrets: Mutex<HashMap<String, Pending>>,
    /// What each connected system (an adapter or MCP server) says it holds.
    about: RwLock<BTreeMap<String, String>>,
    /// Where the tools sessions called are tallied, for `start = "learned"`.
    usage: RwLock<Option<PathBuf>>,
}

/// Tools that only run other tools, each of which passes through `run_call`.
const COMPOSITE: &[&str] = &["code_run", "tool_call", "tool_search"];

/// Whether a tool's name says it only reads: one of its words is a reading
/// verb and none is a writing one.  Words split on `_`, `-`, `.` and case.
pub(crate) fn is_read(name: &str) -> bool {
    const READ: &[&str] = &[
        "list", "get", "search", "count", "find", "read", "fetch", "query", "lookup", "show",
        "describe",
    ];
    const WRITE: &[&str] = &[
        "create",
        "update",
        "delete",
        "set",
        "assign",
        "unassign",
        "send",
        "mark",
        "approve",
        "reject",
        "void",
        "move",
        "reschedule",
        "request",
        "cancel",
        "close",
        "reopen",
        "add",
        "remove",
        "merge",
        "deploy",
        "win",
        "lose",
        "advance",
        "post",
        "put",
        "write",
        "edit",
        "save",
        "run",
        "reimburse",
        "invite",
        "archive",
        "restore",
        "transfer",
        "pay",
        "refund",
    ];
    let words = name_words(name);
    words.iter().any(|w| READ.contains(&w.as_str()))
        && !words.iter().any(|w| WRITE.contains(&w.as_str()))
}

/// Whether `name` fetches one record, as a get by id does, not a list.
pub fn is_get(name: &str) -> bool {
    is_read(name)
        && name_words(name)
            .iter()
            .any(|w| matches!(w.as_str(), "get" | "fetch" | "show" | "describe"))
}

/// The words of a tool's name, after its system: `getRoom` is get, room.
fn name_words(name: &str) -> Vec<String> {
    let tool = name.rsplit("__").next().unwrap_or(name);
    let mut words = Vec::new();
    let mut w = String::new();
    for c in tool.chars() {
        if c == '_' || c == '-' || c == '.' || c.is_ascii_digit() || c.is_uppercase() {
            if !w.is_empty() {
                words.push(std::mem::take(&mut w));
            }
            if c.is_uppercase() {
                w.push(c.to_ascii_lowercase());
            }
        } else {
            w.push(c);
        }
    }
    if !w.is_empty() {
        words.push(w);
    }
    words
}

/// Makes a value its schema calls a number or a boolean one, when the model
/// sent it as a string that says so: `"1773831600"` for an integer.  Models
/// quote numbers often enough, and a strict tool refuses them, so the model
/// retries the same call, sure it sent a number.
pub(crate) fn fit_types(schema: &Value, v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                fit_types(&schema["properties"][k.as_str()], x);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| fit_types(&schema["items"], x)),
        Value::String(t) => {
            let t = t.trim();
            let fit = match schema["type"].as_str() {
                Some("integer") => t.parse::<i64>().ok().map(Value::from),
                Some("number") => t
                    .parse::<f64>()
                    .ok()
                    .filter(|f| f.is_finite())
                    .map(Value::from),
                Some("boolean") => t.parse::<bool>().ok().map(Value::from),
                _ => None,
            };
            if let Some(f) = fit {
                *v = f;
            }
        }
        _ => {}
    }
}

/// Sessions a node sees before `start = "learned"` stops loading everything.
pub const LEARN_AFTER: u64 = 3;

/// Sessions after its last call that `start = "learned"` keeps a tool loaded.
pub const FORGET_AFTER: u64 = 30;

/// A prompt a client shows: the session it's shown in, what it's about (a
/// secret's connection and name, a write's connection and request), and
/// every call waiting on the answer.  A second ask for the same thing joins
/// the first, so the user answers once.
struct Pending {
    session: SessionId,
    key: (String, String),
    waiters: Vec<tokio::sync::oneshot::Sender<Option<String>>>,
}

/// Lets a prompt go when the call waiting on it is dropped.
struct LetGo<'a>(&'a Node, SessionId, String);

impl Drop for LetGo<'_> {
    fn drop(&mut self) {
        self.0.let_go(&self.1, &self.2);
    }
}

impl Node {
    /// Starts a node with the `main` session open.  Needs a tokio runtime.
    /// Panics when the defaults can't open a session; `try_new` doesn't.
    pub fn new(opts: NodeOptions) -> Arc<Node> {
        Node::try_new(opts).expect("could not start the node")
    }

    pub fn try_new(opts: NodeOptions) -> anyhow::Result<Arc<Node>> {
        let blobs = Blobs::new(&opts.trace_dir);
        let mut searchers: HashMap<String, Arc<dyn Searcher>> = HashMap::new();
        for s in [
            Arc::new(AllSearcher) as Arc<dyn Searcher>,
            Arc::new(LexicalSearcher),
        ] {
            searchers.insert(s.name(), s);
        }
        let node = Arc::new_cyclic(|me| Node {
            me: me.clone(),
            opts,
            blobs,
            registry: Registry::default(),
            sessions: Mutex::new(Vec::new()),
            envs: Mutex::new(HashMap::new()),
            searchers: RwLock::new(searchers),
            put_hook: RwLock::new(None),
            account_hook: RwLock::new(None),
            history_hook: RwLock::new(None),
            icon_hook: RwLock::new(None),
            next_conn: AtomicU64::new(1),
            next_id: AtomicU64::new(1),
            secrets: Mutex::new(HashMap::new()),
            about: RwLock::new(BTreeMap::new()),
            usage: RwLock::new(None),
        });
        if node.opts.main_session {
            node.open_main()?;
        }
        Ok(node)
    }

    /// Opens the `main` session, where clients land by default.  It opens
    /// even when its model can't be built, so clients can still attach and
    /// see the error the first turn reports.
    pub fn open_main(&self) -> anyhow::Result<SessionId> {
        let s = self.open(
            Some(DEFAULT_SESSION.into()),
            None,
            None,
            None,
            None,
            false,
            None,
        )?;
        Ok(s.id.clone())
    }

    fn arc(&self) -> Arc<Node> {
        self.me
            .upgrade()
            .expect("a node is only reached through its Arc")
    }

    pub(crate) fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Adds or replaces a tool and tells every session (rule 8).  Returns the
    /// new version.
    pub fn register(&self, tool: Arc<dyn Tool>) -> u32 {
        let (spec, change) = self.registry.put(tool);
        self.announce(&spec.name, spec.version, change.as_str(), Some(&spec));
        spec.version
    }

    pub fn unregister(&self, name: &str) -> bool {
        match self.registry.drop_tool(name) {
            Some(spec) => {
                self.announce(name, spec.version, "dropped", None);
                true
            }
            None => false,
        }
    }

    /// The event goes to every session.  The conversation note only reaches
    /// sessions that loaded or found the tool, so a change never moves the
    /// prompt prefix (rule 11).
    fn announce(&self, name: &str, version: u32, change: &str, spec: Option<&ToolSpec>) {
        let text = match spec {
            Some(s) => format!(
                "Tool {name} was {change}; it is now version {version}.\n{}\ninput schema: {}",
                s.description, s.input_schema
            ),
            None => format!("Tool {name} was removed and can no longer be called."),
        };
        for s in self.sessions.lock().unwrap().iter() {
            s.emit(
                None,
                EventKind::ToolsChanged {
                    name: name.into(),
                    version,
                    change: change.into(),
                },
            );
            s.note_tool_change(name, text.clone());
        }
    }

    /// Makes a searcher available to sessions whose config names it.
    pub fn add_searcher(&self, searcher: Arc<dyn Searcher>) {
        self.searchers
            .write()
            .unwrap()
            .insert(searcher.name(), searcher);
    }

    /// Replaces how `tools.put` builds tools.  Without one, commands and
    /// prompts run on core's own minimal runners.
    pub fn set_put_hook(&self, hook: PutHook) {
        *self.put_hook.write().unwrap() = Some(hook);
    }

    /// Lets clients show sites' icons.
    pub fn set_icon_hook(&self, hook: IconHook) {
        *self.icon_hook.write().unwrap() = Some(hook);
    }

    /// Lets clients connect model accounts.
    pub fn set_history_hook(&self, hook: HistoryHook) {
        *self.history_hook.write().unwrap() = Some(hook);
    }

    pub fn set_account_hook(&self, hook: AccountHook) {
        *self.account_hook.write().unwrap() = Some(hook);
    }

    /// Opens a session, or returns `id` when it's already open.  `config` is a
    /// partial `SessionConfig` over the node's defaults.
    pub fn open_session(
        &self,
        id: Option<String>,
        cwd: Option<PathBuf>,
        config: Option<Value>,
    ) -> anyhow::Result<SessionId> {
        Ok(self
            .open(id, cwd, config, None, None, true, None)?
            .id
            .clone())
    }

    /// Reopens a session from its trace in the trace dir, so a new turn
    /// continues the old conversation and appends to the same trace.  `cwd`
    /// defaults to the one the session opened with, and `config` layers on
    /// the node's defaults as for `open_session`.  A session that's already
    /// open is returned as is.
    pub fn resume_session(
        &self,
        id: &str,
        cwd: Option<PathBuf>,
        config: Option<Value>,
    ) -> anyhow::Result<SessionId> {
        check_id(id)?;
        if self.session(id).is_some() {
            return Ok(id.to_string());
        }
        let cfg = self.opts.defaults.merged(config.as_ref())?;
        let h = resume::load(&self.opts.trace_dir, id, &self.blobs, &cfg)?;
        let cwd = cwd.or(h.cwd);
        let history = Some((h.events, h.convo));
        Ok(self
            .open(Some(id.into()), cwd, config, None, None, true, history)?
            .id
            .clone())
    }

    #[allow(clippy::too_many_arguments)]
    fn open(
        &self,
        id: Option<String>,
        cwd: Option<PathBuf>,
        config: Option<Value>,
        parent: Option<SessionId>,
        name: Option<String>,
        strict: bool,
        history: Option<(Vec<Event>, Vec<ChatMessage>)>,
    ) -> anyhow::Result<Arc<Session>> {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(id) = &id {
            check_id(id)?;
            if let Some(s) = sessions.iter().find(|s| &s.id == id) {
                return Ok(s.clone());
            }
        }
        let id = id.unwrap_or_else(|| {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            format!("s{secs}-{}", self.next_id.fetch_add(1, Ordering::SeqCst))
        });
        let config = self.opts.defaults.merged(config.as_ref())?;
        if !self
            .searchers
            .read()
            .unwrap()
            .contains_key(&config.tools.searcher)
        {
            bail!(
                "unknown searcher {:?}; use \"all\", \"lexical\" or one added to the node",
                config.tools.searcher
            );
        }
        let model = (self.opts.model_factory)(&config.model).map_err(|e| format!("{e:#}"));
        if strict && let Err(e) = &model {
            bail!("could not build the model: {e}");
        }
        let loaded = shape_tools(
            self.initial_tools(
                &config.tools.start,
                config.tools.hide.as_deref().unwrap_or_default(),
            )?,
            &config,
        );
        let cwd = cwd.unwrap_or_else(|| self.opts.cwd.clone());
        let template = prompt::template(
            config.system_prompt.as_deref(),
            loaded.iter().any(|t| t.name == TOOL_SEARCH),
            ["code_run", "code_save"]
                .iter()
                .all(|n| loaded.iter().any(|t| t.name == *n)),
        );
        let cwd_text = cwd.display().to_string();
        let system = prompt::render(&template, &cwd_text, &now_rfc3339()[..10]);
        let opened = EventKind::SessionOpened {
            cwd: cwd_text,
            model: model
                .as_ref()
                .map_or_else(|_| config.model.model.clone(), |m| m.name()),
            prompt_hash: sha256_hex(template.as_bytes()),
            tools_hash: sha256_hex(serde_json::to_string(&loaded)?.as_bytes()),
            config: traced_config(&config)?,
            parent: parent.clone(),
        };
        let resumed = history.is_some();
        let trace = if resumed {
            TraceFile::append(&self.opts.trace_dir, &id)?
        } else {
            TraceFile::create(&self.opts.trace_dir, &id)
        };
        let parts = SessionParts {
            id,
            cwd,
            parent,
            name,
            config,
            model,
            loaded,
            system,
            blobs: self.blobs.clone(),
            trace,
            history,
        };
        let s = Session::start(parts, self.me.clone());
        if !resumed {
            s.emit(None, opened);
        }
        sessions.push(s.clone());
        Ok(s)
    }

    /// The session's tool list, fixed here for its whole life (rule 11).
    /// `start = "all"` leaves the search builtins out so E1 runs Pi's tools
    /// and nothing else.
    /// Keeps the tally of tools sessions call in `path`, and reads it back
    /// for `start = "learned"`.
    pub fn track_usage(&self, path: PathBuf) {
        *self.usage.write().unwrap() = Some(path);
    }

    /// The tally: sessions seen, calls by tool, and the session each tool
    /// was last called in.
    fn usage(&self) -> (u64, BTreeMap<String, u64>, BTreeMap<String, u64>) {
        let Some(p) = self.usage.read().unwrap().clone() else {
            return (0, BTreeMap::new(), BTreeMap::new());
        };
        let v: serde_json::Value = std::fs::read_to_string(p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let tools = serde_json::from_value(v["tools"].clone()).unwrap_or_default();
        let last = serde_json::from_value(v["last"].clone()).unwrap_or_default();
        (v["sessions"].as_u64().unwrap_or(0), tools, last)
    }

    /// Adds a finished turn's calls, its scripts' included, to the tally.
    pub(crate) fn note_usage(&self, session: &str) {
        let Some(p) = self.usage.read().unwrap().clone() else {
            return;
        };
        let Ok(events) = self.events(session) else {
            return;
        };
        let (sessions, mut tools, mut last) = self.usage();
        for e in events {
            if let EventKind::ToolCalled { tool, input, .. } = e.kind {
                // A script just saved counts as used, so it starts loaded
                // until sessions stop calling it.
                if tool == "code_save" {
                    let saved = self
                        .blobs
                        .get(&input)
                        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                        .and_then(|v| v["name"].as_str().map(str::to_string));
                    if let Some(name) = saved {
                        last.insert(name.clone(), sessions + 1);
                        tools.entry(name).or_default();
                    }
                }
                *tools.entry(tool.clone()).or_default() += 1;
                last.insert(tool, sessions + 1);
            }
        }
        let v = serde_json::json!({"sessions": sessions + 1, "tools": tools, "last": last});
        let _ = std::fs::write(p, v.to_string());
    }

    fn initial_tools(&self, start: &ToolStart, hide: &[String]) -> anyhow::Result<Vec<ToolSpec>> {
        let shown: Vec<_> = self
            .registry
            .specs()
            .into_iter()
            .filter(|t| !hide.contains(&t.name))
            .collect();
        let systems = search::systems(&shown);
        let about = self.about.read().unwrap().clone();
        let builtins = || {
            vec![
                search::tool_search_spec(&systems, &about),
                search::tool_call_spec(),
            ]
        };
        Ok(match start {
            ToolStart::Mode(StartMode::All) => self
                .registry
                .full_specs()
                .into_iter()
                .filter(|t| !is_builtin(&t.name) && !hide.contains(&t.name))
                .collect(),
            ToolStart::Mode(StartMode::Search) => builtins(),
            ToolStart::Mode(StartMode::Learned) => {
                let (sessions, used, last) = self.usage();
                // A tool no recent session called goes back behind search,
                // so the list follows what the work needs now.  A tally
                // from before `last` was kept counts every tool as recent.
                let recent = |n: &str| {
                    used.contains_key(n)
                        && last
                            .get(n)
                            .is_none_or(|&at| sessions - at.min(sessions) < FORGET_AFTER)
                };
                let all = self
                    .registry
                    .full_specs()
                    .into_iter()
                    .filter(|t| !is_builtin(&t.name) && !hide.contains(&t.name));
                if sessions < LEARN_AFTER {
                    all.collect()
                } else {
                    let (mut tools, behind): (Vec<ToolSpec>, Vec<ToolSpec>) = all.partition(|t| {
                        recent(&t.name) || matches!(t.name.as_str(), "code_run" | "code_save")
                    });
                    // Every tool left behind is named, as a model that can't see
                    // a lookup it would use makes do with a list it can.  One
                    // name stands for tools that say the same.
                    let behind: HashSet<&str> = behind.iter().map(|t| t.name.as_str()).collect();
                    let mut said = HashSet::new();
                    let known: Vec<_> = shown
                        .iter()
                        .filter(|t| t.source != "builtin" && behind.contains(t.name.as_str()))
                        .filter(|t| t.description.is_empty() || said.insert(t.description.clone()))
                        .cloned()
                        .collect();
                    let [search, call] = <[ToolSpec; 2]>::try_from(builtins()).ok().unwrap();
                    tools.push(search::with_known(search, &known));
                    tools.push(call);
                    tools
                }
            }
            ToolStart::List(names) => {
                let mut tools = Vec::new();
                for n in names.iter().filter(|n| !is_builtin(n)) {
                    let e = self.registry.get(n).ok_or_else(|| {
                        anyhow!("tools.start names {n:?}, which isn't registered")
                    })?;
                    tools.push(e.full_spec());
                }
                tools.extend(builtins());
                tools
            }
        })
    }

    /// The secret prompts shown in `session` that still wait on an answer.
    fn open_asks(&self, session: &str) -> Vec<String> {
        let secrets = self.secrets.lock().unwrap();
        let mut open: Vec<String> = secrets
            .iter()
            .filter(|(_, p)| p.session == session)
            .map(|(id, _)| id.clone())
            .collect();
        open.sort();
        open
    }

    /// Tells the session a prompt is over: answered, or let go.
    fn settled(&self, session: &str, ask: String, given: bool) {
        if let Some(s) = self.session(session) {
            let kind = match ask.starts_with("confirm-") {
                true => EventKind::ConfirmSettled {
                    ask,
                    allowed: given,
                },
                false => EventKind::SecretSettled { ask, given },
            };
            s.emit(None, kind);
        }
    }

    /// A client's answer to prompt `ask`, handed to every call waiting on it.
    fn answer(&self, kind: &str, ask: String, value: Option<String>) -> anyhow::Result<()> {
        let pending = match ask.starts_with(kind) {
            true => self.secrets.lock().unwrap().remove(&ask),
            false => None,
        };
        let Some(pending) = pending else {
            bail!("nothing is waiting on {ask:?}");
        };
        for tx in pending.waiters {
            let _ = tx.send(value.clone());
        }
        self.settled(&pending.session, ask, value.is_some());
        Ok(())
    }

    /// Stops waiting on prompt `ask`, and when no other call waits on it,
    /// tells the client to take it down.
    fn let_go(&self, session: &str, ask: &str) {
        let mut secrets = self.secrets.lock().unwrap();
        let gone = secrets.get_mut(ask).is_some_and(|p| {
            p.waiters.retain(|w| !w.is_closed());
            p.waiters.is_empty()
        });
        if gone {
            secrets.remove(ask);
            drop(secrets);
            self.settled(session, ask.to_string(), false);
        }
    }

    /// Shows a prompt in `session`, or the nearest session above it that
    /// someone watches, and waits for a client's answer: none when they
    /// said no or nobody answered in time.
    async fn prompt(
        &self,
        session: &SessionId,
        kind: &str,
        key: (String, String),
        asked: impl FnOnce(String) -> EventKind,
    ) -> anyhow::Result<Option<String>> {
        // The user watches main, not the researcher under it.
        let mut at = self.session_or_err(session)?;
        while !at.watched() {
            let up = at.parent.clone().and_then(|p| self.session(&p));
            match up {
                Some(p) => at = p,
                None => bail!("no client is attached to ask"),
            }
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = {
            let mut secrets = self.secrets.lock().unwrap();
            let joined = secrets
                .iter_mut()
                .find(|(id, p)| id.starts_with(kind) && p.key == key && p.session == at.id);
            match joined {
                Some((id, p)) => {
                    p.waiters.push(tx);
                    id.clone()
                }
                None => {
                    let id = format!("{kind}-{}", self.next_id.fetch_add(1, Ordering::SeqCst));
                    let session = at.id.clone();
                    let waiters = vec![tx];
                    let pending = Pending {
                        session,
                        key,
                        waiters,
                    };
                    secrets.insert(id.clone(), pending);
                    id
                }
            }
        };
        // Asked again, the prompt is shown again: a client that lost it
        // gets it back, and one that has it keeps the one sheet.
        at.emit(None, asked(id.clone()));
        // A write whose script was cancelled will never be sent, so its
        // prompt goes with it.  A secret's stays: the answer is still worth
        // keeping.  `rx` is named again so it's dropped before the guard looks.
        let _gone = (kind == "confirm").then(|| LetGo(self, at.id.clone(), id.clone()));
        let rx = rx;
        let answer = tokio::time::timeout(SECRET_WAIT, rx).await;
        if answer.is_err() {
            self.let_go(&at.id, &id);
        }
        Ok(answer.ok().and_then(Result::ok).flatten())
    }

    pub(crate) fn session(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.id == id)
            .cloned()
    }

    fn session_or_err(&self, id: &str) -> anyhow::Result<Arc<Session>> {
        self.session(id)
            .ok_or_else(|| anyhow!("no session {id:?}; send sessions to list them"))
    }

    /// A session by id, or a subagent by name.
    /// Closes a session and every session it started, removing them from
    /// the node.  Their traces stay.  Returns false if there was none.
    pub fn close_session(&self, id: &str, reason: &str) -> bool {
        let (gone, children) = {
            let mut all = self.sessions.lock().unwrap();
            let Some(i) = all.iter().position(|s| s.id == id) else {
                return false;
            };
            let gone = all.remove(i);
            let children: Vec<SessionId> = all
                .iter()
                .filter(|s| s.parent.as_deref() == Some(id))
                .map(|s| s.id.clone())
                .collect();
            (gone, children)
        };
        gone.close(reason);
        for c in children {
            self.close_session(&c, "its parent closed");
        }
        true
    }

    fn resolve(&self, to: &str) -> Option<Arc<Session>> {
        self.session(to).or_else(|| {
            self.sessions
                .lock()
                .unwrap()
                .iter()
                .find(|s| s.name.as_deref() == Some(to))
                .cloned()
        })
    }

    /// User input.  Starts a turn when idle, lands in the inbox otherwise.
    /// Returns the `inbox.received` seq.
    pub fn say(&self, session: &str, text: &str, from: &str) -> anyhow::Result<Seq> {
        Ok(self.session_or_err(session)?.post(from, text, false, None))
    }

    /// An inbox message; `urgent` cuts off the model call in flight.
    pub fn steer(
        &self,
        session: &str,
        text: &str,
        from: &str,
        urgent: bool,
    ) -> anyhow::Result<Seq> {
        Ok(self.session_or_err(session)?.post(from, text, urgent, None))
    }

    pub fn cancel(&self, session: &str) -> anyhow::Result<()> {
        self.session_or_err(session)?.cancel();
        Ok(())
    }

    /// The session's traced events so far, from memory.
    pub fn events(&self, session: &str) -> anyhow::Result<Vec<Event>> {
        Ok(self.session_or_err(session)?.events())
    }

    /// A payload from the blob store, by `blob:<hex>`.
    pub fn blob(&self, blob: &str) -> Option<Vec<u8>> {
        self.blobs.get(blob)
    }

    /// An in-process subscription: replay from `from`, `live`, then the stream.
    pub fn subscribe(
        &self,
        session: &str,
        from: Seq,
    ) -> anyhow::Result<UnboundedReceiver<ServerMsg>> {
        let s = self.session_or_err(session)?;
        let (tx, rx) = mpsc::unbounded_channel();
        let conn = self.next_conn.fetch_add(1, Ordering::SeqCst);
        s.attach(
            Subscriber {
                conn,
                tx,
                filter: Filter::default(),
            },
            from,
            self.open_asks(session),
        );
        Ok(rx)
    }

    /// Says `text` and waits for the turn that answers it to end.  Meant for
    /// an idle session: a busy one may end its current turn first.
    pub async fn run_turn(&self, session: &str, text: &str) -> anyhow::Result<TurnSummary> {
        let s = self.session_or_err(session)?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let conn = self.next_conn.fetch_add(1, Ordering::SeqCst);
        s.attach(
            Subscriber {
                conn,
                tx,
                filter: Filter::default(),
            },
            Seq::MAX,
            Vec::new(),
        );
        let mine = s.post("user", text, false, None);
        let mut last_text = String::new();
        let summary = loop {
            let Some(msg) = rx.recv().await else {
                break Err(anyhow!("session {session} went away"));
            };
            let ServerMsg::Event(e) = msg else { continue };
            if e.seq <= mine {
                continue;
            }
            match e.kind {
                EventKind::Message { role, text, from }
                    if role == "assistant"
                        && from.as_deref() != Some(crate::session::KEEP_FROM) =>
                {
                    last_text = text
                }
                EventKind::TurnEnded {
                    reason,
                    ms,
                    steps,
                    tokens_in,
                    tokens_out,
                    cached,
                } => {
                    break Ok(TurnSummary {
                        text: last_text,
                        steps,
                        tokens_in,
                        tokens_out,
                        cached,
                        ms,
                        reason,
                    });
                }
                _ => {}
            }
        };
        s.detach(conn);
        summary
    }

    /// An in-process client.  Every transport bridges to this.
    pub fn connect(&self) -> (UnboundedSender<ClientMsg>, UnboundedReceiver<ServerMsg>) {
        let (ctx, mut crx) = mpsc::unbounded_channel::<ClientMsg>();
        let (stx, srx) = mpsc::unbounded_channel::<ServerMsg>();
        let node = self.arc();
        let conn = Conn {
            id: self.next_conn.fetch_add(1, Ordering::SeqCst),
            tx: stx,
            filter: Filter::default(),
        };
        tokio::spawn(async move {
            while let Some(msg) = crx.recv().await {
                if let Err(e) = node.handle(&conn, msg).await {
                    let _ = conn.tx.send(ServerMsg::Error {
                        message: format!("{e:#}"),
                    });
                }
            }
            for s in node.sessions.lock().unwrap().iter() {
                s.detach(conn.id);
            }
        });
        (ctx, srx)
    }

    async fn handle(&self, conn: &Conn, msg: ClientMsg) -> anyhow::Result<()> {
        let reply = |m: ServerMsg| {
            let _ = conn.tx.send(m);
        };
        match msg {
            ClientMsg::Hello { filter, .. } => {
                *conn.filter.lock().unwrap() =
                    filter.map(|f| f.into_iter().collect::<HashSet<_>>());
                reply(ServerMsg::Welcome {
                    node: "thumbs".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    protocol: thumbs_proto::PROTOCOL,
                    sessions: self.sessions(),
                });
            }
            ClientMsg::Open {
                session,
                cwd,
                config,
                env,
            } => {
                // A session that isn't open but has a trace picks up where
                // it left off, so a node that exited loses nothing.
                let traced = session.as_deref().filter(|id| {
                    self.session(id).is_none()
                        && check_id(id).is_ok()
                        && self.opts.trace_dir.join(format!("{id}.jsonl")).exists()
                });
                let s = match traced {
                    Some(id) => {
                        let id = self.resume_session(id, cwd.map(PathBuf::from), config)?;
                        self.session(&id)
                            .ok_or_else(|| anyhow!("the resumed session closed"))?
                    }
                    None => self.open(
                        session,
                        cwd.map(PathBuf::from),
                        config,
                        None,
                        None,
                        true,
                        None,
                    )?,
                };
                if let Some(env) = env {
                    self.envs
                        .lock()
                        .unwrap()
                        .insert(s.id.clone(), Arc::new(env));
                }
                reply(ServerMsg::Opened { session: s.info() });
            }
            ClientMsg::Attach { session, from } => {
                let sub = Subscriber {
                    conn: conn.id,
                    tx: conn.tx.clone(),
                    filter: conn.filter.clone(),
                };
                let open = self.open_asks(&session);
                self.session_or_err(&session)?.attach(sub, from, open);
            }
            ClientMsg::Detach { session } => self.session_or_err(&session)?.detach(conn.id),
            ClientMsg::Say { session, text } => {
                self.say(&session, &text, "user")?;
            }
            ClientMsg::Steer {
                session,
                text,
                urgent,
            } => {
                self.steer(&session, &text, "user", urgent)?;
            }
            ClientMsg::Cancel { session } => self.cancel(&session)?,
            ClientMsg::Sessions => {
                let mut sessions = self.sessions();
                let hook = self.history_hook.read().unwrap().clone();
                for s in hook.map(|h| h()).unwrap_or_default() {
                    if !sessions.iter().any(|o| o.id == s.id) {
                        sessions.push(s);
                    }
                }
                reply(ServerMsg::Sessions { sessions })
            }
            ClientMsg::Tools => reply(ServerMsg::Tools {
                tools: self.tools(),
            }),
            ClientMsg::ToolsPut { spec, source } => {
                self.put_tool(spec, source)?;
                reply(ServerMsg::Tools {
                    tools: self.tools(),
                });
            }
            ClientMsg::Secret { ask, value } => {
                self.answer("secret-", ask, value.map(|v| v.0))?;
            }
            ClientMsg::Confirm { ask, allow } => {
                self.answer("confirm-", ask, allow.then(String::new))?;
            }
            ClientMsg::Account(ask) => {
                let hook = self.account_hook.read().unwrap().clone();
                let hook = hook.ok_or_else(|| anyhow!("this node keeps no model accounts"))?;
                hook(ask, conn.tx.clone());
            }
            ClientMsg::Icon { host } => {
                let hook = self.icon_hook.read().unwrap().clone();
                match hook {
                    Some(hook) => hook(host, conn.tx.clone()),
                    None => reply(ServerMsg::Icon {
                        host,
                        mime: String::new(),
                        data: String::new(),
                    }),
                }
            }
            ClientMsg::ToolSource { name } => {
                let entry = self
                    .registry
                    .get(&name)
                    .ok_or_else(|| anyhow::anyhow!("no tool named {name:?}"))?;
                let (language, source) = match entry.tool.source() {
                    Some((l, s)) => (l, Some(s)),
                    None => (String::new(), None),
                };
                let runs = tool_runs(&self.opts.trace_dir, &name);
                reply(ServerMsg::ToolSource {
                    name,
                    language,
                    source,
                    runs,
                });
            }
            ClientMsg::ToolsDrop { name } => {
                let entry = self
                    .registry
                    .get(&name)
                    .ok_or_else(|| anyhow::anyhow!("no tool named {name:?}"))?;
                entry
                    .tool
                    .forget()
                    .map_err(|e| anyhow::anyhow!("{name} stays: {e}"))?;
                if !self.unregister(&name) {
                    bail!("no tool named {name:?}");
                }
                reply(ServerMsg::Tools {
                    tools: self.tools(),
                });
            }
        }
        Ok(())
    }

    /// Runs one tool call as a traced pair of events under `parent`, and
    /// returns the result with the `tool.returned` seq.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_call(
        self: &Arc<Self>,
        s: &Arc<Session>,
        parent: Seq,
        call_id: String,
        name: &str,
        args: &str,
        check: Check,
        cancel: CancellationToken,
    ) -> (ToolResult, Seq) {
        let entry = if is_builtin(name) {
            None
        } else {
            self.registry.get(name)
        };
        let version = entry.as_ref().map_or(1, |e| e.spec.version);
        let called = s.emit(
            Some(parent),
            EventKind::ToolCalled {
                call_id: call_id.clone(),
                tool: name.into(),
                version,
                args: preview(args),
                input: self.blobs.put(args.as_bytes()),
            },
        );
        let t0 = Instant::now();
        let script = entry.as_ref().is_some_and(|e| e.spec.source == "script");
        let read = s.config.tools.cache_reads && is_read(name);
        let key = (
            name.to_string(),
            serde_json::from_str::<Value>(args)
                .map_or_else(|_| args.to_string(), |v| v.to_string()),
        );
        let gate = read.then(|| {
            s.reading
                .lock()
                .unwrap()
                .entry(key.clone())
                .or_default()
                .clone()
        });
        let _held = match &gate {
            Some(g) => Some(g.lock().await),
            None => None,
        };
        let cached = read
            .then(|| s.reads.lock().unwrap().get(&key).cloned())
            .flatten();
        let r = match cached {
            Some(r) => r,
            None => {
                self.dispatch(s, called, name, args, entry.map(|e| e.tool), check, cancel)
                    .await
            }
        };
        if read {
            if r.ok {
                s.reads.lock().unwrap().insert(key, r.clone());
            }
        } else if !script && !COMPOSITE.contains(&name) {
            // Anything else may have written; a composite's own calls come
            // through here and say for themselves.
            s.reads.lock().unwrap().clear();
        }
        let returned = s.emit(
            Some(called),
            EventKind::ToolReturned {
                call_id,
                tool: name.into(),
                ok: r.ok,
                ms: t0.elapsed().as_millis() as u64,
                preview: preview(&r.content),
                output: self.blobs.put(r.content.as_bytes()),
                bytes: r.content.len() as u64,
                effect: match r.effect {
                    Effect::None => String::new(),
                    Effect::Changed => "changed".into(),
                    Effect::Ran => "ran".into(),
                },
            },
        );
        (r, returned)
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch(
        self: &Arc<Self>,
        s: &Arc<Session>,
        called: Seq,
        name: &str,
        args: &str,
        tool: Option<Arc<dyn Tool>>,
        check: Check,
        cancel: CancellationToken,
    ) -> ToolResult {
        // Pi looks the tool up before it reads the arguments, and has no
        // tool_call, so its words only fit a session without one.
        let pi = check == Check::Loaded
            && self.opts.defaults.builtins.text == ToolWords::Pi
            && !s.has_tool_call();
        if pi && ((tool.is_none() && !is_builtin(name)) || !s.can_call_directly(name)) {
            return ToolResult::err(format!("Tool {name} not found"));
        }
        let input: Value = if pi {
            match pi_arguments(args) {
                Ok(v) => v,
                Err(e) => {
                    return ToolResult::err(format!(
                        "Invalid arguments for tool \"{name}\": {e}\n\nReceived arguments:\n{args}"
                    ));
                }
            }
        } else if args.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str(args) {
                Ok(v) => v,
                Err(e) => {
                    return ToolResult::err(format!(
                        "the arguments for {name} are not valid JSON ({e}). Send one JSON object matching its input schema."
                    ));
                }
            }
        };
        if s.hides(name) {
            return ToolResult::err(hidden(name));
        }
        // A tool named exactly needs no search to find it: the model knew
        // it, and refusing costs a turn.  A session with no tool_call keeps
        // the list it was given.
        if check == Check::Loaded && !s.can_call_directly(name) {
            if !(s.has_tool_call() && tool.is_some()) {
                return ToolResult::err(not_loaded(s, name));
            }
            s.mark_found(&[name.into()]);
        }
        let cx = ToolCx {
            session: s.id.clone(),
            cwd: s.cwd.clone(),
            call_seq: called,
            host: self.clone(),
            cancel,
        };
        match name {
            TOOL_SEARCH => self.tool_search(s, &cx, input).await,
            TOOL_CALL => self.tool_call(s, &cx, input).await,
            _ => match tool {
                None => ToolResult::err(not_loaded(s, name)),
                Some(t) => {
                    let mut input = input;
                    fit_types(&t.spec().input_schema, &mut input);
                    let cancel = cx.cancel.clone();
                    tokio::select! {
                        r = t.call(cx, input) => r,
                        _ = cancel.cancelled() => ToolResult::err("cancelled"),
                    }
                }
            },
        }
    }

    /// The `tool_search` builtin (rule 10).
    async fn tool_search(&self, s: &Arc<Session>, cx: &ToolCx, input: Value) -> ToolResult {
        let req: SearchRequest = match serde_json::from_value(input) {
            Ok(r) => r,
            Err(e) => {
                return ToolResult::err(format!(
                    "tool_search takes {{\"looking_for\", \"goal\", \"domains\"}}: {e}"
                ));
            }
        };
        let Some(searcher) = self
            .searchers
            .read()
            .unwrap()
            .get(&s.config.tools.searcher)
            .cloned()
        else {
            return ToolResult::err(format!(
                "searcher {:?} is gone from the node",
                s.config.tools.searcher
            ));
        };
        let candidates: Vec<Arc<ToolSpec>> = self
            .registry
            .specs()
            .into_iter()
            .filter(|t| !is_builtin(&t.name) && !s.is_loaded(&t.name) && !s.hides(&t.name))
            .collect();
        let res = searcher.search(&req, &candidates).await;
        let offered: HashSet<&str> = candidates.iter().map(|t| t.name.as_str()).collect();
        let found: Vec<ToolSpec> = res
            .found
            .iter()
            .filter(|n| offered.contains(n.as_str()))
            .filter_map(|n| self.registry.get(n).map(|e| e.full_spec()))
            .collect();
        let names: Vec<String> = found.iter().map(|t| t.name.clone()).collect();
        s.mark_found(&names);
        s.emit(
            Some(cx.call_seq),
            EventKind::ToolSearched {
                looking_for: req.looking_for,
                goal: req.goal,
                domains: req.domains,
                searcher: searcher.name(),
                found: names,
            },
        );
        let schemas = match s.config.tools.loading {
            Loading::Inline => s.config.tools.schemas,
            Loading::List => 0,
        };
        ToolResult::ok(search::render(&found, res.note.as_deref(), schemas))
    }

    /// The `tool_call` builtin: runs a found tool, traced under its own name.
    async fn tool_call(
        self: &Arc<Self>,
        s: &Arc<Session>,
        cx: &ToolCx,
        input: Value,
    ) -> ToolResult {
        let Some(name) = input.get("name").and_then(Value::as_str) else {
            return ToolResult::err("tool_call takes {\"name\": \"<tool>\", \"input\": {...}}");
        };
        if is_builtin(name) {
            return ToolResult::err(format!("call {name} directly, not through tool_call"));
        }
        if s.hides(name) {
            return ToolResult::err(hidden(name));
        }
        if !s.has_found(name) && !s.is_loaded(name) && self.registry.get(name).is_some() {
            s.mark_found(&[name.into()]);
        }
        if !s.has_found(name) && !s.is_loaded(name) {
            return ToolResult::err(format!(
                "there is no tool named {name}. Call tool_search to find one."
            ));
        }
        let inner = match input.get("input").cloned().unwrap_or(json!({})) {
            // Small models often send the input as a JSON string.
            Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
            v => v,
        };
        let (call_id, args) = (format!("{}.call", cx.call_seq), inner.to_string());
        let run = self.run_call(
            s,
            cx.call_seq,
            call_id,
            name,
            &args,
            Check::Any,
            cx.cancel.child_token(),
        );
        Box::pin(run).await.0
    }

    pub fn sessions(&self) -> Vec<SessionInfo> {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.info())
            .collect()
    }

    /// Every registered tool.  The search builtins aren't in the registry.
    pub fn tools(&self) -> Vec<ToolSpec> {
        self.registry.full_specs()
    }

    pub fn trace_dir(&self) -> PathBuf {
        self.opts.trace_dir.clone()
    }

    /// Builds a tool from a client's spec and source and registers it,
    /// returning its version.
    /// Records what a connected system says it holds (an MCP server's
    /// instructions, an adapter's description), first sentence only, for the
    /// list of systems in tool_search.  Sessions opened after see it.
    pub fn describe_system(&self, name: &str, about: &str) {
        let first = about.split_inclusive(". ").next().unwrap_or("").trim();
        let first: String = first.chars().take(160).collect();
        if !first.is_empty() {
            self.about.write().unwrap().insert(name.into(), first);
        }
    }

    pub fn put_tool(&self, spec: ToolSpec, source: ToolSource) -> anyhow::Result<u32> {
        let hook = self.put_hook.read().unwrap().clone();
        let tool = match hook {
            Some(h) => h(spec, source)?,
            None => sources::default_put(spec, source, || {
                (self.opts.model_factory)(&self.opts.defaults.model)
            })?,
        };
        Ok(self.register(tool))
    }
}

struct Conn {
    id: u64,
    tx: UnboundedSender<ServerMsg>,
    filter: Filter,
}

/// The tool list as the session's config words and orders it.  A stable
/// sort, so tools `tool_order` doesn't name keep the registry's order.
fn shape_tools(mut tools: Vec<ToolSpec>, config: &SessionConfig) -> Vec<ToolSpec> {
    for t in &mut tools {
        if let Some(text) = config.tool_text.get(&t.name) {
            if let Some(d) = &text.description {
                t.description = d.clone();
            }
            if let Some(s) = &text.input_schema {
                t.input_schema = s.clone();
            }
        }
    }
    let order = &config.tool_order;
    tools.sort_by_key(|t| {
        order
            .iter()
            .position(|n| *n == t.name)
            .unwrap_or(order.len())
    });
    tools
}

fn not_loaded(s: &Session, name: &str) -> String {
    if s.has_tool_call() {
        format!(
            "{name} isn't in your tool list. If tool_search found it, call it with tool_call {{\"name\": \"{name}\", \"input\": {{...}}}}; otherwise search for it first."
        )
    } else {
        let names: Vec<&str> = s.loaded.iter().map(|t| t.name.as_str()).collect();
        format!(
            "there is no tool named {name}. Your tools are: {}.",
            names.join(", ")
        )
    }
}

/// A call's arguments as Pi reads them, for `builtins.text = "pi"`: a parse
/// that fails is tried again with raw control characters and stray
/// backslashes inside strings escaped, so a call Pi would run runs here
/// too.  Anything but an object is refused.  A parse that still fails gives
/// serde_json's reason where Pi gives JavaScriptCore's.
fn pi_arguments(args: &str) -> Result<Value, String> {
    if args.trim().is_empty() {
        return Ok(json!({}));
    }
    let v: Value = serde_json::from_str(args)
        .or_else(|e| {
            let fixed = repair_json(args);
            if fixed == args {
                Err(e)
            } else {
                serde_json::from_str(&fixed)
            }
        })
        .map_err(|e| e.to_string())?;
    if v.is_object() {
        Ok(v)
    } else {
        Err("Tool arguments must be a JSON object".into())
    }
}

/// Pi's `repairJson`.
fn repair_json(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let mut in_string = false;
    let mut chars = json.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            in_string = !in_string;
        }
        if !in_string || c == '"' {
            out.push(c);
            continue;
        }
        match c {
            '\\' => match chars.peek().copied() {
                Some('u') => {
                    let hex: String = chars.clone().skip(1).take(4).collect();
                    if hex.len() == 4 && hex.chars().all(|h| h.is_ascii_hexdigit()) {
                        out.push_str("\\u");
                        out.push_str(&hex);
                        chars.nth(4);
                    } else {
                        out.push_str("\\\\");
                    }
                }
                Some(n) if "\"\\/bfnrt".contains(n) => {
                    out.push('\\');
                    out.push(n);
                    chars.next();
                }
                _ => out.push_str("\\\\"),
            },
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Ids name trace files, so they stay filename-safe.
fn check_id(id: &str) -> anyhow::Result<()> {
    let ok = !id.is_empty()
        && !id.starts_with('.')
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if ok {
        Ok(())
    } else {
        bail!("bad session id {id:?}: use letters, digits, '-', '_' and '.'")
    }
}

/// The longest the harness waits for someone to answer a prompt.
const SECRET_WAIT: std::time::Duration = std::time::Duration::from_secs(600);

#[async_trait]
impl Host for Node {
    async fn ask_secret(
        &self,
        session: &SessionId,
        ask: SecretAsk,
    ) -> anyhow::Result<Option<String>> {
        let key = (ask.connection.clone(), ask.name.clone());
        let asked = |id| EventKind::SecretAsked {
            ask: id,
            connection: ask.connection,
            name: ask.name,
            why: ask.why,
            hidden: ask.hidden,
        };
        self.prompt(session, "secret", key, asked).await
    }

    async fn confirm(
        &self,
        session: &SessionId,
        connection: &str,
        what: &str,
    ) -> anyhow::Result<bool> {
        let key = (connection.to_string(), what.to_string());
        let asked = |id| EventKind::ConfirmAsked {
            ask: id,
            connection: connection.to_string(),
            what: what.to_string(),
        };
        Ok(self.prompt(session, "confirm", key, asked).await?.is_some())
    }

    async fn invoke(&self, parent: &ToolCx, name: &str, input: Value) -> ToolResult {
        let Some(s) = self.session(&parent.session) else {
            return ToolResult::err(format!("no session {}", parent.session));
        };
        let call_id = format!(
            "{}.{}",
            parent.call_seq,
            self.next_id.fetch_add(1, Ordering::SeqCst)
        );
        let node = self.arc();
        let args = input.to_string();
        let run = node.run_call(
            &s,
            parent.call_seq,
            call_id,
            name,
            &args,
            Check::Any,
            parent.cancel.child_token(),
        );
        Box::pin(run).await.0
    }

    fn emit(&self, session: &SessionId, parent: Option<Seq>, kind: EventKind) -> Seq {
        self.session(session).map_or(0, |s| s.emit(parent, kind))
    }

    fn kept(&self, session: &SessionId, id: &str) -> Option<String> {
        let n: usize = id.strip_prefix('r')?.parse().ok()?;
        self.session(session)?
            .kept
            .lock()
            .unwrap()
            .get(n.checked_sub(1)?)
            .cloned()
    }

    async fn spawn_agent(
        &self,
        parent: &SessionId,
        name: &str,
        task: &str,
        config: Option<Value>,
    ) -> anyhow::Result<SessionId> {
        let p = self.session_or_err(parent)?;
        let base: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let base = if base.is_empty() {
            "agent".to_string()
        } else {
            base
        };
        let mut id = base.clone();
        let mut n = 1;
        while self.session(&id).is_some() {
            n += 1;
            id = format!("{base}-{n}");
        }
        let child = self.open(
            Some(id.clone()),
            Some(p.cwd.clone()),
            config,
            Some(p.id.clone()),
            Some(name.into()),
            true,
            None,
        )?;
        p.emit(
            None,
            EventKind::AgentSpawned {
                name: name.into(),
                session: id.clone(),
            },
        );
        child.post(&p.label(), task, false, None);
        Ok(id)
    }

    async fn ask_agent(
        &self,
        parent: &SessionId,
        name: &str,
        task: &str,
        config: Option<Value>,
    ) -> anyhow::Result<String> {
        let p = self.session_or_err(parent)?;
        let mut id = name.to_string();
        let mut n = 1;
        while self.session(&id).is_some() {
            n += 1;
            id = format!("{name}-{n}");
        }
        let child = self.open(
            Some(id.clone()),
            Some(p.cwd.clone()),
            config,
            Some(p.id.clone()),
            Some(name.into()),
            true,
            None,
        )?;
        p.emit(
            None,
            EventKind::AgentSpawned {
                name: name.into(),
                session: id.clone(),
            },
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        child.answer_to(tx);
        child.post(&p.label(), task, false, None);
        let reply = rx.await;
        self.close_session(&id, "answered");
        reply.map_err(|_| anyhow!("{name} closed without answering"))
    }

    async fn send(&self, from: &SessionId, to: &str, text: &str) -> anyhow::Result<()> {
        let target = self
            .resolve(to)
            .ok_or_else(|| anyhow!("no session or agent named {to:?}"))?;
        let label = self
            .session(from)
            .map_or_else(|| format!("agent:{from}"), |s| s.label());
        target.post(&label, text, false, None);
        Ok(())
    }

    async fn stop_agent(&self, parent: &SessionId, name: &str) -> anyhow::Result<SessionId> {
        let child = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .find(|s| {
                s.parent.as_deref() == Some(parent.as_str())
                    && (s.id == name || s.name.as_deref() == Some(name))
            })
            .cloned()
            .ok_or_else(|| anyhow!("{name} isn't a running subagent you started"))?;
        self.close_session(&child.id, "stopped by its parent");
        Ok(child.id.clone())
    }

    fn sessions(&self) -> Vec<SessionInfo> {
        Node::sessions(self)
    }

    fn tools(&self) -> Vec<ToolSpec> {
        Node::tools(self)
    }

    async fn put_tool(&self, spec: ToolSpec, source: ToolSource) -> anyhow::Result<u32> {
        Node::put_tool(self, spec, source)
    }

    fn session_env(&self, session: &SessionId) -> Option<Arc<BTreeMap<String, String>>> {
        let mut id = Some(session.clone());
        while let Some(s) = id {
            if let Some(env) = self.envs.lock().unwrap().get(&s) {
                return Some(env.clone());
            }
            id = self.session(&s).and_then(|s| s.parent.clone());
        }
        None
    }

    fn trace_dir(&self) -> PathBuf {
        Node::trace_dir(self)
    }

    fn put_blob(&self, bytes: &[u8]) -> thumbs_proto::BlobRef {
        self.blobs.put(bytes)
    }
}

/// Every `tool.returned` for `name` in the traces under `dir`, oldest first.
/// Lines that can't name the tool are skipped before they're parsed.
fn tool_runs(dir: &std::path::Path, name: &str) -> Vec<thumbs_proto::ToolRun> {
    const MOST: usize = 500;
    let quoted = format!("\"tool\":\"{name}\"");
    let mut runs = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return runs;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            if !line.contains("tool.returned") || !line.contains(&quoted) {
                continue;
            }
            let Ok(e) = serde_json::from_str::<thumbs_proto::Event>(line) else {
                continue;
            };
            if let EventKind::ToolReturned { tool, ok, ms, .. } = e.kind
                && tool == name
            {
                runs.push(thumbs_proto::ToolRun {
                    session: e.session,
                    at: e.at,
                    ms,
                    ok,
                });
            }
        }
    }
    runs.sort_by(|a, b| a.at.cmp(&b.at));
    let cut = runs.len().saturating_sub(MOST);
    runs.split_off(cut)
}

/// The session's config as its trace keeps it, with the model's secrets
/// out (rule 28): a key in the config file, or a header such as
/// `Authorization`, would otherwise sit in every trace.  Where a key comes
/// from (`api_key_env`, `api_key_cmd`) stays.
fn traced_config(config: &SessionConfig) -> anyhow::Result<Value> {
    let mut v = serde_json::to_value(config)?;
    if let Some(model) = v.get_mut("model").and_then(Value::as_object_mut) {
        for (k, val) in model.iter_mut() {
            let secret = ["key", "token", "secret", "password"]
                .iter()
                .any(|w| k.ends_with(w));
            if (secret && !val.is_null()) || k == "headers" && val.is_object() {
                match val {
                    Value::Object(h) => h.values_mut().for_each(|x| *x = json!("[redacted]")),
                    other => *other = json!("[redacted]"),
                }
            }
        }
    }
    Ok(v)
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_trace_never_keeps_the_models_secrets() {
        let mut c = SessionConfig::default();
        c.model.extra.insert("api_key".into(), json!("sk-live-1"));
        c.model
            .extra
            .insert("api_key_cmd".into(), json!("pass show key"));
        c.model.api_key_env = Some("KEY".into());
        c.model
            .headers
            .insert("Authorization".into(), "Bearer t0k".into());
        let v = super::traced_config(&c).unwrap();
        let text = v.to_string();
        assert!(
            !text.contains("sk-live-1") && !text.contains("t0k"),
            "{text}"
        );
        assert_eq!(v["model"]["api_key"], "[redacted]");
        assert_eq!(v["model"]["headers"]["Authorization"], "[redacted]");
        assert_eq!(v["model"]["api_key_cmd"], "pass show key");
        assert_eq!(v["model"]["api_key_env"], "KEY");
    }
    use super::*;

    #[test]
    fn a_tools_runs_come_from_every_sessions_trace() {
        let dir = std::env::temp_dir().join(format!("thumbs-runs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let line = |s: &str, seq: u64, at: &str, tool: &str, ms: u64, ok: bool| {
            serde_json::to_string(&Event {
                seq,
                parent: None,
                session: s.into(),
                at: at.into(),
                kind: EventKind::ToolReturned {
                    call_id: format!("c{seq}"),
                    tool: tool.into(),
                    ok,
                    ms,
                    preview: String::new(),
                    output: String::new(),
                    bytes: 0,
                    effect: String::new(),
                },
            })
            .unwrap()
        };
        std::fs::write(
            dir.join("main.jsonl"),
            [
                line(
                    "main",
                    1,
                    "2026-12-08T10:00:00.000Z",
                    "repo_popularity",
                    300,
                    true,
                ),
                line("main", 2, "2026-12-08T10:01:00.000Z", "other", 9, true),
            ]
            .join("\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("soccer.jsonl"),
            line(
                "soccer",
                1,
                "2026-12-07T09:00:00.000Z",
                "repo_popularity",
                1200,
                false,
            ),
        )
        .unwrap();
        let runs = tool_runs(&dir, "repo_popularity");
        std::fs::remove_dir_all(&dir).unwrap();
        let got: Vec<(&str, u64, bool)> = runs
            .iter()
            .map(|r| (r.session.as_str(), r.ms, r.ok))
            .collect();
        assert_eq!(got, vec![("soccer", 1200, false), ("main", 300, true)]);
    }
}

#[cfg(test)]
mod fit_tests {
    use super::fit_types;
    use serde_json::json;

    #[test]
    fn a_quoted_number_or_boolean_becomes_what_its_schema_says() {
        let schema = json!({"type": "object", "properties": {
            "startsAt": {"type": "integer"}, "room": {"type": "string"}, "rate": {"type": "number"},
            "all": {"type": "boolean"}, "ids": {"type": "array", "items": {"type": "integer"}}}});
        let mut v = json!({"startsAt": "1773831600", "room": "12", "rate": " 2.5", "all": "true",
                           "ids": ["3", 4, "x"], "other": "7"});
        fit_types(&schema, &mut v);
        assert_eq!(
            v,
            json!({"startsAt": 1773831600, "room": "12", "rate": 2.5, "all": true,
                             "ids": [3, 4, "x"], "other": "7"})
        );
    }
}

#[cfg(test)]
mod read_tests {
    use super::{is_get, is_read};

    #[test]
    fn a_get_fetches_one_record_and_a_list_or_search_does_not() {
        for n in [
            "workspace__getRoom",
            "people__employee-get",
            "tracker__get_user",
        ] {
            assert!(is_get(n), "{n}");
        }
        for n in [
            "workspace__listRooms",
            "tracker__search_tickets",
            "billing__budget-list",
            "tracker__set_target",
        ] {
            assert!(!is_get(n), "{n}");
        }
    }

    #[test]
    fn a_read_is_named_for_reading_in_any_style() {
        for n in [
            "workspace__listMessages",
            "billing__expenses-list",
            "people__employee-get",
            "tracker__count_tickets",
            "crm__searchAccounts",
            "code__list_pull_requests_v2",
        ] {
            assert!(is_read(n), "{n}");
        }
        for n in [
            "tracker__update_ticket",
            "billing__invoice-mark-paid",
            "code__request_review_pull_request",
            "workspace__sendMessage",
            "code_run",
            "crm__winOpportunity",
            "list_and_delete",
        ] {
            assert!(!is_read(n), "{n}");
        }
    }
}
