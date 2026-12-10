//! Everything the screen shows, as plain data.  The network and the keyboard
//! both feed [`App`], and rendering only reads it, so the whole client can be
//! tested without a terminal or a node.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use thumbs_proto::{ClientMsg, EventKind, Seq, ServerMsg, SessionInfo, SessionState};

/// The client name sent in `hello`, and the prefix of the node's `from` tag
/// for messages typed here.
pub const CLIENT: &str = "tui";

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
    /// The node no longer has the events we saw (it restarted), so the
    /// transcript starts over from its replay.
    Reset,
    Msg(ServerMsg),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutcome {
    pub ok: bool,
    pub ms: u64,
    pub preview: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    /// What a person typed.  `tag` says how it reached the session
    /// (`steer`, `urgent`), `at` is local wall-clock time.
    User {
        from: Option<String>,
        text: String,
        tag: Option<String>,
        at: Option<String>,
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
    },
    Inbox {
        from: String,
        text: String,
        urgent: bool,
    },
    Ask {
        text: String,
    },
    Stats {
        reason: String,
        ms: u64,
        steps: u32,
        tokens_in: u64,
        tokens_out: u64,
        cached: u64,
        at: Option<String>,
    },
    Note {
        text: String,
        error: bool,
    },
}

/// The Ctrl-S overlay.  `sessions` is empty until the node answers.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Picker {
    pub sessions: Vec<SessionInfo>,
    pub selected: usize,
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
    pub model: String,
    /// Where the model runs, from the session's config: profile, client kind, host.
    pub endpoint: String,
    pub state: SessionState,
    pub conn: Conn,
    /// True once the node said the replay caught up.
    pub live: bool,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cached: u64,
    pub entries: Vec<Entry>,
    pub input: String,
    /// Lines scrolled up from the bottom of the transcript.
    pub scroll: u16,
    pub expanded: bool,
    pub picker: Option<Picker>,
    /// Seconds east of UTC, for the times beside messages.
    pub offset: i64,
    /// Advances while the session works, to animate the spinner.
    pub tick: u64,
    last_seq: Option<Seq>,
}

impl App {
    pub fn new(session: impl Into<String>) -> App {
        App {
            session: session.into(),
            model: String::new(),
            endpoint: String::new(),
            state: SessionState::Idle,
            conn: Conn::Connecting,
            live: false,
            tokens_in: 0,
            tokens_out: 0,
            cached: 0,
            entries: Vec::new(),
            input: String::new(),
            scroll: 0,
            expanded: false,
            picker: None,
            offset: 0,
            tick: 0,
            last_seq: None,
        }
    }

