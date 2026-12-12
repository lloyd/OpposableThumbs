//! Everything the window shows, as a plain struct that only [`Chat::apply`]
//! changes, so the UI is a pure function of the messages the node sent.

use serde_json::Value;
use thumbs_proto::{EventKind, ServerMsg, SessionInfo, SessionState, ToolSpec};

use crate::clock::clock;
use crate::timeline::Timeline;

#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    /// What a person typed.  `tag` says how it reached the session (`steer`,
    /// `urgent`), `at` is local wall-clock time.
    User {
        text: String,
        tag: Option<String>,
        at: Option<String>,
    },
    /// `streaming` stays true until the finished `message` replaces the deltas.
    Assistant {
        text: String,
        streaming: bool,
        at: Option<String>,
    },
    Tool(ToolRow),
    /// Steering and agent chatter, which reach the session through its inbox.
    Inbox {
        from: String,
        text: String,
        urgent: bool,
    },
    /// The agent wants an answer from the user.
    Ask {
        text: String,
    },
    /// One-line facts that aren't conversation: searches, registry changes, jobs.
    Note {
        text: String,
    },
    /// What the harness is doing, in a few words: "Mapping 1288 operations".
    Status {
        text: String,
    },
    /// A tool the harness just saved: its source (the connection) and name.
    ToolCard {
        source: String,
        name: String,
    },
    /// A code for the user to approve on a site; `done` once signed in.
    SignIn {
        url: String,
        code: String,
        done: bool,
    },
    /// Tools the registry gained, replaced or dropped in a row, as one
    /// line however many: mapping a site changes a thousand at once.
    ToolsAdded {
        count: usize,
        last: String,
        change: String,
    },
    /// Requests scripts made in a row, as one line.
    Requests {
        count: usize,
        last: String,
    },
    Error {
        text: String,
    },
}

