//! A stand-in node that speaks just enough of the protocol to show the app off
//! without a model: a canned replay, a live turn that streams, a tool call and
//! a steer from another client, then a scripted reply to anything you say.
//!
//! cargo run -p thumbs-mac --example fake_node -- 127.0.0.1:7979
//! THUMBS_URL=ws://127.0.0.1:7979/ws cargo run -p thumbs-mac

use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use thumbs_proto::{ClientMsg, Event, EventKind, ServerMsg, SessionInfo, SessionState, to_line};
use tungstenite::{Message, WebSocket};

struct Script {
    ws: WebSocket<TcpStream>,
    session: String,
    seq: u64,
}

impl Script {
    fn send(&mut self, msg: &ServerMsg) {
        self.ws
            .send(Message::text(to_line(msg)))
            .expect("client went away");
    }

    fn ev(&mut self, kind: EventKind) {
        self.seq += 1;
        let e = Event {
            seq: self.seq,
            parent: self.seq.checked_sub(1).filter(|p| *p > 0),
            session: self.session.clone(),
            at: "2026-12-04T19:30:01.120Z".into(),
            kind,
        };
        self.send(&ServerMsg::Event(e));
    }

    fn stream(&mut self, text: &str, pause: Duration) {
        for word in text.split_inclusive(' ') {
            self.ev(EventKind::TextDelta { text: word.into() });
            thread::sleep(pause);
        }
        self.ev(EventKind::Message {
            role: "assistant".into(),
            text: text.into(),
            from: None,
        });
    }

    fn model(&mut self, tokens_in: u64, cached: u64) {
        self.ev(EventKind::ModelCalled {
            model: "gemma-4-e4b".into(),
            req: "blob:00".into(),
            resp: "blob:01".into(),
            tokens_in,
            tokens_out: 64,
            cached,
            ms: 900,
            ttft_ms: 120,
            finish: "stop".into(),
        });
    }

    fn tool(&mut self, id: &str, tool: &str, args: &str, ok: bool, ms: u64, preview: &str) {
        let call_id = id.to_string();
        self.ev(EventKind::ToolCalled {
            call_id: call_id.clone(),
            tool: tool.into(),
            version: 1,
            args: args.into(),
            input: "blob:02".into(),
        });
        thread::sleep(Duration::from_millis(ms.min(600)));
        self.ev(EventKind::ToolReturned {
            call_id,
            tool: tool.into(),
            ok,
            ms,
            preview: preview.into(),
            output: "blob:03".into(),
            bytes: preview.len() as u64,
            effect: String::new(),
        });
    }

    fn replay(&mut self) {
        self.ev(EventKind::SessionOpened {
            cwd: "/Users/me/src/demo".into(),
            model: "gemma-4-e4b".into(),
            prompt_hash: "9f2c".into(),
            tools_hash: "77ab".into(),
            config: serde_json::json!({}),
            parent: None,
        });
        self.user("What does src/main.rs do?");
        self.ev(EventKind::TurnStarted {});
        self.model(1830, 0);
        self.tool(
            "c1",
            "read",
            r#"{"path":"src/main.rs"}"#,
            true,
            4,
            "fn main() {\n    let args = std::env::args();\n    serve(args)\n}",
        );
        self.model(2210, 1830);
        self.ev(EventKind::Message {
            role: "assistant".into(),
            text: "It parses the command line and hands the arguments to `serve`, which starts the HTTP listener.".into(),
            from: None,
        });
        self.ended();
    }

    fn user(&mut self, text: &str) {
        self.ev(EventKind::Message {
            role: "user".into(),
            text: text.into(),
            from: None,
        });
    }

    fn ended(&mut self) {
        self.ev(EventKind::TurnEnded {
            reason: "done".into(),
            ms: 2400,
            steps: 2,
            tokens_in: 0,
            tokens_out: 0,
            cached: 0,
        });
    }

    fn live_turn(&mut self, prompt: &str) {
        let slow = Duration::from_millis(60);
        self.user(prompt);
        self.ev(EventKind::TurnStarted {});
        self.model(2480, 2210);
        self.stream(
            "Sure. I'll run the tests first to see where things stand.",
            slow,
        );
        self.tool(
            "c2",
            "bash",
            r#"{"command":"cargo test --quiet 2>&1 | tail -5"}"#,
            false,
            1840,
            "error[E0425]: cannot find value `port` in this scope\n --> src/main.rs:3:11",
        );
        self.ev(EventKind::InboxReceived {
            from: "client:tui".into(),
            text: "check the port flag too".into(),
            urgent: false,
        });
        self.model(2950, 2480);
        self.tool(
            "c3",
            "edit",
            r#"{"path":"src/main.rs","old":"serve(args)","new":"serve(args, port)"}"#,
            true,
            3,
            "edited src/main.rs (1 change)",
        );
        self.model(3120, 2950);
        self.stream("The build failed on a missing `port` binding. I added it to the `serve` call, and I'll look at the port flag next as the TUI asked.", slow);
        self.ended();
    }
}

fn info(id: &str, state: SessionState) -> SessionInfo {
    SessionInfo {
        id: id.into(),
        cwd: "/Users/me/src/demo".into(),
        model: "gemma-4-e4b".into(),
        state,
        parent: None,
        name: None,
        created_at: "2026-12-04T19:00:00.000Z".into(),
        last_seq: 0,
        work: Default::default(),
    }
}

fn serve(stream: TcpStream) {
    let ws = tungstenite::accept(stream).expect("websocket handshake");
    let mut s = Script {
        ws,
        session: String::new(),
        seq: 0,
    };
    let sessions = || {
        vec![
            info("main", SessionState::Idle),
            info("helper", SessionState::Idle),
        ]
    };
    s.send(&ServerMsg::Welcome {
        protocol: thumbs_proto::PROTOCOL,
        node: "fake".into(),
        version: "0".into(),
        sessions: sessions(),
    });
    let mut first = true;
    while let Ok(msg) = s.ws.read() {
        let Message::Text(text) = msg else { continue };
        let Ok(msg) = serde_json::from_str::<ClientMsg>(text.as_str()) else {
            continue;
        };
        match msg {
            ClientMsg::Attach { session, .. } => {
                s.session = session.clone();
                s.seq = 0;
                if session == "main" {
                    s.replay();
                }
                s.send(&ServerMsg::Live {
                    session,
                    seq: s.seq,
                    open: Vec::new(),
                });
                if first && s.session == "main" {
                    first = false;
                    thread::sleep(Duration::from_millis(800));
                    s.live_turn("Fix the failing test, please.");
                }
            }
            ClientMsg::Sessions => s.send(&ServerMsg::Sessions {
                sessions: sessions(),
            }),
            ClientMsg::Say { text, .. } => {
                s.user(&text);
                s.ev(EventKind::TurnStarted {});
                s.model(3300, 3120);
                s.stream(
                    &format!("You said \"{text}\". This is a fake node, so that's all I can do."),
                    Duration::from_millis(80),
                );
                s.ended();
            }
            ClientMsg::Steer { text, urgent, .. } => s.ev(EventKind::InboxReceived {
                from: "client:thumbs-mac".into(),
                text,
                urgent,
            }),
            ClientMsg::Cancel { .. } => s.ended(),
            _ => {}
        }
    }
}

fn main() {
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:7979".into());
    let listener = TcpListener::bind(&addr).expect("bind");
    eprintln!("fake node on ws://{addr}/ws");
    for stream in listener.incoming().flatten() {
        thread::spawn(move || serve(stream));
    }
}
