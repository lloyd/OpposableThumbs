//! Everything the screen shows, as plain data.  The network and the keyboard
//! both feed [`App`], and rendering only reads it, so the whole client can be
//! tested without a terminal or a node.  The keys, the slash commands and
//! the transcript's shape copy Claude Code's.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;
use thumbs_proto::{
    AccountAsk, Accounts, ClientMsg, EventKind, Hidden, Rating, Seq, ServerMsg, SessionInfo,
    SessionState,
};

/// The client name sent in `hello`, and the prefix of the node's `from` tag
/// for messages typed here.
pub const CLIENT: &str = "tui";

/// The slash commands, as Claude Code names them.
pub const COMMANDS: &[(&str, &str)] = &[
    ("/clear", "Start a new session"),
    ("/cost", "Show the tokens and time this session has used"),
    ("/exit", "Exit"),
    ("/help", "Show help"),
    (
        "/login",
        "Connect an Anthropic, OpenAI or Gemini key, or a ChatGPT plan",
    ),
    ("/logout", "Remove a connected account"),
    ("/mcp", "Show the MCP servers and their tools"),
    ("/model", "Pick the model that answers"),
    ("/resume", "Resume a session"),
    ("/status", "Show the session, model and node"),
];

/// How long a first Ctrl-C waits for a second before it's forgotten.
const QUIT_WINDOW: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq)]
pub enum Conn {
    Connecting,
    Connected,
    Disconnected(String),
}