/// A site's icon as the node fetched it, to decode where it's drawn.
#[derive(Clone, Debug, PartialEq)]
pub struct Icon {
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// A goal the node named: from which turn, and whether that turn began it.
#[derive(Clone, Debug, PartialEq)]
pub struct Goal {
    pub turn: usize,
    pub title: String,
    pub new: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolRow {
    pub call_id: String,
    pub tool: String,
    pub args: String,
    pub result: Option<ToolResult>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolResult {
    pub ok: bool,
    pub ms: u64,
    pub preview: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Chat {
    pub session: String,
    pub sessions: Vec<SessionInfo>,
    pub connected: bool,
    /// True once the replay has caught up and events are arriving as they happen.
    pub live: bool,
    pub model: String,
    /// Where the model runs, from the session's config: profile, client kind, host.
    pub endpoint: String,
    pub working: bool,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cached: u64,
    pub last_seq: u64,
    pub items: Vec<Item>,
    pub last_error: Option<String>,
    /// Seconds east of UTC, for message times.
    pub offset: i64,
    /// Secrets the harness is waiting on, oldest first: the sheet shows the
    /// first until it's answered or settled, then the next.
    pub secrets: Vec<SecretPrompt>,
    /// Writes a script waits to make, oldest first, each until it's settled.
    pub confirms: Vec<ConfirmPrompt>,
    /// A researcher is out working for this session: its turn may have
    /// ended, but the work hasn't, until the researcher reports back.
    pub researching: bool,
    /// The node's tools as it last listed them, for a card's Inspect.
    pub tools: Vec<ToolSpec>,
    /// What tools run, by name, as the node last sent it: (language, text).
    pub sources: std::collections::BTreeMap<String, (String, Option<String>)>,
    /// Sites' icons by host, as the node sent them; none for a site without.
    pub icons: std::collections::BTreeMap<String, Option<Icon>>,
    /// Each tool's calls in every session's trace, as the node last sent them.
    pub runs: std::collections::BTreeMap<String, Vec<thumbs_proto::ToolRun>>,
    /// The node's model accounts, once it has said.
    pub accounts: Option<thumbs_proto::Accounts>,
    /// This session's events as timed spans, for waterfalls and roll-ups.
    pub timeline: Timeline,
    /// The goals its turns worked toward, as the node named them.
    pub goals: Vec<Goal>,
    /// Where this session runs and how, so a new chat can start the same way.
    pub opened: Option<(String, serde_json::Value)>,
}

/// What the sheet for a `secret.asked` shows.
#[derive(Clone, Debug, PartialEq)]
pub struct SecretPrompt {
    pub ask: String,
    pub connection: String,
    /// What is asked for, in words: token, email, password.
    pub what: String,
    pub why: String,
    pub hidden: bool,
}

/// What the sheet for a `confirm.asked` shows: the request, as
/// `METHOD host/path`, and the connection whose script wants to make it.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfirmPrompt {
    pub ask: String,
    pub connection: String,
    pub what: String,
}

impl Chat {
    pub fn new(session: &str) -> Chat {
        Chat {
            session: session.to_string(),
            ..Chat::default()
        }
    }

    /// Where a new message goes: this session while it works, else the
    /// session at the top of its parents.  A researcher that's done has
    /// spent its turns; the question is for the agent it worked for.
    pub fn say_to(&self) -> String {
        let mut at = self.session.clone();
        if self.working {
            return at;
        }
        for _ in 0..self.sessions.len() {
            let up = self
                .sessions
                .iter()
                .find(|s| s.id == at)
                .and_then(|s| s.parent.clone());
            match up {
                Some(p) if self.sessions.iter().any(|s| s.id == p) => at = p,
                _ => break,
            }
        }
        at
    }

    /// Forgets the transcript before a fresh replay, keeping what's node-wide.
    pub fn reset(&mut self, session: &str) {
        let sessions = std::mem::take(&mut self.sessions);
        let connected = self.connected;
        let offset = self.offset;
        let tools = std::mem::take(&mut self.tools);
        let sources = std::mem::take(&mut self.sources);
        let icons = std::mem::take(&mut self.icons);
        let accounts = self.accounts.take();
        *self = Chat {
            sessions,
            connected,
            offset,
            tools,
            sources,
            icons,
            accounts,
            ..Chat::new(session)
        };
    }

    /// Prompt tokens served from cache, as a whole percentage of prompt tokens.
    /// A tool by its full name, as the node last listed it.
    pub fn tool(&self, name: &str) -> Option<&ToolSpec> {
        self.tools.iter().find(|t| t.name == name)
    }

    /// What the build panel counts for the turn under way: operations
    /// mapped, requests made, and when the turn started (ms since epoch).
    pub fn build_counts(&self) -> (u64, usize, Option<i64>) {
        let start = self
            .items
            .iter()
            .rposition(|i| matches!(i, Item::User { .. }))
            .map_or(0, |n| n + 1);
        let ops = self.items[start..]
            .iter()
            .filter_map(|i| match i {
                Item::Status { text } => text
                    .strip_prefix("Mapping ")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok(),
                _ => None,
            })
            .sum();
        let turn = self.timeline.turns().saturating_sub(1);
        let requests = self
            .timeline
            .of_turn(Some(turn))
            .iter()
            .filter(|s| s.kind == crate::timeline::SpanKind::Http)
            .count();
        let started = self
            .timeline
            .spans
            .iter()
            .rev()
            .find(|s| s.kind == crate::timeline::SpanKind::Turn)
            .zip(self.timeline.origin)
            .map(|(s, o)| o + s.start);
        (ops, requests, started)
    }

    /// The newest few lines of what the harness is doing this turn: status
    /// lines and requests, oldest first.
    pub fn ticker(&self, n: usize) -> Vec<String> {
        let start = self
            .items
            .iter()
            .rposition(|i| matches!(i, Item::User { .. }))
            .map_or(0, |n| n + 1);
        let mut lines: Vec<String> = self.items[start..]
            .iter()
            .filter_map(|i| match i {
                Item::Status { text } => Some(text.clone()),
                Item::Requests { last, .. } => Some(last.clone()),
                Item::ToolsAdded { count, change, .. } if *count > 1 => {
                    Some(format!("{count} tools {change}"))
                }
                _ => None,
            })
            .collect();
        let keep = lines.len().saturating_sub(n);
        lines.drain(..keep);
        lines
    }

    /// Working on the user's behalf: a turn under way, or a researcher out.
    pub fn busy(&self) -> bool {
        self.working || self.researching
    }

    pub fn cache_pct(&self) -> Option<u64> {
        (self.tokens_in > 0).then(|| self.cached * 100 / self.tokens_in)
    }

    pub fn apply(&mut self, msg: ServerMsg) {
        match msg {
            ServerMsg::Welcome { sessions, .. } | ServerMsg::Sessions { sessions } => {
                self.set_sessions(sessions)
            }
            ServerMsg::Opened { session } => {
                let mut sessions = self.sessions.clone();
                sessions.retain(|s| s.id != session.id);
                sessions.push(session);
                self.set_sessions(sessions);
            }
            ServerMsg::Live { session, seq, open } if session == self.session => {
                // The replay asked for these; only the open ones still wait.
                self.secrets.retain(|p| open.contains(&p.ask));
                self.confirms.retain(|p| open.contains(&p.ask));
                self.live = true;
                self.last_seq = self.last_seq.max(seq);
            }
            ServerMsg::Tools { tools } => self.tools = tools,
            ServerMsg::Icon { host, mime, data } => {
                use base64::Engine;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .unwrap_or_default();
                let icon = (!bytes.is_empty()).then_some(Icon { mime, bytes });
                self.icons.insert(host, icon);
            }
            ServerMsg::ToolSource {
                name,
                language,
                source,
                runs,
            } => {
                self.runs.insert(name.clone(), runs);
                self.sources.insert(name, (language, source));
            }
            ServerMsg::Live { .. } => {}
            ServerMsg::Accounts(a) => self.accounts = Some(*a),
            ServerMsg::Error { message } => {
                self.items.push(Item::Error {
                    text: message.clone(),
                });
                self.last_error = Some(message);
            }
            ServerMsg::Event(e) if e.session == self.session => {
                self.last_seq = self.last_seq.max(e.seq);
                self.timeline.apply(&e.kind, &e.at);
                let at = clock(&e.at, self.offset);
                self.apply_kind(e.kind, at);
            }
            ServerMsg::Event(_) => {}
        }
    }

    fn set_sessions(&mut self, mut sessions: Vec<SessionInfo>) {
        sessions.sort_by(|a, b| a.id.cmp(&b.id));
        if let Some(me) = sessions.iter().find(|s| s.id == self.session) {
            if self.model.is_empty() {
                self.model = me.model.clone();
            }
            // Before the replay arrives, the session list is the only word on whether it's busy.
            if !self.live {
                self.working = me.state == SessionState::Working;
            }
        }
        self.sessions = sessions;
    }

    fn apply_kind(&mut self, kind: EventKind, at: Option<String>) {
        match kind {
            EventKind::SessionOpened {
                model, config, cwd, ..
            } => {
                self.model = model;
                self.endpoint = endpoint(&config);
                self.opened = Some((cwd, config));
            }
            EventKind::TurnStarted {} => self.working = true,
            EventKind::Goal { title, new } => {
                let turn = self.timeline.turns().saturating_sub(1);
                self.goals.push(Goal { turn, title, new });
            }
            EventKind::SecretAsked {
                ask,
                connection,
                name,
                why,
                hidden,
            } => {
                let what = name
                    .strip_prefix("cred:")
                    .unwrap_or(&name)
                    .replace('_', " ");
                let prompt = SecretPrompt {
                    ask,
                    connection,
                    what,
                    why,
                    hidden,
                };
                // Asked again, the same prompt: keep its place in line.
                match self.secrets.iter_mut().find(|p| p.ask == prompt.ask) {
                    Some(p) => *p = prompt,
                    None => {
                        self.note(format!(
                            "asked for your {} {}",
                            prompt.connection, prompt.what
                        ));
                        self.secrets.push(prompt);
                    }
                }
            }
            EventKind::SecretSettled { ask, .. } => self.secrets.retain(|p| p.ask != ask),
            EventKind::ConfirmAsked {
                ask,
                connection,
                what,
            } => {
                if !self.confirms.iter().any(|p| p.ask == ask) {
                    self.note(format!("{connection} asked to {what}"));
                    self.confirms.push(ConfirmPrompt {
                        ask,
                        connection,
                        what,
                    });
                }
            }
            EventKind::ConfirmSettled { ask, allowed } => {
                if let Some(n) = self.confirms.iter().position(|p| p.ask == ask) {
                    let p = self.confirms.remove(n);
                    let how = if allowed { "Allowed" } else { "Refused" };
                    self.note(format!("{how}: {}", p.what));
                }
            }
            // A turn can end while a prompt still waits: an interrupted
            // call goes on as a job.  The prompt stays until it's settled.
            EventKind::TurnEnded { reason, .. } => {
                self.working = false;
                self.finish_streaming();
                if reason != "done" && reason != "stop" && reason != "end" {
                    self.items.push(Item::Note {
                        text: format!("turn ended: {reason}"),
                    });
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
            }
            EventKind::TextDelta { text } => match self.items.last_mut() {
                Some(Item::Assistant {
                    text: t,
                    streaming: true,
                    ..
                }) => t.push_str(&text),
                _ => self.items.push(Item::Assistant {
                    text,
                    streaming: true,
                    at,
                }),
            },
            EventKind::Message { role, text, from } => self.message(&role, text, from, at),
            EventKind::Ask { text } => self.items.push(Item::Ask { text }),
            EventKind::ToolCalled {
                call_id,
                tool,
                args,
                ..
            } => {
                self.finish_streaming();
                if tool == "adapter_research" {
                    self.researching = true;
                }
                self.items.push(Item::Tool(ToolRow {
                    call_id,
                    tool,
                    args,
                    result: None,
                }));
            }
            EventKind::ToolReturned {
                call_id,
                tool,
                ok,
                ms,
                preview,
                ..
            } => {
                if tool == "adapter_research" && !ok {
                    self.researching = false;
                }
                let result = ToolResult { ok, ms, preview };
                let row = self.items.iter_mut().rev().find_map(|i| match i {
                    Item::Tool(r) if r.call_id == call_id => Some(r),
                    _ => None,
                });
                match row {
                    Some(r) => r.result = Some(result),
                    None => self.items.push(Item::Tool(ToolRow {
                        call_id,
                        tool,
                        args: String::new(),
                        result: Some(result),
                    })),
                }
            }
            EventKind::ToolSearched {
                looking_for,
                found,
                searcher,
                ..
            } => {
                // The tool row already says what was looked for.
                let _ = (looking_for, searcher);
                let text = match found.len() {
                    0 => "found no tools".to_string(),
                    1 => format!("found {}", found[0]),
                    n => format!("found {n} tools"),
                };
                self.note(text);
            }
            EventKind::ToolsChanged { name, change, .. } => match self.items.last_mut() {
                Some(Item::ToolsAdded {
                    count,
                    last,
                    change: c,
                }) if *c == change => {
                    *count += 1;
                    *last = name;
                }
                _ => self.items.push(Item::ToolsAdded {
                    count: 1,
                    last: name,
                    change,
                }),
            },
            // Everything a person types reaches the session as an inbox
            // message from "user", and reads as their side of the chat.
            EventKind::InboxReceived { from, text, urgent } if from == "user" => {
                let tag = if urgent {
                    Some("urgent".to_string())
                } else if self.working {
                    Some("steer".to_string())
                } else {
                    None
                };
                self.items.push(Item::User { text, tag, at })
            }
            EventKind::InboxReceived { from, text, urgent } => {
                if from.starts_with("agent:research_") {
                    self.researching = false;
                }
                self.items.push(Item::Inbox { from, text, urgent })
            }
            EventKind::JobStarted { job, tool } => self.note(format!("job {job} started ({tool})")),
            EventKind::JobFinished { job, ok } => self.note(format!(
                "job {job} {}",
                if ok { "finished" } else { "failed" }
            )),
            EventKind::AgentSpawned { name, session } => {
                self.note(format!("agent {name} spawned as session {session}"))
            }
            EventKind::SessionClosed { reason } => self.note(format!("session closed: {reason}")),
            EventKind::VerifyRan {
                why, exit, score, ..
            } => self.note(format!("verify ({why}): exit {exit:?}, score {score:.3}")),
            EventKind::FilesRestored { files, score, .. } => {
                self.note(format!("restored {} at score {score:.3}", files.join(", ")))
            }
            EventKind::ScriptStep { what, text, .. } => self.step(&what, text),
            EventKind::Error { message } => {
                self.items.push(Item::Error {
                    text: message.clone(),
                });
                self.last_error = Some(message);
            }
        }
    }

    fn message(&mut self, role: &str, text: String, from: Option<String>, at: Option<String>) {
        if role != "assistant" {
            match from {
                Some(from) if from != "user" => self.items.push(Item::Inbox {
                    from,
                    text,
                    urgent: false,
                }),
                _ => self.items.push(Item::User {
                    text,
                    tag: None,
                    at,
                }),
            }
            return;
        }
        // The finished message repeats the deltas in full, so it replaces them.
        let streaming = self.items.iter_mut().rev().find_map(|i| match i {
            Item::Assistant {
                text: t,
                streaming: s @ true,
                ..
            } => Some((t, s)),
            _ => None,
        });
        match streaming {
            Some((t, s)) => {
                *t = text;
                *s = false;
            }
            None => self.items.push(Item::Assistant {
                text,
                streaming: false,
                at,
            }),
        }
    }

    fn finish_streaming(&mut self) {
        for item in &mut self.items {
            if let Item::Assistant { streaming, .. } = item {
                *streaming = false;
            }
        }
    }

    pub(crate) fn note(&mut self, text: String) {
        self.items.push(Item::Note { text });
    }

    /// A script's or the harness's step: status lines and sign-in codes
    /// stand out, requests fold into one line, and a run's end is left to
    /// its tool row.
    fn step(&mut self, what: &str, text: String) {
        match what {
            "status" => {
                if text.starts_with("Signed in")
                    && let Some(Item::SignIn { done, .. }) = self
                        .items
                        .iter_mut()
                        .rev()
                        .find(|i| matches!(i, Item::SignIn { .. }))
                {
                    *done = true;
                }
                // "Saved github_open_pulls" is a new tool, shown as its card.
                if let Some(full) = text.strip_prefix("Saved ")
                    && !full.contains(' ')
                    && let Some((source, name)) = full.split_once('_')
                {
                    self.items.push(Item::ToolCard {
                        source: source.into(),
                        name: name.into(),
                    });
                    return;
                }
                self.items.push(Item::Status { text });
            }
            "sign_in" => {
                let (url, code) = sign_in_parts(&text);
                self.items.push(Item::SignIn {
                    url,
                    code,
                    done: false,
                });
            }
            "http" => match self.items.last_mut() {
                Some(Item::Requests { count, last }) => {
                    *count += 1;
                    *last = text;
                }
                _ => self.items.push(Item::Requests {
                    count: 1,
                    last: text,
                }),
            },
            "end" if !text.starts_with("ended:") => {}
            _ => self.note(format!("{what} · {text}")),
        }
    }
}

/// Where a turn has got to in making and using a tool, from the tools it
/// called and what the harness said.  A stage with no event is skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Finding,
    Making,
    SigningIn,
    Checking,
    Ready,
    Using,
}

impl Stage {
    /// The few words the window shows for it.
    pub fn headline(self) -> &'static str {
        match self {
            Stage::Finding => "Looking for a tool",
            Stage::Making => "Making a tool",
            Stage::SigningIn => "Waiting for you to sign in",
            Stage::Checking => "Checking it works",
            Stage::Ready => "Tool ready",
            Stage::Using => "Using the tool",
        }
    }

    fn of_tool(tool: &str) -> Option<Stage> {
        Some(match tool {
            "tool_search" => Stage::Finding,
            "adapter_map" | "adapter_research" | "adapter_learn" | "adapter_ops"
            | "adapter_write" => Stage::Making,
            "sign_in" => Stage::SigningIn,
            "adapter_test" => Stage::Checking,
            "tool_save" => Stage::Ready,
            "tool_call" => Stage::Using,
            _ => return None,
        })
    }
}

impl Chat {
    /// The stage of the turn under way, with the newest status line as its
    /// detail.  Nothing once the turn is over: the answer speaks for itself.
    pub fn stage(&self) -> Option<(Stage, Option<String>)> {
        if !self.busy() {
            return None;
        }
        let start = self
            .items
            .iter()
            .rposition(|i| matches!(i, Item::User { .. }))
            .map_or(0, |n| n + 1);
        let mut stage = None;
        let mut detail = None;
        for item in &self.items[start..] {
            match item {
                Item::Tool(row) => {
                    if let Some(s) = Stage::of_tool(&row.tool) {
                        stage = Some(s);
                        detail = None;
                    }
                }
                Item::SignIn { done: false, .. } => stage = Some(Stage::SigningIn),
                Item::SignIn { done: true, .. } if stage == Some(Stage::SigningIn) => {
                    stage = Some(Stage::Making)
                }
                Item::ToolCard { .. } => {
                    stage = Some(Stage::Ready);
                    detail = None;
                }
                Item::Status { text } => {
                    stage.get_or_insert(Stage::Making);
                    detail = Some(text.clone());
                }
                _ => {}
            }
        }
        if !self.secrets.is_empty() {
            stage = Some(Stage::SigningIn);
        }
        stage.map(|s| (s, detail))
    }
}

/// The page and code in "Sign in at <url> with code <code>".
fn sign_in_parts(text: &str) -> (String, String) {
    let rest = text.strip_prefix("Sign in at ").unwrap_or(text);
    match rest.split_once(" with code ") {
        Some((url, code)) => (url.trim().to_string(), code.trim().to_string()),
        None => (String::new(), rest.to_string()),
    }
}

/// Which endpoint a session talks to, from its `session.opened` config:
/// the profile when the node names one, the client kind and the host.
pub fn endpoint(config: &Value) -> String {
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
    .join(" \u{b7} ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use thumbs_proto::Event;

    fn ev(seq: u64, kind: EventKind) -> ServerMsg {
        ServerMsg::Event(Event {
            seq,
            parent: None,
            session: "main".into(),
            at: "2026-12-04T19:30:01.120Z".into(),
            kind,
        })
    }

    fn delta(seq: u64, t: &str) -> ServerMsg {
        ev(seq, EventKind::TextDelta { text: t.into() })
    }

    fn info(id: &str, state: SessionState) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            cwd: "/tmp".into(),
            model: "gemma".into(),
            state,
            parent: None,
            name: None,
            created_at: String::new(),
            last_seq: 0,
            work: Default::default(),
        }
    }