    /// Share of prompt tokens the model served from its cache, 0 to 100.
    pub fn cached_pct(&self) -> u64 {
        (self.cached * 100).checked_div(self.tokens_in).unwrap_or(0)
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
                let fresh = App::new(self.session.clone());
                let old = std::mem::replace(self, fresh);
                self.conn = old.conn;
                self.input = old.input;
                self.expanded = old.expanded;
                self.offset = old.offset;
            }
            NetEvent::Msg(msg) => self.apply(msg),
        }
    }

    pub fn apply(&mut self, msg: ServerMsg) {
        match msg {
            ServerMsg::Icon { .. } => {}
            ServerMsg::Welcome { sessions, .. } | ServerMsg::Sessions { sessions } => {
                self.adopt_session_info(&sessions);
                if let Some(p) = &mut self.picker {
                    p.selected = sessions
                        .iter()
                        .position(|s| s.id == self.session)
                        .unwrap_or(0);
                    p.sessions = sessions;
                }
            }
            ServerMsg::Opened { session } => {
                self.adopt_session_info(std::slice::from_ref(&session))
            }
            ServerMsg::Live { session, .. } if session == self.session => self.live = true,
            ServerMsg::Live { .. }
            | ServerMsg::Tools { .. }
            | ServerMsg::ToolSource { .. }
            | ServerMsg::Accounts(_) => {}
            ServerMsg::Error { message } => self.note(message, true),
            ServerMsg::Event(e) if e.session == self.session => {
                if e.kind.traced() {
                    // A reconnect may replay events we already have.
                    if self.last_seq.is_some_and(|last| e.seq <= last) {
                        return;
                    }
                    self.last_seq = Some(e.seq);
                }
                let at = crate::clock::clock(&e.at, self.offset);
                self.event(e.kind, at);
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

    fn event(&mut self, kind: EventKind, at: Option<String>) {
        match kind {
            EventKind::SessionOpened { model, config, .. } => {
                self.model = model;
                self.endpoint = endpoint(&config);
            }
            EventKind::TurnStarted {} => self.state = SessionState::Working,
            EventKind::Goal { .. } => {}
            EventKind::TurnEnded {
                reason,
                ms,
                steps,
                tokens_in,
                tokens_out,
                cached,
            } => {
                self.state = SessionState::Idle;
                self.finish_stream(None);
                self.entries.push(Entry::Stats {
                    reason,
                    ms,
                    steps,
                    tokens_in,
                    tokens_out,
                    cached,
                    at,
                });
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
                // A `say` or steer can show up as an inbox message and again
                // as the user message it became; one line is enough.
                let echoed = self
                    .entries
                    .iter()
                    .rev()
                    .take_while(|e| !matches!(e, Entry::Assistant { .. }))
                    .any(|e| {
                        matches!(e, Entry::Inbox { text: t, .. } | Entry::User { text: t, .. } if *t == text)
                    });
                if !echoed {
                    let from = from.filter(|f| f != "user");
                    self.entries.push(Entry::User {
                        from,
                        text,
                        tag: None,
                        at,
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
                let outcome = ToolOutcome { ok, ms, preview };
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
                    }),
                }
            }
            EventKind::ToolSearched {
                looking_for,
                found,
                searcher,
                ..
            } => {
                let found = if found.is_empty() {
                    "nothing".into()
                } else {
                    found.join(", ")
                };
                self.note(
                    format!("search ({searcher}) {looking_for:?}: {found}"),
                    false,
                );
            }
            EventKind::ToolsChanged {
                name,
                version,
                change,
            } => self.note(format!("tool {name}@{version} {change}"), false),
            // The node files everything a person types as an inbox message
            // from "user"; it reads as their side of the conversation.
            EventKind::InboxReceived { from, text, urgent } if from == "user" => {
                let tag = if urgent {
                    Some("urgent".into())
                } else if self.state == SessionState::Working {
                    Some("steer".into())
                } else {
                    None
                };
                self.entries.push(Entry::User {
                    from: None,
                    text,
                    tag,
                    at,
                });
            }
            EventKind::InboxReceived { from, text, urgent } => {
                self.entries.push(Entry::Inbox { from, text, urgent })
            }
            EventKind::JobStarted { job, tool } => {
                self.note(format!("job {job} started ({tool})"), false)
            }
            EventKind::JobFinished { job, ok } => self.note(
                format!("job {job} {}", if ok { "finished" } else { "failed" }),
                !ok,
            ),
            EventKind::AgentSpawned { name, session } => {
                self.note(format!("agent {name} spawned as session {session}"), false)
            }
            EventKind::SessionClosed { reason } => {
                self.note(format!("session closed: {reason}"), false)
            }
            EventKind::VerifyRan {
                why, exit, score, ..
            } => self.note(
                format!("verify ({why}): exit {exit:?}, score {score:.3}"),
                false,
            ),
            EventKind::FilesRestored { files, score, .. } => self.note(
                format!("restored {} at score {score:.3}", files.join(", ")),
                false,
            ),
            EventKind::Error { message } => self.note(message, true),
            EventKind::ScriptStep { what, text, .. } => {
                self.note(format!("{what} · {text}"), false)
            }
            EventKind::SecretAsked {
                connection, name, ..
            } => self.note(
                format!("thumbs wants your {connection} {name}; answer in the Mac app"),
                false,
            ),
            EventKind::SecretSettled { .. } => {}
        }
    }

    fn note(&mut self, text: String, error: bool) {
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

    /// Forgets the transcript and points at another session, returning the
    /// messages that move the subscription.
    pub fn switch_to(&mut self, session: String) -> Vec<Action> {
        let old = std::mem::replace(self, App::new(session.clone()));
        self.conn = old.conn;
        self.input = old.input;
        self.expanded = old.expanded;
        self.offset = old.offset;
        vec![
            Action::Send(ClientMsg::Detach {
                session: old.session,
            }),
            Action::Send(ClientMsg::Attach { session, from: 0 }),
        ]
    }

    pub fn key(&mut self, key: KeyEvent) -> Vec<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('q')) {
            return vec![Action::Quit];
        }
        if self.picker.is_some() {
            return self.picker_key(key);
        }
        match key.code {
            KeyCode::Char('u') if ctrl => self.submit(true),
            KeyCode::Char('s') if ctrl => {
                self.picker = Some(Picker::default());
                vec![Action::Send(ClientMsg::Sessions)]
            }
            KeyCode::Char('o') if ctrl => {
                self.expanded = !self.expanded;
                vec![]
            }
            KeyCode::Char(c) if !ctrl => {
                self.input.push(c);
                vec![]
            }
            KeyCode::Backspace => {
                self.input.pop();
                vec![]
            }
            KeyCode::Enter => self.submit(false),
            KeyCode::Esc => vec![Action::Send(ClientMsg::Cancel {
                session: self.session.clone(),
            })],
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_add(10);
                vec![]
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_sub(10);
                vec![]
            }
            KeyCode::End => {
                self.scroll = 0;
                vec![]
            }
            _ => vec![],
        }
    }

    fn picker_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let Some(p) = &mut self.picker else {
            return vec![];
        };
        match key.code {
            KeyCode::Esc => self.picker = None,
            KeyCode::Up => p.selected = p.selected.saturating_sub(1),
            KeyCode::Down if p.selected + 1 < p.sessions.len() => p.selected += 1,
            KeyCode::Enter => {
                let chosen = p.sessions.get(p.selected).map(|s| s.id.clone());
                self.picker = None;
                if let Some(id) = chosen.filter(|id| *id != self.session) {
                    return self.switch_to(id);
                }
            }
            _ => {}
        }
        vec![]
    }

    /// Enter says when idle and steers when working, so typing never has to
    /// wait for the agent.
    fn submit(&mut self, urgent: bool) -> Vec<Action> {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return vec![];
        }
        self.input.clear();
        self.scroll = 0;
        let session = self.session.clone();
        let msg = if urgent || self.state == SessionState::Working {
            ClientMsg::Steer {
                session,
                text,
                urgent,
            }
        } else {
            ClientMsg::Say { session, text }
        };
        vec![Action::Send(msg)]
    }
}