/// What the network task tells the UI.
#[derive(Clone, Debug, PartialEq)]
pub enum NetEvent {
    Connecting,
    Connected,
    Disconnected(String),
    /// The node no longer has the events we saw (it restarted), so what it
    /// replays is already on screen.
    Reset,
    Msg(ServerMsg),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolOutcome {
    pub ok: bool,
    pub ms: u64,
    pub preview: String,
    /// When it returned, in ms since the epoch, from the event.
    pub ended: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    /// The box a session starts with.
    Welcome {
        cwd: String,
    },
    /// What a person typed.  `tag` says how it reached the session
    /// (`queued` while the agent works, `urgent`).
    User {
        from: Option<String>,
        text: String,
        tag: Option<String>,
    },
    Assistant {
        text: String,
        streaming: bool,
    },
    Tool {
        call_id: String,
        tool: String,
        args: String,
        outcome: Option<ToolOutcome>,
        /// When it was called, in ms since the epoch, from the event.
        started: u64,
        /// What the model calls that led to it cost, in and out.
        tokens: u64,
    },
    Inbox {
        from: String,
        text: String,
        urgent: bool,
    },
    Ask {
        text: String,
    },
    /// Lines a slash command printed.
    Info {
        lines: Vec<String>,
    },
    Note {
        text: String,
        error: bool,
    },
}

impl Entry {
    /// Whether it can go into the terminal's scrollback, where it can't
    /// change any more.
    pub fn done(&self) -> bool {
        match self {
            Entry::Assistant { streaming, .. } => !streaming,
            Entry::Tool { outcome, .. } => outcome.is_some(),
            _ => true,
        }
    }
}

/// A list to pick from, in place of the hints under the prompt.
#[derive(Clone, Debug, PartialEq)]
pub struct Menu {
    pub kind: MenuKind,
    pub title: String,
    pub items: Vec<Item>,
    /// Which of the shown items is picked.
    pub selected: usize,
    /// What's typed to narrow the list.
    pub filter: String,
}

impl Menu {
    /// The items the filter keeps, every word of it in the label or detail.
    pub fn shown(&self) -> Vec<&Item> {
        let words: Vec<String> = self
            .filter
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        self.items
            .iter()
            .filter(|i| {
                let hay = format!("{} {}", i.label, i.detail).to_lowercase();
                words.iter().all(|w| hay.contains(w))
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum MenuKind {
    Sessions,
    Models,
    Login,
    Logout,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub label: String,
    pub detail: String,
    /// What choosing it means, for its menu: a session id, `provider/model`,
    /// a provider.
    pub value: String,
    pub current: bool,
}

/// A secret typed into the prompt, shown as stars and sent to the node
/// alone (README rule 32).
#[derive(Clone, Debug, PartialEq)]
pub struct Secret {
    /// The node's ask, or `None` for a key `/login` is connecting.
    pub ask: Option<String>,
    pub provider: String,
    pub title: String,
    pub why: String,
    pub value: String,
}

/// The prompt's text and where the cursor is in it, in bytes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Input {
    pub text: String,
    pub cursor: usize,
    /// What the last kill took, for Ctrl-Y to put back.
    killed: String,
    /// Whether the last edit was a kill, which the next one adds to.
    killing: bool,
}

impl Input {
    pub fn insert(&mut self, s: &str) {
        self.killing = false;
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    pub fn set(&mut self, s: String) {
        self.killing = false;
        self.cursor = s.len();
        self.text = s;
    }

    fn take(&mut self) -> String {
        self.killing = false;
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    fn prev(&self, at: usize) -> usize {
        self.text[..at].char_indices().last().map_or(0, |(i, _)| i)
    }

    fn next(&self, at: usize) -> usize {
        self.text[at..]
            .chars()
            .next()
            .map_or(at, |c| at + c.len_utf8())
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    /// The start of the word before the cursor, as Emacs counts words.
    fn word_left(&self) -> usize {
        let word = self.text[..self.cursor].trim_end_matches(|c: char| !c.is_alphanumeric());
        word.trim_end_matches(char::is_alphanumeric).len()
    }

    /// The end of the word after the cursor.
    fn word_right(&self) -> usize {
        let word = self.text[self.cursor..].trim_start_matches(|c: char| !c.is_alphanumeric());
        self.text.len() - word.trim_start_matches(char::is_alphanumeric).len()
    }

    /// Moves to the line above or below, at the same column or its end.
    fn move_line(&mut self, up: bool) {
        let (start, end) = (self.line_start(), self.line_end());
        let to = match up {
            true if start > 0 => self.text[..start - 1].rfind('\n').map_or(0, |i| i + 1),
            false if end < self.text.len() => end + 1,
            _ => return,
        };
        let column = self.text[start..self.cursor].chars().count();
        let line = self.text[to..].split('\n').next().unwrap_or("");
        self.cursor = to
            + line
                .char_indices()
                .nth(column)
                .map_or(line.len(), |(i, _)| i);
    }

    /// Cuts from the cursor to `to`, on either side of it.
    fn kill(&mut self, to: usize, more: bool) {
        let start = to.min(self.cursor);
        let cut: String = self.text.drain(start..to.max(self.cursor)).collect();
        self.killing = more || !cut.is_empty();
        if !more && !cut.is_empty() {
            self.killed.clear();
        }
        let at = if to < self.cursor {
            0
        } else {
            self.killed.len()
        };
        self.killed.insert_str(at, &cut);
        self.cursor = start;
    }

    /// Swaps the characters around the cursor, or the last two at a line's end.
    fn transpose(&mut self) {
        let at = if self.cursor == self.line_end() {
            self.prev(self.cursor)
        } else {
            self.cursor
        };
        if at <= self.line_start() {
            return;
        }
        let (from, to) = (self.prev(at), self.next(at));
        let swapped = format!("{}{}", &self.text[at..to], &self.text[from..at]);
        self.text.replace_range(from..to, &swapped);
        self.cursor = to;
    }

    fn edit(&mut self, code: KeyCode, ctrl: bool, alt: bool) -> bool {
        let more = std::mem::take(&mut self.killing);
        match code {
            KeyCode::Left if ctrl || alt => self.cursor = self.word_left(),
            KeyCode::Right if ctrl || alt => self.cursor = self.word_right(),
            KeyCode::Char('b') if alt => self.cursor = self.word_left(),
            KeyCode::Char('f') if alt => self.cursor = self.word_right(),
            KeyCode::Char('d') if alt => self.kill(self.word_right(), more),
            KeyCode::Char('<') if alt => self.cursor = 0,
            KeyCode::Char('>') if alt => self.cursor = self.text.len(),
            KeyCode::Up => self.move_line(true),
            KeyCode::Down => self.move_line(false),
            KeyCode::Char('t') if ctrl => self.transpose(),
            KeyCode::Char('y') if ctrl => {
                let killed = self.killed.clone();
                self.insert(&killed);
            }
            KeyCode::Char('d') if ctrl => return self.edit(KeyCode::Delete, false, false),
            KeyCode::Left => self.cursor = self.prev(self.cursor),
            KeyCode::Right => self.cursor = self.next(self.cursor),
            KeyCode::Home => self.cursor = self.line_start(),
            KeyCode::End => self.cursor = self.line_end(),
            KeyCode::Char('a') if ctrl => self.cursor = self.line_start(),
            KeyCode::Char('e') if ctrl => self.cursor = self.line_end(),
            KeyCode::Char('b') if ctrl => self.cursor = self.prev(self.cursor),
            KeyCode::Char('f') if ctrl => self.cursor = self.next(self.cursor),
            KeyCode::Char('u') if ctrl => self.kill(self.line_start(), more),
            KeyCode::Char('k') if ctrl => {
                // At a line's end there's only its newline left to take.
                let end = match self.line_end() {
                    end if end == self.cursor => self.next(end),
                    end => end,
                };
                self.kill(end, more);
            }
            KeyCode::Char('w') if ctrl => {
                let before = self.text[..self.cursor].trim_end();
                let start = before.trim_end_matches(|c: char| !c.is_whitespace()).len();
                self.kill(start, more);
            }
            KeyCode::Backspace if alt => self.kill(self.word_left(), more),
            KeyCode::Backspace if self.cursor > 0 => {
                let at = self.prev(self.cursor);
                self.text.replace_range(at..self.cursor, "");
                self.cursor = at;
            }
            KeyCode::Delete if self.cursor < self.text.len() => {
                let to = self.next(self.cursor);
                self.text.replace_range(self.cursor..to, "");
            }
            KeyCode::Char(c) if !ctrl => self.insert(c.encode_utf8(&mut [0; 4])),
            _ => return false,
        }
        true
    }
}

/// Lives for one keypress, so its size doesn't matter.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Action {
    Send(ClientMsg),
    Quit,
}

#[derive(Clone, Debug)]
pub struct App {
    pub session: String,
    /// Where new sessions open, and the environment their commands get.
    pub cwd: String,
    pub env: Option<BTreeMap<String, String>>,
    /// The session config `/clear` opens with, such as a picked model.
    pub config: Option<Value>,
    pub model: String,
    pub state: SessionState,
    pub conn: Conn,
    /// True once the node said the replay caught up.
    pub live: bool,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cached: u64,
    pub turns: u64,
    pub turn_ms: u64,
    pub entries: Vec<Entry>,
    /// How many of `entries` are in the terminal's scrollback already.
    pub printed: usize,
    /// How much of the next entry's text is, when it's a message still
    /// streaming that goes up a paragraph at a time.
    pub printed_text: usize,
    /// What the session is working toward, as the node names it.
    pub goal: String,
    /// Tokens the model calls since the last tool call spent.
    tokens_since_tool: u64,
    pub input: Input,
    pub history: Vec<String>,
    history_at: Option<usize>,
    /// Which slash command the popup has picked.
    pub slash: usize,
    pub expanded: bool,
    pub menu: Option<Menu>,
    pub secret: Option<Secret>,
    pub accounts: Option<Accounts>,
    /// When the turn running now started, and its tokens so far.
    pub working_since: Option<Instant>,
    pub turn_tokens: u64,
    /// The first Ctrl-C, waiting for a second.
    pub quit_armed: Option<Instant>,
    /// A prompt to send once the session is live.
    pub pending: Option<String>,
    /// Waiting on `opened` for a new or resumed session.
    pub switching: bool,
    /// While a reset's replay runs, what it adds is on screen already.
    replaying: bool,
    want_mcp: bool,
    last_attempt: u64,
    /// Writes waiting on a yes or no, oldest first: the ask and the request.
    pub confirms: Vec<(String, String)>,
    last_seq: Option<Seq>,
}

impl App {
    pub fn new(session: impl Into<String>) -> App {
        App {
            session: session.into(),
            cwd: String::new(),
            env: None,
            config: None,
            model: String::new(),
            state: SessionState::Idle,
            conn: Conn::Connecting,
            live: false,
            tokens_in: 0,
            tokens_out: 0,
            cached: 0,
            turns: 0,
            turn_ms: 0,
            entries: Vec::new(),
            printed: 0,
            printed_text: 0,
            goal: String::new(),
            tokens_since_tool: 0,
            input: Input::default(),
            history: Vec::new(),
            history_at: None,
            slash: 0,
            expanded: false,
            menu: None,
            secret: None,
            accounts: None,
            working_since: None,
            turn_tokens: 0,
            quit_armed: None,
            pending: None,
            switching: false,
            replaying: false,
            want_mcp: false,
            last_attempt: 0,
            confirms: Vec::new(),
            last_seq: None,
        }
    }

    /// Share of prompt tokens the model served from its cache, 0 to 100.
    pub fn cached_pct(&self) -> u64 {
        (self.cached * 100).checked_div(self.tokens_in).unwrap_or(0)
    }

    /// The slash commands matching what's typed, when the prompt is one.
    pub fn slash_matches(&self) -> Vec<(&'static str, &'static str)> {
        let t = self.input.text.as_str();
        if !t.starts_with('/') || t.contains(char::is_whitespace) || self.secret.is_some() {
            return vec![];
        }
        COMMANDS
            .iter()
            .copied()
            .filter(|(name, _)| name.starts_with(t))
            .collect()
    }

    /// The prompt to send now the session is live, once.
    pub fn ready_prompt(&mut self) -> Option<String> {
        if !self.live || self.session.is_empty() {
            return None;
        }
        self.pending.take()
    }

    pub fn net(&mut self, ev: NetEvent) {
        match ev {
            NetEvent::Connecting => self.conn = Conn::Connecting,
            NetEvent::Connected => self.conn = Conn::Connected,
            NetEvent::Disconnected(why) => {
                self.conn = Conn::Disconnected(why);
                self.live = false;
            }
            NetEvent::Reset => {
                self.replaying = true;
                self.last_seq = None;
            }
            NetEvent::Msg(msg) => self.apply(msg),
        }
        if self.replaying {
            self.printed = self.entries.len();
            self.printed_text = 0;
        }
    }

    pub fn apply(&mut self, msg: ServerMsg) {
        match msg {
            ServerMsg::Icon { .. } | ServerMsg::ToolSource { .. } => {}
            ServerMsg::Welcome {
                sessions, protocol, ..
            } => {
                if protocol != thumbs_proto::PROTOCOL {
                    self.note(
                        format!(
                            "The node speaks protocol {protocol} and this thumbs speaks {}.  Run `thumbs node stop` so the next start is this build's.",
                            thumbs_proto::PROTOCOL
                        ),
                        true,
                    );
                }
                self.adopt_session_info(&sessions)
            }
            ServerMsg::Sessions { sessions } => {
                self.adopt_session_info(&sessions);
                if let Some(m) = self.menu.as_mut().filter(|m| m.kind == MenuKind::Sessions) {
                    m.items = session_items(&sessions, &self.session);
                    m.selected = m.items.iter().position(|i| i.current).unwrap_or(0);
                }
            }
            ServerMsg::Opened { session } => {
                if self.switching || self.session.is_empty() {
                    if self.switching {
                        self.entries.push(Entry::Note {
                            text: format!("Session {}", session.id),
                            error: false,
                        });
                    }
                    self.switching = false;
                    self.session = session.id.clone();
                    self.goal.clear();
                    self.last_seq = None;
                    self.live = false;
                    self.state = SessionState::Idle;
                    self.tokens_in = 0;
                    self.tokens_out = 0;
                    self.cached = 0;
                    self.turns = 0;
                    self.turn_ms = 0;
                }
                self.adopt_session_info(std::slice::from_ref(&session));
            }
            ServerMsg::Live { session, open, .. } if session == self.session => {
                // The replay asked for these; only the open ones still wait.
                self.confirms.retain(|(ask, _)| open.contains(ask));
                self.live = true;
                self.replaying = false;
            }
            ServerMsg::Live { .. } => {}
            ServerMsg::Tools { tools } if self.want_mcp => {
                self.want_mcp = false;
                let mut by: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for t in tools.iter().filter(|t| t.source.starts_with("mcp")) {
                    by.entry(t.source.clone()).or_default().push(t.name.clone());
                }
                let lines = if by.is_empty() {
                    vec!["No MCP servers.  Add one with [[mcp]] in ~/.thumbs/config.toml.".into()]
                } else {
                    by.into_iter()
                        .map(|(s, names)| {
                            format!("{s}: {} tools ({})", names.len(), names.join(", "))
                        })
                        .collect()
                };
                self.entries.push(Entry::Info { lines });
            }
            ServerMsg::Tools { .. } => {}
            ServerMsg::Accounts(a) => self.adopt_accounts(*a),
            ServerMsg::Error { message } => self.note(message, true),
            ServerMsg::Event(e) if e.session == self.session => {
                if e.kind.traced() {
                    // A reconnect may replay events we already have.
                    if self.last_seq.is_some_and(|last| e.seq <= last) {
                        return;
                    }
                    self.last_seq = Some(e.seq);
                }
                self.event(&e.at, e.kind);
            }
            ServerMsg::Event(_) => {}
        }
    }

    fn adopt_session_info(&mut self, sessions: &[SessionInfo]) {
        if let Some(info) = sessions.iter().find(|s| s.id == self.session) {
            if !info.model.is_empty() {
                self.model = info.model.clone();
            }
            if !self.live {
                self.state = info.state;
            }
        }
    }

    fn adopt_accounts(&mut self, a: Accounts) {
        if let Some(t) = &a.attempt
            && t.id != self.last_attempt
            && matches!(t.state.as_str(), "browser" | "done" | "failed")
        {
            let text = match (t.state.as_str(), &t.url, &t.error) {
                ("browser", Some(url), _) => format!("Open {url} to sign in."),
                ("failed", _, Some(e)) => format!("Couldn't connect {}: {e}", t.provider),
                ("done", _, _) => format!("Connected {}.", t.provider),
                _ => String::new(),
            };
            if t.state != "browser" {
                self.last_attempt = t.id;
            }
            if !text.is_empty() {
                self.note(text, t.state == "failed");
            }
        }
        // What answers is the node's choice until a call says otherwise,
        // and the providers may still have been listing when it opened.
        let own_pick = self
            .config
            .as_ref()
            .is_some_and(|c| !c["model"]["pick"].is_null());
        if !own_pick
            && self.turns == 0
            && let Some(c) = a.connected.iter().find(|c| c.provider == a.active)
            && !c.model.is_empty()
        {
            self.model = c.model.clone();
        }
        if let Some(m) = self.menu.as_mut() {
            match m.kind {
                MenuKind::Models => {
                    m.items = model_items(&a);
                    m.selected = m.items.iter().position(|i| i.current).unwrap_or(0);
                }
                MenuKind::Logout => {
                    m.items = a
                        .connected
                        .iter()
                        .filter(|c| c.label != "from your config")
                        .map(|c| Item {
                            label: c.provider.clone(),
                            detail: c.label.clone(),
                            value: c.provider.clone(),
                            current: false,
                        })
                        .collect();
                }
                _ => {}
            }
        }
        self.accounts = Some(a);
    }

    fn event(&mut self, at: &str, kind: EventKind) {
        match kind {
            EventKind::SessionOpened { model, cwd, .. } => {
                if !model.is_empty() {
                    self.model = model;
                }
                if self.entries.is_empty() || self.switching {
                    self.entries.push(Entry::Welcome { cwd });
                }
            }
            EventKind::TurnStarted {} => {
                self.state = SessionState::Working;
                self.working_since = Some(Instant::now());
                self.turn_tokens = 0;
                self.tokens_since_tool = 0;
            }
            EventKind::Goal { title, .. } => self.goal = title,
            EventKind::TurnEnded { ms, .. } => {
                self.state = SessionState::Idle;
                self.working_since = None;
                self.turns += 1;
                self.turn_ms += ms;
                self.finish_stream(None);
                // A tool the turn ended without hearing back from is over.
                for e in &mut self.entries {
                    if let Entry::Tool {
                        outcome: o @ None, ..
                    } = e
                    {
                        *o = Some(ToolOutcome {
                            ok: false,
                            preview: "Interrupted".into(),
                            ended: epoch_ms(at),
                            ..ToolOutcome::default()
                        });
                    }
                }
            }
            EventKind::ModelCalled {
                model,
                tokens_in,
                tokens_out,
                cached,
                ..
            } => {
                if !model.is_empty() {
                    self.model = model;
                }
                self.tokens_in += tokens_in;
                self.tokens_out += tokens_out;
                self.cached += cached;
                self.turn_tokens += tokens_out;
                self.tokens_since_tool += tokens_in + tokens_out;
            }
            EventKind::TextDelta { text } => match self.streaming() {
                Some(i) => {
                    if let Entry::Assistant { text: t, .. } = &mut self.entries[i] {
                        t.push_str(&text);
                    }
                }
                None => self.entries.push(Entry::Assistant {
                    text,
                    streaming: true,
                }),
            },
            EventKind::Message { role, text, .. } if role == "assistant" => {
                self.finish_stream(Some(text))
            }
            EventKind::Message { text, from, .. } => {
                // A `say` or steer shows up as an inbox message and again as
                // the user message it became; one line is enough.
                let echoed = self
                    .entries
                    .iter()
                    .rev()
                    .take_while(|e| !matches!(e, Entry::Assistant { .. }))
                    .any(|e| {
                        matches!(e, Entry::Inbox { text: t, .. } | Entry::User { text: t, .. } if *t == text)
                    });
                if !echoed {
                    let from = from.filter(|f| f != "user" && !f.starts_with("client:"));
                    self.entries.push(Entry::User {
                        from,
                        text,
                        tag: None,
                    });
                }
            }
            EventKind::Ask { text } => self.entries.push(Entry::Ask { text }),
            EventKind::ToolCalled {
                call_id,
                tool,
                args,
                ..
            } => {
                self.finish_stream(None);
                self.entries.push(Entry::Tool {
                    call_id,
                    tool,
                    args,
                    outcome: None,
                    started: epoch_ms(at),
                    tokens: std::mem::take(&mut self.tokens_since_tool),
                });
            }
            EventKind::ToolReturned {
                call_id,
                tool,
                ok,
                ms,
                preview,
                ..
            } => {
                let ended = epoch_ms(at);
                let outcome = ToolOutcome {
                    ok,
                    ms,
                    preview,
                    ended,
                };
                let slot = self.entries.iter_mut().rev().find_map(|e| match e {
                    Entry::Tool {
                        call_id: c,
                        outcome: o @ None,
                        ..
                    } if *c == call_id => Some(o),
                    _ => None,
                });
                match slot {
                    Some(o) => *o = Some(outcome),
                    None => self.entries.push(Entry::Tool {
                        call_id,
                        tool,
                        args: String::new(),
                        outcome: Some(outcome),
                        started: ended.saturating_sub(ms),
                        tokens: 0,
                    }),
                }
            }
            EventKind::ToolSearched { .. } | EventKind::ToolsChanged { .. } => {}
            // The node files what a person types as an inbox message from
            // "user" or a client; it reads as their side of the conversation.
            EventKind::InboxReceived { from, text, urgent }
                if from == "user" || from.starts_with("client:") =>
            {
                let tag = if urgent {
                    Some("urgent".into())
                } else if self.state == SessionState::Working {
                    Some("queued".into())
                } else {
                    None
                };
                self.entries.push(Entry::User {
                    from: None,
                    text,
                    tag,
                });
            }
            EventKind::InboxReceived { from, text, urgent } => {
                self.entries.push(Entry::Inbox { from, text, urgent })
            }
            EventKind::JobStarted { .. } | EventKind::JobFinished { .. } => {}
            EventKind::AgentSpawned { name, .. } => {
                self.note(format!("Started agent {name}"), false)
            }
            EventKind::SessionClosed { reason } => {
                self.note(format!("Session closed: {reason}"), false)
            }
            EventKind::VerifyRan { .. } | EventKind::FilesRestored { .. } => {}
            EventKind::Error { message } => self.note(message, true),
            EventKind::ScriptStep { what, text, .. } if what == "status" => self.note(text, false),
            EventKind::ScriptStep { .. } => {}
            EventKind::SecretAsked {
                ask,
                connection,
                name,
                why,
                ..
            } => {
                if self.live {
                    self.secret = Some(Secret {
                        ask: Some(ask),
                        provider: connection.clone(),
                        title: format!("Your {connection} {}", name.trim_start_matches("cred:")),
                        why,
                        value: String::new(),
                    });
                }
            }
            EventKind::SecretSettled { ask, .. } => {
                if self
                    .secret
                    .as_ref()
                    .is_some_and(|s| s.ask.as_deref() == Some(&ask))
                {
                    self.secret = None;
                }
            }
            EventKind::ConfirmAsked {
                ask,
                connection,
                what,
            } => {
                if !self.confirms.iter().any(|(a, _)| *a == ask) {
                    self.note(
                        format!("{connection} wants to {what}: Ctrl-Y allows it, Ctrl-N refuses"),
                        false,
                    );
                    self.confirms.push((ask, what));
                }
            }
            EventKind::ConfirmSettled { ask, allowed } => {
                if let Some(n) = self.confirms.iter().position(|(a, _)| *a == ask) {
                    let (_, what) = self.confirms.remove(n);
                    let how = if allowed { "allowed" } else { "refused" };
                    self.note(format!("{what} {how}"), false);
                }
            }
        }
    }

    pub fn note(&mut self, text: String, error: bool) {
        self.entries.push(Entry::Note { text, error });
    }

    fn streaming(&self) -> Option<usize> {
        self.entries.iter().rposition(|e| {
            matches!(
                e,
                Entry::Assistant {
                    streaming: true,
                    ..
                }
            )
        })
    }

    /// Ends the streaming assistant entry, replacing its text with the
    /// finished message when there is one, since deltas can be dropped.
    fn finish_stream(&mut self, full: Option<String>) {
        match (self.streaming(), full) {
            (Some(i), full) => {
                if let Entry::Assistant { text, streaming } = &mut self.entries[i] {
                    if let Some(full) = full {
                        *text = full;
                    }
                    *streaming = false;
                }
            }
            (None, Some(text)) => self.entries.push(Entry::Assistant {
                text,
                streaming: false,
            }),
            (None, None) => {}
        }
    }

    /// Asks the node for a session: a new one in this directory, or `id`
    /// picked up where it left off.  The network task attaches when the node
    /// says it's open.
    fn open(&mut self, id: Option<String>) -> Vec<Action> {
        self.switching = true;
        let cwd = id
            .is_none()
            .then(|| self.cwd.clone())
            .filter(|c| !c.is_empty());
        vec![Action::Send(ClientMsg::Open {
            session: id,
            cwd,
            config: self.config.clone(),
            env: self.env.clone(),
        })]
    }

    /// Answers the oldest write waiting on a yes or no.
    fn confirm(&mut self, allow: bool) -> Vec<Action> {
        match self.confirms.first() {
            Some((ask, _)) => vec![Action::Send(ClientMsg::Confirm {
                ask: ask.clone(),
                allow,
            })],
            None => vec![],
        }
    }

    pub fn key(&mut self, mut key: KeyEvent) -> Vec<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if ctrl && key.code == KeyCode::Char('c') {
            return self.ctrl_c();
        }
        self.quit_armed = None;
        // Ctrl-N refuses a write that's waiting, unless a picker is over it.
        let asked = !self.confirms.is_empty() && self.menu.is_none();
        let plain = match key.code {
            KeyCode::Char('p') if ctrl => Some(KeyCode::Up),
            KeyCode::Char('n') if ctrl && !asked => Some(KeyCode::Down),
            KeyCode::Char('h') if ctrl => Some(KeyCode::Backspace),
            _ => None,
        };
        if let Some(code) = plain {
            key = KeyEvent::new(code, KeyModifiers::NONE);
        }
        if self.secret.is_some() {
            return self.secret_key(key);
        }
        if self.menu.is_some() {
            return self.menu_key(key);
        }
        let matches = self.slash_matches();
        match key.code {
            KeyCode::Char('d') if ctrl && self.input.text.is_empty() => vec![Action::Quit],
            KeyCode::Char('o') if ctrl => {
                self.expanded = !self.expanded;
                vec![]
            }
            KeyCode::Char('y') if ctrl && !self.confirms.is_empty() => self.confirm(true),
            KeyCode::Char('n') if ctrl && !self.confirms.is_empty() => self.confirm(false),
            KeyCode::Char('j') if ctrl => {
                self.input.insert("\n");
                self.slash = 0;
                self.history_at = None;
                vec![]
            }
            KeyCode::Enter if shift || alt => {
                self.input.insert("\n");
                self.slash = 0;
                self.history_at = None;
                vec![]
            }
            KeyCode::Enter if self.input.text[..self.input.cursor].ends_with('\\') => {
                let at = self.input.cursor - 1;
                self.input.text.replace_range(at..self.input.cursor, "\n");
                self.slash = 0;
                self.history_at = None;
                vec![]
            }
            KeyCode::Tab if !matches.is_empty() => {
                let (name, _) = matches[self.slash.min(matches.len() - 1)];
                self.input.set(name.to_string());
                vec![]
            }
            KeyCode::Enter if !matches.is_empty() => {
                let (name, _) = matches[self.slash.min(matches.len() - 1)];
                self.input.take();
                self.slash = 0;
                self.command(name)
            }
            KeyCode::Up if !matches.is_empty() => {
                self.slash = self.slash.saturating_sub(1);
                vec![]
            }
            KeyCode::Down if !matches.is_empty() => {
                self.slash = (self.slash + 1).min(matches.len() - 1);
                vec![]
            }
            KeyCode::Up if !self.input.text[..self.input.cursor].contains('\n') => {
                self.walk_history(true);
                vec![]
            }
            KeyCode::Down if !self.input.text[self.input.cursor..].contains('\n') => {
                self.walk_history(false);
                vec![]
            }
            KeyCode::Enter => self.submit(),
            KeyCode::Esc if self.state == SessionState::Working => {
                vec![Action::Send(ClientMsg::Cancel {
                    session: self.session.clone(),
                })]
            }
            KeyCode::Esc => {
                self.input.take();
                vec![]
            }
            code => {
                // A move keeps the place in history, so Up can climb through
                // a recalled message's lines and on to the one before it.
                let before = self.input.text.clone();
                if self.input.edit(code, ctrl, alt) && self.input.text != before {
                    self.slash = 0;
                    self.history_at = None;
                }
                vec![]
            }
        }
    }

    /// Clears the prompt, or exits on a second press, as Claude Code does.
    fn ctrl_c(&mut self) -> Vec<Action> {
        if self.secret.take().is_some() || self.menu.take().is_some() {
            return vec![];
        }
        if !self.input.text.is_empty() {
            self.input.take();
            return vec![];
        }
        match self.quit_armed {
            Some(at) if at.elapsed() < QUIT_WINDOW => vec![Action::Quit],
            _ => {
                self.quit_armed = Some(Instant::now());
                vec![]
            }
        }
    }

    fn walk_history(&mut self, back: bool) {
        if self.history.is_empty() {
            return;
        }
        let at = match (self.history_at, back) {
            (None, true) => self.history.len() - 1,
            (None, false) => return,
            (Some(i), true) => i.saturating_sub(1),
            (Some(i), false) if i + 1 < self.history.len() => i + 1,
            (Some(_), false) => {
                self.history_at = None;
                self.input.take();
                return;
            }
        };
        self.history_at = Some(at);
        self.input.set(self.history[at].clone());
    }

    /// Enter says when idle and queues when working, so typing never has
    /// to wait for the agent.  A slash command runs here.
    fn submit(&mut self) -> Vec<Action> {
        let text = self.input.text.trim().to_string();
        if text.is_empty() {
            return vec![];
        }
        self.input.take();
        self.history_at = None;
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        if text.starts_with('/') && !text.contains(char::is_whitespace) {
            return self.command(&text);
        }
        if self.session.is_empty() || !self.live {
            self.pending = Some(text);
            return vec![];
        }
        let session = self.session.clone();
        let msg = if self.state == SessionState::Working {
            ClientMsg::Steer {
                session,
                text,
                urgent: false,
            }
        } else {
            ClientMsg::Say { session, text }
        };
        vec![Action::Send(msg)]
    }

    pub fn command(&mut self, name: &str) -> Vec<Action> {
        let menu = |kind, title: &str| Menu {
            kind,
            title: title.into(),
            items: vec![],
            selected: 0,
            filter: String::new(),
        };
        match name {
            "/exit" | "/quit" => vec![Action::Quit],
            "/clear" | "/new" | "/reset" => self.open(None),
            "/help" => {
                let mut lines = vec![
                    "thumbs: an agent that makes its own tools.".to_string(),
                    String::new(),
                    "Enter sends, and queues while the agent works.  Esc interrupts.".into(),
                    "Shift+Enter, Ctrl+J or \\ then Enter for a new line.".into(),
                    "Up and Down walk history.  Ctrl+O shows tool output in full.".into(),
                    "Emacs keys edit: Ctrl+A E B F P N move, Alt+B F by word.".into(),
                    "Ctrl+K U W and Alt+D cut, Ctrl+Y puts it back.".into(),
                    "Ctrl+C clears the prompt, and twice exits.  Ctrl+D exits too.".into(),
                    String::new(),
                ];
                lines.extend(COMMANDS.iter().map(|(n, d)| format!("{n:<10} {d}")));
                self.entries.push(Entry::Info { lines });
                vec![]
            }
            "/status" => {
                let mut lines = vec![
                    format!("Session  {}", self.session),
                    format!("cwd      {}", self.cwd),
                    format!("Model    {}", self.model),
                ];
                if let Some(a) = &self.accounts
                    && !a.active.is_empty()
                {
                    lines.push(format!("Provider {}", a.active));
                }
                lines.push(format!(
                    "Node     {}",
                    match &self.conn {
                        Conn::Connected => "connected".to_string(),
                        Conn::Connecting => "connecting".into(),
                        Conn::Disconnected(why) => format!("disconnected: {why}"),
                    }
                ));
                self.entries.push(Entry::Info { lines });
                vec![Action::Send(ClientMsg::Account(AccountAsk::Status))]
            }
            "/cost" => {
                let lines = vec![
                    format!(
                        "Tokens   {} in ({}% from cache), {} out",
                        compact(self.tokens_in),
                        self.cached_pct(),
                        compact(self.tokens_out)
                    ),
                    format!("Turns    {}, {} working", self.turns, seconds(self.turn_ms)),
                ];
                self.entries.push(Entry::Info { lines });
                vec![]
            }
            "/mcp" => {
                self.want_mcp = true;
                vec![Action::Send(ClientMsg::Tools)]
            }
            "/resume" => {
                self.menu = Some(menu(MenuKind::Sessions, "Resume a session"));
                vec![Action::Send(ClientMsg::Sessions)]
            }
            "/model" => {
                let mut m = menu(MenuKind::Models, MODELS_TITLE);
                if let Some(a) = &self.accounts {
                    m.items = model_items(a);
                    m.selected = m.items.iter().position(|i| i.current).unwrap_or(0);
                }
                self.menu = Some(m);
                vec![Action::Send(ClientMsg::Account(AccountAsk::Status))]
            }
            "/login" => {
                let item = |label: &str, value: &str| Item {
                    label: label.into(),
                    detail: String::new(),
                    value: value.into(),
                    current: false,
                };
                let mut m = menu(MenuKind::Login, "Connect a model");
                m.items = vec![
                    item("Anthropic API key", "anthropic"),
                    item("OpenAI API key", "openai"),
                    item("Gemini API key, from Google AI Studio", "gemini"),
                    item(
                        "Artificial Analysis API key, to rate models in /model",
                        "artificialanalysis",
                    ),
                    item("ChatGPT plan, in your browser", "chatgpt"),
                ];
                self.menu = Some(m);
                vec![]
            }
            "/logout" => {
                self.menu = Some(menu(MenuKind::Logout, "Remove an account"));
                vec![Action::Send(ClientMsg::Account(AccountAsk::Status))]
            }
            other => {
                self.note(format!("Unknown command {other}.  /help lists them."), true);
                vec![]
            }
        }
    }

    fn menu_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let Some(m) = &mut self.menu else {
            return vec![];
        };
        let shown = m.shown().len();
        match key.code {
            KeyCode::Esc => self.menu = None,
            KeyCode::Up => m.selected = m.selected.saturating_sub(1),
            KeyCode::Down if m.selected + 1 < shown => m.selected += 1,
            KeyCode::Backspace => {
                m.filter.pop();
                m.selected = 0;
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                m.filter.push(c);
                m.selected = 0;
            }
            KeyCode::Enter => {
                let Some(item) = m.shown().get(m.selected).map(|i| (*i).clone()) else {
                    self.menu = None;
                    return vec![];
                };
                let kind = m.kind.clone();
                self.menu = None;
                return self.choose(kind, item);
            }
            _ => {}
        }
        vec![]
    }

    fn choose(&mut self, kind: MenuKind, item: Item) -> Vec<Action> {
        match kind {
            MenuKind::Sessions if item.value == self.session => vec![],
            MenuKind::Sessions => self.open(Some(item.value)),
            MenuKind::Models => {
                let (provider, model) = item.value.split_once('/').unwrap_or(("", &item.value));
                self.note(format!("Set model to {}", item.label), false);
                vec![Action::Send(ClientMsg::Account(AccountAsk::Use {
                    provider: provider.into(),
                    model: model.into(),
                }))]
            }
            MenuKind::Login if item.value == "chatgpt" => {
                vec![Action::Send(ClientMsg::Account(AccountAsk::SignIn))]
            }
            MenuKind::Login => {
                self.secret = Some(Secret {
                    ask: None,
                    provider: item.value.clone(),
                    title: item.label,
                    why: "It's checked with a real request and kept in your vault.".into(),
                    value: String::new(),
                });
                vec![]
            }
            MenuKind::Logout => {
                self.note(format!("Removed {}", item.label), false);
                vec![Action::Send(ClientMsg::Account(AccountAsk::Remove {
                    provider: item.value,
                }))]
            }
        }
    }

    fn secret_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let Some(s) = &mut self.secret else {
            return vec![];
        };
        match key.code {
            KeyCode::Esc => {
                let s = self.secret.take();
                if let Some(ask) = s.and_then(|s| s.ask) {
                    return vec![Action::Send(ClientMsg::Secret { ask, value: None })];
                }
            }
            KeyCode::Enter if !s.value.is_empty() => {
                let s = self.secret.take().unwrap_or_else(|| unreachable!());
                let value = Hidden(s.value);
                return vec![Action::Send(match s.ask {
                    Some(ask) => ClientMsg::Secret {
                        ask,
                        value: Some(value),
                    },
                    None => ClientMsg::Account(AccountAsk::Key {
                        provider: s.provider,
                        key: value,
                    }),
                })];
            }
            KeyCode::Backspace => {
                s.value.pop();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => s.value.clear(),
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => s.value.push(c),
            _ => {}
        }
        vec![]
    }

    /// Pasted text goes where typing would.
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        match &mut self.secret {
            Some(s) => s.value.push_str(text.trim()),
            None => self.input.insert(&text),
        }
    }
}

fn session_items(sessions: &[SessionInfo], current: &str) -> Vec<Item> {
    let mut sorted: Vec<&SessionInfo> = sessions.iter().filter(|s| s.parent.is_none()).collect();
    sorted.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    sorted
        .into_iter()
        .map(|s| Item {
            label: s
                .work
                .asked
                .as_deref()
                .map(|a| one_line(a, 60))
                .or_else(|| s.name.clone())
                .unwrap_or_else(|| s.id.clone()),
            detail: format!(
                "{} · {} · {}",
                s.id,
                s.cwd,
                s.created_at.get(..16).unwrap_or("")
            ),
            value: s.id.clone(),
            current: s.id == current,
        })
        .collect()
}

/// The model picker's title, which credits the ratings, as Artificial
/// Analysis's terms ask.
const MODELS_TITLE: &str =
    "Pick a model · smartest first, then cheapest · ratings by artificialanalysis.ai";

/// Every model of every account, smartest first by Artificial Analysis's
/// Intelligence Index, then cheapest; the unrated follow as listed.
fn model_items(a: &Accounts) -> Vec<Item> {
    let mut all: Vec<(Option<&Rating>, Item)> = a
        .connected
        .iter()
        .flat_map(|c| {
            c.models.iter().map(move |m| {
                let mut detail = format!("{} · {}", c.provider, m.id);
                if let Some(r) = &m.rating {
                    detail.push_str(&format!(" · AA {}", r.intelligence));
                    if let Some(cost) = price(r) {
                        detail.push_str(&format!(" · {cost}"));
                    }
                }
                let item = Item {
                    label: m.name.clone(),
                    detail,
                    value: format!("{}/{}", c.provider, m.id),
                    current: c.provider == a.active && c.model == m.id,
                };
                (m.rating.as_ref(), item)
            })
        })
        .collect();
    let cost = |r: &Rating| {
        r.cost_per_task
            .or_else(|| Some((3.0 * r.input? + r.output?) / 4.0))
            .unwrap_or(f64::MAX)
    };
    all.sort_by(|(x, _), (y, _)| match (x, y) {
        (Some(x), Some(y)) => y
            .intelligence
            .total_cmp(&x.intelligence)
            .then(cost(x).total_cmp(&cost(y))),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    all.into_iter().map(|(_, i)| i).collect()
}

/// What a rated model costs, in a few characters.
fn price(r: &Rating) -> Option<String> {
    let money = |v: f64| match v {
        v if v >= 10.0 => format!("${v:.0}"),
        v => format!("${v:.2}"),
    };
    match (r.cost_per_task, r.input, r.output) {
        (Some(t), _, _) => Some(format!("{}/task", money(t))),
        (None, Some(i), Some(o)) => Some(format!("{} in, {} out per 1M", money(i), money(o))),
        _ => None,
    }
}

/// The interesting part of a tool's arguments, such as the command for bash
/// or the path for read, on one line.
pub fn args_summary(args: &str) -> String {
    let value: Option<serde_json::Value> = serde_json::from_str(args).ok();
    if value
        .as_ref()
        .and_then(|v| v.as_object())
        .is_some_and(|o| o.is_empty())
    {
        return String::new();
    }
    let picked = value.as_ref().and_then(|v| v.as_object()).and_then(|o| {
        [
            "command",
            "path",
            "file_path",
            "pattern",
            "query",
            "looking_for",
            "name",
            "text",
        ]
        .iter()
        .find_map(|k| o.get(*k).and_then(|v| v.as_str()))
        .or_else(|| o.values().find_map(|v| v.as_str()))
    });
    one_line(picked.unwrap_or(args), 100)
}

/// An event's time, RFC 3339 in UTC, in ms since the epoch; 0 when it
/// doesn't parse.
pub fn epoch_ms(at: &str) -> u64 {
    let num = |r: std::ops::Range<usize>| at.get(r).and_then(|t| t.parse::<i64>().ok());
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(s)) = (
        num(0..4),
        num(5..7),
        num(8..10),
        num(11..13),
        num(14..16),
        num(17..19),
    ) else {
        return 0;
    };
    let ms = at
        .get(19..)
        .and_then(|t| t.strip_prefix('.'))
        .map(|t| {
            t.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .map(|f| format!("{f:0<3}")[..3].parse::<i64>().unwrap_or(0))
        .unwrap_or(0);
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let total = ((days * 24 + h) * 60 + mi) * 60 + s;
    u64::try_from(total * 1000 + ms).unwrap_or(0)
}

pub fn one_line(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// `12345` as `12.3k`, so the status line stays narrow.
pub fn compact(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

pub fn seconds(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m {}s", ms / 60_000, ms % 60_000 / 1000)
    }
}

/// The transcript as plain text, one entry per paragraph, for `--print`.
pub fn transcript_text(app: &App) -> String {
    let mut out = String::new();
    for e in &app.entries {
        let block = match e {
            Entry::Welcome { .. } => continue,
            Entry::User {
                from, text, tag, ..
            } => {
                let who = [from.as_deref(), tag.as_deref()]
                    .into_iter()
                    .flatten()
                    .map(|w| format!("[{w}] "))
                    .collect::<String>();
                format!("> {who}{text}")
            }
            Entry::Assistant { text, .. } => format!("⏺ {}", text.trim_end()),
            Entry::Tool {
                tool,
                args,
                outcome,
                ..
            } => {
                let mut line = format!("⏺ {tool}({})", args_summary(args));
                if let Some(o) = outcome {
                    let first = o.preview.lines().next().unwrap_or("");
                    line.push_str(&format!("\n  ⎿  {}", if o.ok { first } else { "Error" }));
                    if app.expanded {
                        for l in o.preview.lines().skip(1) {
                            line.push_str(&format!("\n     {l}"));
                        }
                    }
                }
                line
            }
            Entry::Inbox { from, text, urgent } => {
                format!("✉ {from}{}: {text}", if *urgent { " (urgent)" } else { "" })
            }
            Entry::Ask { text } => format!("? {text}"),
            Entry::Info { lines } => lines.join("\n"),
            Entry::Note { text, error } => format!("{}{text}", if *error { "! " } else { "· " }),
        };
        out.push_str(&block);
        out.push('\n');
    }
    out
}

#[cfg(test)]
pub(crate) mod tests;