    #[test]
    fn a_question_typed_at_a_researcher_thats_done_goes_to_main() {
        let mut c = Chat::new("research_teamworks-2");
        let mut r = info("research_teamworks-2", SessionState::Idle);
        r.parent = Some("main".into());
        c.sessions = vec![info("main", SessionState::Idle), r];
        assert_eq!(c.say_to(), "main");
        // While it works, what's typed steers it.
        c.working = true;
        assert_eq!(c.say_to(), "research_teamworks-2");
        // Main itself, or a session whose parent is gone, keeps its own.
        assert_eq!(Chat::new("main").say_to(), "main");
    }

    #[test]
    fn deltas_stream_into_one_bubble_and_the_message_replaces_them() {
        let mut c = Chat::new("main");
        c.apply(ev(1, EventKind::TurnStarted {}));
        assert!(c.working);
        c.apply(delta(2, "Hel"));
        c.apply(delta(3, "lo"));
        assert_eq!(
            c.items,
            vec![Item::Assistant {
                text: "Hello".into(),
                streaming: true,
                at: Some("19:30:01".into())
            }]
        );
        c.apply(ev(
            4,
            EventKind::Message {
                role: "assistant".into(),
                text: "Hello!".into(),
                from: None,
            },
        ));
        assert_eq!(
            c.items,
            vec![Item::Assistant {
                text: "Hello!".into(),
                streaming: false,
                at: Some("19:30:01".into())
            }]
        );
        c.apply(ev(
            5,
            EventKind::TurnEnded {
                reason: "done".into(),
                ms: 9,
                steps: 1,
                tokens_in: 1,
                tokens_out: 1,
                cached: 0,
            },
        ));
        assert!(!c.working);
        assert_eq!(c.items.len(), 1);
        assert_eq!(c.last_seq, 5);
    }

