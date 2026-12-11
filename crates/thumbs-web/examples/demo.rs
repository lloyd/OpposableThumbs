//! Serves the web UI against a scripted fake node, for working on the UI
//! without a model: `cargo run -p thumbs-web --example demo`, then open
//! http://127.0.0.1:7979/ and say something.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use thumbs_proto::{ClientMsg, Event, EventKind, ServerMsg, SessionInfo, SessionState};
use thumbs_web::{Connect, WebOptions, serve};
use tokio::sync::{broadcast, mpsc};

#[derive(Default)]
struct Session {
    events: Vec<Event>,
    working: bool,
}

type Shared = Arc<Mutex<Session>>;

fn emit(s: &Shared, live: &broadcast::Sender<Event>, kind: EventKind) {
    let mut s = s.lock().unwrap();
    let seq = s.events.len() as u64 + 1;
    let e = Event {
        seq,
        parent: seq.checked_sub(1),
        session: "main".into(),
        at: String::new(),
        kind,
    };
    if e.kind.traced() {
        s.events.push(e.clone());
    }
    let _ = live.send(e);
}

/// A turn that looks like a real one: streamed text, a tool call, an answer.
async fn turn(s: Shared, live: broadcast::Sender<Event>, text: String) {
    let pause = || tokio::time::sleep(Duration::from_millis(250));
    emit(
        &s,
        &live,
        EventKind::Message {
            role: "user".into(),
            text,
            from: None,
        },
    );
    s.lock().unwrap().working = true;
    emit(&s, &live, EventKind::TurnStarted {});
    let first = "Let me look at the README first.";
    for word in first.split_inclusive(' ') {
        pause().await;
        emit(&s, &live, EventKind::TextDelta { text: word.into() });
    }
    emit(
        &s,
        &live,
        EventKind::Message {
            role: "assistant".into(),
            text: first.into(),
            from: None,
        },
    );
    let args = r#"{"path":"README.md"}"#;
    emit(
        &s,
        &live,
        EventKind::ToolCalled {
            call_id: "c1".into(),
            tool: "read".into(),
            version: 1,
            args: args.into(),
            input: "blob:0".into(),
        },
    );
    pause().await;
    let preview = "# Opposable thumbs\n\nOpposable thumbs is a tiny tool harness, in Rust...";
    emit(
        &s,
        &live,
        EventKind::ToolReturned {
            call_id: "c1".into(),
            tool: "read".into(),
            ok: true,
            ms: 13,
            preview: preview.into(),
            output: "blob:1".into(),
            bytes: 18_230,
            effect: String::new(),
        },
    );
    let answer = "It's a tiny Rust tool harness for testing how far tool search can go.\nEvery UI is a client of one node.";
    for word in answer.split_inclusive(' ') {
        tokio::time::sleep(Duration::from_millis(60)).await;
        emit(&s, &live, EventKind::TextDelta { text: word.into() });
    }
    emit(
        &s,
        &live,
        EventKind::Message {
            role: "assistant".into(),
            text: answer.into(),
            from: None,
        },
    );
    s.lock().unwrap().working = false;
    let ended = EventKind::TurnEnded {
        reason: "done".into(),
        ms: 4200,
        steps: 2,
        tokens_in: 3120,
        tokens_out: 64,
        cached: 2900,
    };
    emit(&s, &live, ended);
}

fn info(s: &Shared) -> SessionInfo {
    let s = s.lock().unwrap();
    SessionInfo {
        id: "main".into(),
        cwd: "/tmp/demo".into(),
        model: "demo-model".into(),
        state: if s.working {
            SessionState::Working
        } else {
            SessionState::Idle
        },
        parent: None,
        name: None,
        created_at: String::new(),
        last_seq: s.events.len() as u64,
        work: Default::default(),
    }
}

fn connector(s: Shared, live: broadcast::Sender<Event>) -> Connect {
    Arc::new(move || {
        let (ctx, mut crx) = mpsc::unbounded_channel();
        let (stx, srx) = mpsc::unbounded_channel();
        let (s, live) = (s.clone(), live.clone());
        tokio::spawn(async move {
            while let Some(msg) = crx.recv().await {
                match msg {
                    ClientMsg::Hello { .. } => {
                        let _ = stx.send(ServerMsg::Welcome {
                            protocol: thumbs_proto::PROTOCOL,
                            node: "demo".into(),
                            version: "0".into(),
                            sessions: vec![info(&s)],
                        });
                    }
                    ClientMsg::Attach { session, from } => {
                        let mut sub = live.subscribe();
                        let past = s.lock().unwrap().events.clone();
                        let seq = past.len() as u64;
                        for e in past.into_iter().filter(|e| e.seq >= from) {
                            let _ = stx.send(ServerMsg::Event(e));
                        }
                        let _ = stx.send(ServerMsg::Live {
                            session,
                            seq,
                            open: Vec::new(),
                        });
                        let stx = stx.clone();
                        tokio::spawn(async move {
                            while let Ok(e) = sub.recv().await {
                                if stx.send(ServerMsg::Event(e)).is_err() {
                                    break;
                                }
                            }
                        });
                    }
                    ClientMsg::Say { text, .. } => {
                        tokio::spawn(turn(s.clone(), live.clone(), text));
                    }
                    ClientMsg::Steer { text, urgent, .. } => {
                        emit(
                            &s,
                            &live,
                            EventKind::InboxReceived {
                                from: "user".into(),
                                text,
                                urgent,
                            },
                        );
                    }
                    _ => {}
                }
            }
        });
        (ctx, srx)
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let s = Shared::default();
    let (live, _) = broadcast::channel(256);
    let opened = EventKind::SessionOpened {
        cwd: "/tmp/demo".into(),
        model: "demo-model".into(),
        prompt_hash: "p".into(),
        tools_hash: "t".into(),
        config: json!({}),
        parent: None,
    };
    emit(&s, &live, opened);
    let listen = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:7979".into())
        .parse()?;
    eprintln!("demo web UI on http://{listen}/");
    let trace_index = Arc::new(|| Ok("main  demo-model  idle\n".to_string()));
    serve(WebOptions {
        listen,
        connect: connector(s, live),
        trace_index: Some(trace_index),
        trace_page: None,
        capture: None,
        site: None,
        teach: None,
    })
    .await
}