/// Which endpoint a session talks to, from its `session.opened` config:
/// the profile when the node names one, the client kind and the host.
pub fn endpoint(config: &serde_json::Value) -> String {
    let model = &config["model"];
    let host = model["base_url"]
        .as_str()
        .map(|u| {
            let u = u.split_once("://").map_or(u, |(_, rest)| rest);
            u.split('/').next().unwrap_or(u).to_string()
        })
        .unwrap_or_default();
    [
        config["profile"].as_str().map(|p| format!("profile {p}")),
        model["kind"].as_str().map(String::from),
        Some(host).filter(|h| !h.is_empty()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

/// The interesting part of a tool's arguments, such as the command for bash
/// or the path for read, on one line.
pub fn args_summary(args: &str) -> String {
    let value: Option<serde_json::Value> = serde_json::from_str(args).ok();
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
    one_line(picked.unwrap_or(args), 120)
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

/// `12345` as `12.3k`, so the status bar stays narrow.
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
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

/// The transcript as plain text, one entry per paragraph, for `--print`.
pub fn transcript_text(app: &App) -> String {
    let mut out = String::new();
    for e in &app.entries {
        let block = match e {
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
            Entry::Assistant { text, .. } => text.trim_end().to_string(),
            Entry::Tool {
                tool,
                args,
                outcome,
                ..
            } => {
                let mut line = format!("▸ {tool}  {}", args_summary(args));
                if let Some(o) = outcome {
                    line.push_str(&format!(
                        "  {} {}",
                        if o.ok { "ok" } else { "err" },
                        seconds(o.ms)
                    ));
                    if app.expanded && !o.preview.is_empty() {
                        for l in o.preview.lines() {
                            line.push_str(&format!("\n    {l}"));
                        }
                    }
                }
                line
            }
            Entry::Inbox { from, text, urgent } => {
                format!("✉ {from}{}: {text}", if *urgent { " (urgent)" } else { "" })
            }
            Entry::Ask { text } => format!("? {text}"),
            Entry::Stats { .. } => stats_line(e),
            Entry::Note { text, error } => format!("{}{text}", if *error { "! " } else { "· " }),
        };
        out.push_str(&block);
        out.push('\n');
    }
    out
}

pub fn stats_line(e: &Entry) -> String {
    let Entry::Stats {
        reason,
        ms,
        steps,
        tokens_in,
        tokens_out,
        cached,
        at,
    } = e
    else {
        return String::new();
    };
    let pct = (cached * 100).checked_div(*tokens_in).unwrap_or(0);
    let at = at.as_deref().map(|t| format!(" · {t}")).unwrap_or_default();
    format!(
        "── {reason} · {steps} step{} · {} · {} in / {} out · {pct}% cached{at} ──",
        if *steps == 1 { "" } else { "s" },
        seconds(*ms),
        compact(*tokens_in),
        compact(*tokens_out),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use thumbs_proto::Event;

    pub(crate) fn ev(seq: Seq, kind: EventKind) -> ServerMsg {
        ServerMsg::Event(Event {
            seq,
            parent: seq.checked_sub(1),
            session: "main".into(),
            at: "2026-12-04T19:30:01.120Z".into(),
            kind,
        })
    }

    pub(crate) fn info(id: &str, state: SessionState) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            cwd: "/tmp".into(),
            model: "gemma-4-e4b".into(),
            state,
            parent: None,
            name: None,
            created_at: "2026-12-04T19:00:00Z".into(),
            last_seq: 0,
            work: Default::default(),
        }
    }

    /// A short turn: the user asks, the agent streams, runs bash, answers.
    pub(crate) fn canned() -> Vec<ServerMsg> {
        vec![
            ServerMsg::Welcome {
                node: "n".into(),
                version: "0.1.0".into(),
                sessions: vec![info("main", SessionState::Idle)],
            },
            ev(
                1,
                EventKind::InboxReceived {
                    from: "client:web".into(),
                    text: "run the tests".into(),
                    urgent: false,
                },
            ),
            ev(
                2,
                EventKind::Message {
                    role: "user".into(),
                    text: "run the tests".into(),
                    from: Some("client:web".into()),
                },
            ),
            ev(3, EventKind::TurnStarted {}),
            ev(
                0,
                EventKind::TextDelta {
                    text: "Running ".into(),
                },
            ),
            ev(
                0,
                EventKind::TextDelta {
                    text: "them.".into(),
                },
            ),
            ev(
                4,
                EventKind::ModelCalled {
                    model: "gemma-4-e4b".into(),
                    req: "blob:a".into(),
                    resp: "blob:b".into(),
                    tokens_in: 1000,
                    tokens_out: 50,
                    cached: 800,
                    ms: 900,
                    ttft_ms: 100,
                    finish: "tool_calls".into(),
                },
            ),
            ev(
                5,
                EventKind::Message {
                    role: "assistant".into(),
                    text: "Running them now.".into(),
                    from: None,
                },
            ),
            ev(
                6,
                EventKind::ToolCalled {
                    call_id: "c1".into(),
                    tool: "bash".into(),
                    version: 1,
                    args: r#"{"command":"cargo test"}"#.into(),
                    input: "blob:c".into(),
                },
            ),
            ev(
                7,
                EventKind::ToolReturned {
                    call_id: "c1".into(),
                    tool: "bash".into(),
                    ok: true,
                    ms: 1234,
                    preview: "test result: ok. 3 passed".into(),
                    output: "blob:d".into(),
                    bytes: 30,
                    effect: String::new(),
                },
            ),
            ev(
                8,
                EventKind::InboxReceived {
                    from: "agent:helper".into(),
                    text: "done on my side".into(),
                    urgent: false,
                },
            ),
            ev(
                9,
                EventKind::TurnEnded {
                    reason: "done".into(),
                    ms: 4200,
                    steps: 2,
                    tokens_in: 1000,
                    tokens_out: 50,
                    cached: 800,
                },
            ),
            ServerMsg::Live {
                session: "main".into(),
                seq: 9,
                open: Vec::new(),
            },
        ]
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn type_text(app: &mut App, s: &str) {
        for c in s.chars() {
            app.key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn canned_turn_builds_the_transcript() {
        let mut app = App::new("main");
        for m in canned() {
            app.apply(m);
        }
        assert!(app.live);
        assert_eq!(app.model, "gemma-4-e4b");
        assert_eq!(app.state, SessionState::Idle);
        assert_eq!(
            (app.tokens_in, app.tokens_out, app.cached_pct()),
            (1000, 50, 80)
        );
        assert_eq!(app.entries.len(), 5, "{:#?}", app.entries);
        assert!(matches!(&app.entries[0], Entry::Inbox { from, .. } if from == "client:web"));
        assert_eq!(
            app.entries[1],
            Entry::Assistant {
                text: "Running them now.".into(),
                streaming: false
            }
        );
        match &app.entries[2] {
            Entry::Tool {
                tool,
                args,
                outcome: Some(o),
                ..
            } => {
                assert_eq!(tool, "bash");
                assert_eq!(args_summary(args), "cargo test");
                assert!(o.ok);
                assert_eq!(o.ms, 1234);
            }
            other => panic!("expected a finished tool call, got {other:?}"),
        }
        assert!(matches!(&app.entries[3], Entry::Inbox { from, .. } if from == "agent:helper"));
        assert!(
            stats_line(&app.entries[4]).contains("2 steps · 4.2s · 1.0k in / 50 out · 80% cached")
        );
    }

    #[test]
    fn deltas_stream_into_one_entry_while_working() {
        let mut app = App::new("main");
        app.apply(ev(1, EventKind::TurnStarted {}));
        app.apply(ev(1, EventKind::TextDelta { text: "Hel".into() }));
        app.apply(ev(1, EventKind::TextDelta { text: "lo".into() }));
        assert_eq!(app.state, SessionState::Working);
        assert_eq!(
            app.entries,
            vec![Entry::Assistant {
                text: "Hello".into(),
                streaming: true
            }]
        );
    }

    #[test]
    fn replayed_events_are_not_applied_twice() {
        let mut app = App::new("main");
        // Deltas are never traced, so a second replay carries none.
        let replay = canned().into_iter().filter(
            |m| !matches!(m, ServerMsg::Event(e) if matches!(e.kind, EventKind::TextDelta { .. })),
        );
        for m in canned().into_iter().chain(replay) {
            app.apply(m);
        }
        assert_eq!(app.entries.len(), 5);
        assert_eq!(app.tokens_in, 1000);
    }

    #[test]
    fn other_sessions_are_ignored() {
        let mut app = App::new("other");
        for m in canned() {
            app.apply(m);
        }
        assert!(app.entries.is_empty());
        assert!(!app.live);
    }

    #[test]
    fn enter_says_when_idle_and_steers_when_working() {
        let mut app = App::new("main");
        type_text(&mut app, "hi");
        assert_eq!(
            app.key(key(KeyCode::Enter)),
            vec![Action::Send(ClientMsg::Say {
                session: "main".into(),
                text: "hi".into()
            })]
        );
        assert!(app.input.is_empty());
        app.apply(ev(1, EventKind::TurnStarted {}));
        type_text(&mut app, "also this");
        assert_eq!(
            app.key(key(KeyCode::Enter)),
            vec![Action::Send(ClientMsg::Steer {
                session: "main".into(),
                text: "also this".into(),
                urgent: false
            })]
        );
        type_text(&mut app, "stop");
        assert_eq!(
            app.key(ctrl('u')),
            vec![Action::Send(ClientMsg::Steer {
                session: "main".into(),
                text: "stop".into(),
                urgent: true
            })]
        );
        assert_eq!(
            app.key(key(KeyCode::Esc)),
            vec![Action::Send(ClientMsg::Cancel {
                session: "main".into()
            })]
        );
        assert_eq!(app.key(ctrl('q')), vec![Action::Quit]);
        assert!(
            app.key(key(KeyCode::Enter)).is_empty(),
            "empty input sends nothing"
        );
    }

    #[test]
    fn picker_switches_sessions() {
        let mut app = App::new("main");
        for m in canned() {
            app.apply(m);
        }
        assert_eq!(app.key(ctrl('s')), vec![Action::Send(ClientMsg::Sessions)]);
        app.apply(ServerMsg::Sessions {
            sessions: vec![
                info("main", SessionState::Idle),
                info("helper", SessionState::Working),
            ],
        });
        assert_eq!(app.picker.as_ref().unwrap().selected, 0);
        app.key(key(KeyCode::Down));
        let actions = app.key(key(KeyCode::Enter));
        assert_eq!(
            actions,
            vec![
                Action::Send(ClientMsg::Detach {
                    session: "main".into()
                }),
                Action::Send(ClientMsg::Attach {
                    session: "helper".into(),
                    from: 0
                }),
            ]
        );
        assert_eq!(app.session, "helper");
        assert!(app.entries.is_empty() && app.picker.is_none());
    }

    #[test]
    fn print_text_lists_every_entry() {
        let mut app = App::new("main");
        for m in canned() {
            app.apply(m);
        }
        let text = transcript_text(&app);
        assert!(text.contains("✉ client:web: run the tests"));
        assert!(text.contains("Running them now."));
        assert!(text.contains("▸ bash  cargo test  ok 1.2s"));
        assert!(text.contains("✉ agent:helper: done on my side"));
        assert!(text.contains("── done · 2 steps"));
    }

    #[test]
    fn what_the_user_types_is_theirs_and_steers_say_so() {
        let mut app = App::new("main");
        let said = |seq, urgent| {
            ev(
                seq,
                EventKind::InboxReceived {
                    from: "user".into(),
                    text: format!("m{seq}"),
                    urgent,
                },
            )
        };
        app.apply(said(1, false));
        app.apply(ev(2, EventKind::TurnStarted {}));
        app.apply(said(3, false));
        app.apply(said(4, true));
        let tags: Vec<_> = app
            .entries
            .iter()
            .map(|e| match e {
                Entry::User { from, tag, at, .. } => {
                    assert!(from.is_none() && at.is_some());
                    tag.clone()
                }
                other => panic!("expected the user's words, got {other:?}"),
            })
            .collect();
        assert_eq!(tags, [None, Some("steer".into()), Some("urgent".into())]);
        assert!(transcript_text(&app).contains("> [steer] m3"));
    }

    #[test]
    fn the_status_names_the_endpoint() {
        let config = serde_json::json!({"model": {"kind": "openai", "base_url": "http://127.0.0.1:8080/v1"}});
        assert_eq!(endpoint(&config), "openai · 127.0.0.1:8080");
        let config = serde_json::json!({"profile": "haiku", "model": {"kind": "anthropic"}});
        assert_eq!(endpoint(&config), "profile haiku · anthropic");
    }

    #[test]
    fn helpers_format_compactly() {
        assert_eq!(compact(999), "999");
        assert_eq!(compact(12_345), "12.3k");
        assert_eq!(seconds(80), "80ms");
        assert_eq!(
            args_summary(r#"{"path":"src/lib.rs","limit":5}"#),
            "src/lib.rs"
        );
        assert_eq!(
            args_summary("{\"command\":\"echo a\\nb"),
            "{\"command\":\"echo a\\nb"
        );
        assert_eq!(one_line("abcdef", 4), "abc…");
    }
}