    #[test]
    fn a_replayed_message_without_deltas_gets_its_own_bubble() {
        let mut c = Chat::new("main");
        c.apply(ev(
            1,
            EventKind::Message {
                role: "user".into(),
                text: "hi".into(),
                from: None,
            },
        ));
        c.apply(ev(
            2,
            EventKind::Message {
                role: "assistant".into(),
                text: "yo".into(),
                from: None,
            },
        ));
        c.apply(ev(
            3,
            EventKind::Message {
                role: "assistant".into(),
                text: "again".into(),
                from: None,
            },
        ));
        assert_eq!(
            c.items,
            vec![
                Item::User {
                    text: "hi".into(),
                    tag: None,
                    at: Some("19:30:01".into())
                },
                Item::Assistant {
                    text: "yo".into(),
                    streaming: false,
                    at: Some("19:30:01".into())
                },
                Item::Assistant {
                    text: "again".into(),
                    streaming: false,
                    at: Some("19:30:01".into())
                },
            ]
        );
    }

    #[test]
    fn tool_rows_pair_calls_with_results() {
        let mut c = Chat::new("main");
        c.apply(delta(1, "let me look"));
        c.apply(ev(
            2,
            EventKind::ToolCalled {
                call_id: "c1".into(),
                tool: "read".into(),
                version: 1,
                args: "{\"path\":\"a\"}".into(),
                input: "blob:1".into(),
            },
        ));
        assert_eq!(
            c.items[0],
            Item::Assistant {
                text: "let me look".into(),
                streaming: false,
                at: Some("19:30:01".into())
            }
        );
        c.apply(ev(
            3,
            EventKind::ToolReturned {
                call_id: "c1".into(),
                tool: "read".into(),
                ok: true,
                ms: 13,
                preview: "fn main".into(),
                output: "blob:2".into(),
                bytes: 7,
                effect: String::new(),
            },
        ));
        let Item::Tool(row) = &c.items[1] else {
            panic!("expected a tool row")
        };
        assert_eq!(
            row.result,
            Some(ToolResult {
                ok: true,
                ms: 13,
                preview: "fn main".into()
            })
        );
        c.apply(delta(4, "found it"));
        assert_eq!(c.items.len(), 3);
    }

    #[test]
    fn tokens_add_up_and_cache_is_a_share_of_prompt_tokens() {
        let mut c = Chat::new("main");
        assert_eq!(c.cache_pct(), None);
        for seq in [1, 2] {
            c.apply(ev(
                seq,
                EventKind::ModelCalled {
                    model: "gemma-4-e4b".into(),
                    req: String::new(),
                    resp: String::new(),
                    tokens_in: 1000,
                    tokens_out: 50,
                    cached: 750,
                    ms: 1,
                    ttft_ms: 1,
                    finish: "stop".into(),
                },
            ));
        }
        assert_eq!((c.tokens_in, c.tokens_out, c.cached), (2000, 100, 1500));
        assert_eq!(c.cache_pct(), Some(75));
        assert_eq!(c.model, "gemma-4-e4b");
    }

    #[test]
    fn events_for_other_sessions_are_ignored() {
        let mut c = Chat::new("other");
        c.apply(delta(1, "not mine"));
        assert!(c.items.is_empty());
        assert_eq!(c.last_seq, 0);
    }

    #[test]
    fn inbox_and_agent_messages_are_shown_with_who_sent_them() {
        let mut c = Chat::new("main");
        c.apply(ev(
            1,
            EventKind::InboxReceived {
                from: "client:tui".into(),
                text: "faster".into(),
                urgent: true,
            },
        ));
        c.apply(ev(
            2,
            EventKind::Message {
                role: "user".into(),
                text: "done".into(),
                from: Some("agent:helper".into()),
            },
        ));
        assert_eq!(
            c.items,
            vec![
                Item::Inbox {
                    from: "client:tui".into(),
                    text: "faster".into(),
                    urgent: true
                },
                Item::Inbox {
                    from: "agent:helper".into(),
                    text: "done".into(),
                    urgent: false
                },
            ]
        );
    }

    #[test]
    fn session_list_seeds_state_until_the_replay_is_live() {
        let mut c = Chat::new("main");
        c.apply(ServerMsg::Welcome {
            protocol: thumbs_proto::PROTOCOL,
            node: "n".into(),
            version: "0".into(),
            sessions: vec![
                info("zeta", SessionState::Idle),
                info("main", SessionState::Working),
            ],
        });
        assert!(c.working);
        assert_eq!(c.model, "gemma");
        assert_eq!(
            c.sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["main", "zeta"]
        );
        c.apply(ServerMsg::Live {
            session: "main".into(),
            seq: 7,
            open: Vec::new(),
        });
        assert!(c.live);
        assert_eq!(c.last_seq, 7);
        c.apply(ServerMsg::Sessions {
            sessions: vec![info("main", SessionState::Idle)],
        });
        assert!(c.working, "after live, only turn events move the state");
    }

    #[test]
    fn reset_keeps_the_session_list_and_drops_the_transcript() {
        let mut c = Chat::new("main");
        c.connected = true;
        c.apply(ServerMsg::Sessions {
            sessions: vec![info("main", SessionState::Idle)],
        });
        c.apply(delta(1, "x"));
        c.reset("zeta");
        assert_eq!(c.session, "zeta");
        assert!(c.items.is_empty() && c.connected);
        assert_eq!(c.sessions.len(), 1);
    }

    #[test]
    fn the_users_words_are_theirs_and_steers_say_so() {
        let mut c = Chat::new("main");
        let said = |seq, urgent| {
            ev(
                seq,
                EventKind::InboxReceived {
                    from: "user".into(),
                    text: "go".into(),
                    urgent,
                },
            )
        };
        c.apply(said(1, false));
        c.apply(ev(2, EventKind::TurnStarted {}));
        c.apply(said(3, false));
        c.apply(said(4, true));
        let tags: Vec<_> = c
            .items
            .iter()
            .map(|i| match i {
                Item::User { tag, .. } => tag.clone(),
                other => panic!("expected the user's words, got {other:?}"),
            })
            .collect();
        assert_eq!(tags, [None, Some("steer".into()), Some("urgent".into())]);
    }

    #[test]
    fn session_opened_names_the_endpoint() {
        let mut c = Chat::new("main");
        c.apply(ev(
            1,
            EventKind::SessionOpened {
                cwd: "/".into(),
                model: "gemma-4-e4b".into(),
                prompt_hash: String::new(),
                tools_hash: String::new(),
                config: serde_json::json!({"model": {"kind": "openai", "base_url": "http://127.0.0.1:8080/v1"}}),
                parent: None,
            },
        ));
        assert_eq!(c.endpoint, "openai \u{b7} 127.0.0.1:8080");
    }

    #[test]
    fn errors_show_in_the_transcript() {
        let mut c = Chat::new("main");
        c.apply(ServerMsg::Error {
            message: "no such session".into(),
        });
        assert_eq!(c.last_error.as_deref(), Some("no such session"));
        assert_eq!(
            c.items,
            vec![Item::Error {
                text: "no such session".into()
            }]
        );
    }

    fn step(seq: u64, what: &str, text: &str) -> ServerMsg {
        ev(
            seq,
            EventKind::ScriptStep {
                what: what.into(),
                text: text.into(),
                body: None,
            },
        )
    }

    #[test]
    fn a_saved_tool_is_a_card_and_a_saved_password_a_line() {
        let mut c = Chat::new("main");
        c.apply(step(1, "status", "Saved teamworks_next_game"));
        c.apply(step(2, "status", "Saved your teamworks password"));
        assert_eq!(
            c.items,
            vec![
                Item::ToolCard {
                    source: "teamworks".into(),
                    name: "next_game".into()
                },
                Item::Status {
                    text: "Saved your teamworks password".into()
                },
            ]
        );
    }

    fn asked(seq: u64, ask: &str, name: &str) -> ServerMsg {
        ev(
            seq,
            EventKind::SecretAsked {
                ask: ask.into(),
                connection: "frontier".into(),
                name: name.into(),
                why: "to sign in".into(),
                hidden: name == "cred:password",
            },
        )
    }

    #[test]
    fn secrets_asked_together_wait_in_line_past_the_turns_end() {
        // The Frontier session: password and email asked at once, the user's
        // "are you stuck?" ends the turn, and the password must still show.
        let mut c = Chat::new("main");
        c.apply(asked(1, "secret-4", "cred:password"));
        c.apply(asked(2, "secret-5", "cred:email"));
        let first = &c.secrets[0];
        assert_eq!(
            (first.ask.as_str(), first.what.as_str()),
            ("secret-4", "password")
        );
        assert!(first.hidden);
        assert_eq!(c.secrets.len(), 2);
        c.apply(ev(
            3,
            EventKind::SecretSettled {
                ask: "secret-5".into(),
                given: true,
            },
        ));
        c.apply(ev(
            4,
            EventKind::TurnEnded {
                reason: "done".into(),
                ms: 9,
                steps: 1,
                tokens_in: 0,
                tokens_out: 0,
                cached: 0,
            },
        ));
        let left: Vec<_> = c.secrets.iter().map(|p| p.ask.as_str()).collect();
        assert_eq!(left, ["secret-4"]);
        // Asked again, it's the same prompt, not a second sheet.
        c.apply(asked(5, "secret-4", "cred:password"));
        assert_eq!(c.secrets.len(), 1);
    }

    #[test]
    fn a_write_waits_in_its_own_line_until_its_settled() {
        let mut c = Chat::new("main");
        let asked = |seq, ask: &str| {
            ev(
                seq,
                EventKind::ConfirmAsked {
                    ask: ask.into(),
                    connection: "club".into(),
                    what: "POST api.example.com/rsvp".into(),
                },
            )
        };
        c.apply(asked(1, "confirm-1"));
        c.apply(asked(2, "confirm-1"));
        c.apply(asked(3, "confirm-2"));
        let waiting: Vec<_> = c.confirms.iter().map(|p| p.ask.as_str()).collect();
        assert_eq!(
            waiting,
            ["confirm-1", "confirm-2"],
            "asked again, one prompt"
        );
        c.apply(ev(
            4,
            EventKind::ConfirmSettled {
                ask: "confirm-1".into(),
                allowed: false,
            },
        ));
        assert_eq!(c.confirms.len(), 1);
        assert_eq!(
            c.items.last(),
            Some(&Item::Note {
                text: "Refused: POST api.example.com/rsvp".into()
            })
        );
        c.apply(ServerMsg::Live {
            session: "main".into(),
            seq: 4,
            open: Vec::new(),
        });
        assert!(c.confirms.is_empty());
    }

    #[test]
    fn a_replay_keeps_only_the_prompts_still_open() {
        let mut c = Chat::new("main");
        c.apply(asked(1, "secret-1", "cred:password"));
        c.apply(asked(2, "secret-2", "cred:email"));
        c.apply(ServerMsg::Live {
            session: "main".into(),
            seq: 2,
            open: vec!["secret-2".into()],
        });
        let left: Vec<_> = c.secrets.iter().map(|p| p.ask.as_str()).collect();
        assert_eq!(left, ["secret-2"]);
    }

    #[test]
    fn building_a_connector_reads_as_a_few_lines() {
        let mut c = Chat::new("main");
        c.apply(step(
            1,
            "status",
            "Mapping 1288 operations from api.github.com",
        ));
        for (n, name) in ["github_a", "github_b", "github_c"].iter().enumerate() {
            c.apply(ev(
                2 + n as u64,
                EventKind::ToolsChanged {
                    name: (*name).into(),
                    version: 1,
                    change: "added".into(),
                },
            ));
        }
        c.apply(step(
            5,
            "sign_in",
            "Sign in at https://github.com/login/device with code WDJB-MJHT",
        ));
        c.apply(step(6, "status", "Signed in to api.github.com"));
        c.apply(step(7, "http", "GET https://api.github.com/user/repos 200"));
        c.apply(step(
            8,
            "http",
            "GET https://api.github.com/repos/a/b/pulls 200",
        ));
        c.apply(step(9, "end", "ended ok  fuel=1 requests=2 memory=1KB 3ms"));
        c.apply(step(10, "end", "ended: boom"));
        assert_eq!(
            c.items,
            vec![
                Item::Status {
                    text: "Mapping 1288 operations from api.github.com".into()
                },
                Item::ToolsAdded {
                    count: 3,
                    last: "github_c".into(),
                    change: "added".into()
                },
                Item::SignIn {
                    url: "https://github.com/login/device".into(),
                    code: "WDJB-MJHT".into(),
                    done: true
                },
                Item::Status {
                    text: "Signed in to api.github.com".into()
                },
                Item::Requests {
                    count: 2,
                    last: "GET https://api.github.com/repos/a/b/pulls 200".into()
                },
                Item::Note {
                    text: "end \u{b7} ended: boom".into()
                },
            ]
        );
    }

    fn called(seq: u64, tool: &str) -> ServerMsg {
        ev(
            seq,
            EventKind::ToolCalled {
                call_id: format!("c{seq}"),
                tool: tool.into(),
                version: 1,
                args: "{}".into(),
                input: String::new(),
            },
        )
    }

    #[test]
    fn the_headline_follows_the_turn_from_looking_to_using() {
        let mut c = Chat::new("main");
        let headline = |c: &Chat| c.stage().map(|(s, d)| (s, d.unwrap_or_default()));
        c.apply(ev(
            1,
            EventKind::InboxReceived {
                from: "user".into(),
                text: "when's our next game?".into(),
                urgent: false,
            },
        ));
        c.apply(ev(2, EventKind::TurnStarted {}));
        assert_eq!(c.stage(), None, "nothing has happened yet");
        c.apply(called(3, "tool_search"));
        assert_eq!(headline(&c), Some((Stage::Finding, String::new())));
        c.apply(called(4, "adapter_map"));
        c.apply(step(5, "status", "Reading the club's site"));
        assert_eq!(
            headline(&c),
            Some((Stage::Making, "Reading the club's site".into()))
        );
        c.apply(ev(
            6,
            EventKind::SecretAsked {
                ask: "s1".into(),
                connection: "club".into(),
                name: "cred:password".into(),
                why: "to sign in".into(),
                hidden: true,
            },
        ));
        assert_eq!(c.stage().unwrap().0, Stage::SigningIn);
        c.secrets.clear();
        c.apply(called(7, "adapter_test"));
        assert_eq!(c.stage().unwrap().0, Stage::Checking);
        c.apply(step(8, "status", "Saved club_next_game"));
        assert_eq!(headline(&c), Some((Stage::Ready, String::new())));
        c.apply(called(9, "tool_call"));
        assert_eq!(c.stage().unwrap().0, Stage::Using);
        c.apply(ev(
            10,
            EventKind::TurnEnded {
                reason: "done".into(),
                ms: 9,
                steps: 1,
                tokens_in: 0,
                tokens_out: 0,
                cached: 0,
            },
        ));
        assert_eq!(c.stage(), None, "the answer speaks for itself");
    }

    #[test]
    fn a_researcher_out_keeps_the_headline_after_the_turn_ends() {
        let mut c = Chat::new("main");
        let ended = || EventKind::TurnEnded {
            reason: "done".into(),
            ms: 9,
            steps: 1,
            tokens_in: 0,
            tokens_out: 0,
            cached: 0,
        };
        c.apply(ev(1, EventKind::TurnStarted {}));
        c.apply(called(2, "adapter_research"));
        c.apply(ev(3, ended()));
        assert!(!c.working && c.busy());
        c.apply(step(
            4,
            "status",
            "No public API; reading an open source client",
        ));
        assert_eq!(
            c.stage(),
            Some((
                Stage::Making,
                Some("No public API; reading an open source client".into())
            ))
        );
        c.apply(ev(
            5,
            EventKind::InboxReceived {
                from: "agent:research_club".into(),
                text: "club_next_game works".into(),
                urgent: false,
            },
        ));
        assert!(!c.busy());
        assert_eq!(c.stage(), None);
    }

    #[test]
    fn a_thousand_replaced_tools_read_as_one_line() {
        let mut c = Chat::new("main");
        for n in 0..1288 {
            c.apply(ev(
                n + 1,
                EventKind::ToolsChanged {
                    name: format!("github_op_{n}"),
                    version: 2,
                    change: "replaced".into(),
                },
            ));
        }
        c.apply(ev(
            2000,
            EventKind::ToolSearched {
                looking_for: "my activity".into(),
                found: vec!["a".into(), "b".into()],
                searcher: "lexical".into(),
                goal: String::new(),
                domains: Vec::new(),
            },
        ));
        assert_eq!(
            c.items,
            vec![
                Item::ToolsAdded {
                    count: 1288,
                    last: "github_op_1287".into(),
                    change: "replaced".into()
                },
                Item::Note {
                    text: "found 2 tools".into()
                },
            ]
        );
    }
}
