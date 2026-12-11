use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use thumbs_proto::{ClientMsg, Event, EventKind, ServerMsg, SessionInfo, SessionState, to_line};
use thumbs_web::{Connect, WebOptions, serve_on};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// Every message any connection sent, in order.
type Seen = Arc<Mutex<Vec<ClientMsg>>>;

fn ev(seq: u64, kind: EventKind) -> ServerMsg {
    ServerMsg::Event(Event {
        seq,
        parent: None,
        session: "main".into(),
        at: String::new(),
        kind,
    })
}

/// A canned session: a user message, a streamed answer, one tool call.
fn script() -> Vec<ServerMsg> {
    vec![
        ev(
            1,
            EventKind::SessionOpened {
                cwd: "/tmp/work".into(),
                model: "fake-model".into(),
                prompt_hash: "p".into(),
                tools_hash: "t".into(),
                config: json!({}),
                parent: None,
            },
        ),
        ev(
            2,
            EventKind::Message {
                role: "user".into(),
                text: "read the <readme>".into(),
                from: None,
            },
        ),
        ev(3, EventKind::TurnStarted {}),
        ev(
            4,
            EventKind::TextDelta {
                text: "Reading ".into(),
            },
        ),
        ev(
            5,
            EventKind::TextDelta {
                text: "it now.".into(),
            },
        ),
        ev(
            6,
            EventKind::Message {
                role: "assistant".into(),
                text: "Reading it now.".into(),
                from: None,
            },
        ),
        ev(
            7,
            EventKind::ToolCalled {
                call_id: "c1".into(),
                tool: "read".into(),
                version: 1,
                args: r#"{"path":"README.md"}"#.into(),
                input: "blob:aa".into(),
            },
        ),
        ev(
            8,
            EventKind::ToolReturned {
                call_id: "c1".into(),
                tool: "read".into(),
                ok: true,
                ms: 13,
                preview: "# Opposable thumbs".into(),
                output: "blob:bb".into(),
                bytes: 5120,
                effect: String::new(),
            },
        ),
        ev(
            9,
            EventKind::TurnEnded {
                reason: "done".into(),
                ms: 1200,
                steps: 2,
                tokens_in: 900,
                tokens_out: 40,
                cached: 800,
            },
        ),
    ]
}

fn fake_welcome(state: SessionState) -> ServerMsg {
    ServerMsg::Welcome {
        protocol: thumbs_proto::PROTOCOL,
        node: "fake".into(),
        version: "0".into(),
        sessions: vec![SessionInfo {
            id: "main".into(),
            cwd: "/tmp/work".into(),
            model: "fake-model".into(),
            state,
            parent: None,
            name: None,
            created_at: String::new(),
            last_seq: 9,
            work: Default::default(),
        }],
    }
}

fn fake_node(state: SessionState) -> (Connect, Seen) {
    let seen: Seen = Arc::default();
    let log = seen.clone();
    let connect: Connect = Arc::new(move || {
        let (ctx, mut crx) = mpsc::unbounded_channel::<ClientMsg>();
        let (stx, srx) = mpsc::unbounded_channel::<ServerMsg>();
        let log = log.clone();
        tokio::spawn(async move {
            while let Some(msg) = crx.recv().await {
                log.lock().unwrap().push(msg.clone());
                let replies = match msg {
                    ClientMsg::Hello { .. } => vec![fake_welcome(state)],
                    ClientMsg::Attach { session, .. } => {
                        let mut out = script();
                        out.push(ServerMsg::Live {
                            session,
                            seq: 9,
                            open: Vec::new(),
                        });
                        out
                    }
                    _ => vec![],
                };
                for r in replies {
                    let _ = stx.send(r);
                }
            }
        });
        (ctx, srx)
    });
    (connect, seen)
}

async fn start(state: SessionState) -> (SocketAddr, Seen) {
    let (connect, seen) = fake_node(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let opts = WebOptions {
        listen: addr,
        connect,
        trace_index: Some(Arc::new(|| Ok("main  9 events".to_string()))),
        trace_page: None,
        capture: Some(Arc::new(|msg| match msg["capture"].as_str() {
            Some("club") => Ok("kept 1 exchange".into()),
            _ => Err("no such capture".into()),
        })),
        site: None,
        teach: None,
    };
    tokio::spawn(serve_on(listener, opts));
    (addr, seen)
}

/// Waits for the fake node to have seen a message matching `want`.
async fn saw(seen: &Seen, want: impl Fn(&ClientMsg) -> bool) -> bool {
    for _ in 0..100 {
        if seen.lock().unwrap().iter().any(&want) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

#[tokio::test]
async fn websocket_round_trips_messages() {
    let (addr, seen) = start(SessionState::Idle).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    let hello = ClientMsg::Hello {
        client: "test".into(),
        filter: None,
    };
    ws.send(Message::text(to_line(&hello))).await.unwrap();
    ws.send(Message::text(
        r#"{"type":"attach","session":"main","from":0}"#,
    ))
    .await
    .unwrap();

    // Frames are compared as text: `session.opened` doesn't deserialize,
    // because its `parent` collides with the event's flattened `parent`.
    let mut want = vec![to_line(&fake_welcome(SessionState::Idle))];
    want.extend(script().iter().map(to_line));
    want.push(to_line(&ServerMsg::Live {
        session: "main".into(),
        seq: 9,
        open: Vec::new(),
    }));
    for line in want {
        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame.unwrap().into_text().unwrap().as_str(), line);
    }

    ws.send(Message::text("not json")).await.unwrap();
    let text = ws.next().await.unwrap().unwrap().into_text().unwrap();
    assert!(matches!(
        serde_json::from_str(&text).unwrap(),
        ServerMsg::Error { .. }
    ));
    assert!(saw(&seen, |m| *m == hello).await);
}

/// Reads a live document until `until` shows up, since it never ends.
async fn read_until(url: String, until: &str) -> String {
    let mut resp = reqwest::get(url).await.unwrap();
    assert_eq!(resp.headers()["content-type"], "text/html; charset=utf-8");
    let mut body = String::new();
    while !body.contains(until) {
        let chunk = tokio::time::timeout(Duration::from_secs(5), resp.chunk())
            .await
            .unwrap()
            .unwrap();
        body.push_str(std::str::from_utf8(&chunk.expect("stream ended early")).unwrap());
    }
    body
}

#[tokio::test]
async fn stream_renders_events_as_html_without_scripts() {
    let (addr, seen) = start(SessionState::Idle).await;
    let body = read_until(format!("http://{addr}/stream?session=main"), "class=turn").await;
    assert!(body.len() > 2048, "starts with padding");
    assert!(body.contains("flex-direction:column-reverse"));
    assert!(
        body.contains("read the &lt;readme&gt;"),
        "user message, escaped"
    );
    assert!(
        body.contains("<span>Reading </span><span>it now.</span>"),
        "deltas as spans"
    );
    assert_eq!(
        body.matches("it now.").count(),
        1,
        "the final message doesn't repeat the deltas"
    );
    assert!(
        body.contains("<details class=tool id=\"t-c1\">"),
        "tool call card"
    );
    assert!(body.contains("# Opposable thumbs"), "tool result preview");
    assert!(body.contains("800 cached"), "turn stats");
    assert!(!body.to_lowercase().contains("<script"));
    assert!(
        saw(
            &seen,
            |m| matches!(m, ClientMsg::Attach { session, from: 0 } if session == "main")
        )
        .await
    );
}

#[tokio::test]
async fn status_shows_model_and_state() {
    let (addr, _) = start(SessionState::Idle).await;
    let body = read_until(format!("http://{addr}/status?session=main"), "</style>\n").await;
    assert!(body.contains("#model::after{content:\"fake-model\"}"));
    assert!(body.contains("#state::after{content:\"idle\"}"));
}

#[tokio::test]
async fn chat_page_frames_the_live_parts() {
    let (addr, _) = start(SessionState::Idle).await;
    let page = reqwest::get(format!("http://{addr}/?session=a%20b"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("src=\"/stream?session=a%20b\""));
    assert!(page.contains("src=\"/compose?session=a%20b\""));
    assert!(!page.to_lowercase().contains("<script"));
    let compose = read_until(
        format!("http://{addr}/compose"),
        "button .send{display:inline}</style>",
    )
    .await;
    assert!(compose.contains("<form method=post action=\"/say\">"));
    assert!(compose.contains("value=\"main\""));
    assert!(
        compose.ends_with("button .send{display:inline}</style>\n"),
        "idle: Send, no steer badge"
    );
}

async fn post(addr: SocketAddr, path: &str, form: &str) -> reqwest::Response {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    client
        .post(format!("http://{addr}{path}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form.to_string())
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn say_forwards_say_or_steer() {
    let (addr, seen) = start(SessionState::Idle).await;
    let resp = post(addr, "/say", "session=main&text=hello+there").await;
    assert_eq!(resp.status(), 303);
    assert_eq!(resp.headers()["location"], "/compose?session=main");
    assert!(
        saw(&seen, |m| *m
            == ClientMsg::Say {
                session: "main".into(),
                text: "hello there".into()
            })
        .await
    );

    post(addr, "/say", "session=main&text=stop&urgent=on").await;
    let urgent = ClientMsg::Steer {
        session: "main".into(),
        text: "stop".into(),
        urgent: true,
    };
    assert!(saw(&seen, |m| *m == urgent).await);

    post(addr, "/cancel", "session=main").await;
    assert!(
        saw(&seen, |m| *m
            == ClientMsg::Cancel {
                session: "main".into()
            })
        .await
    );
}

#[tokio::test]
async fn say_steers_a_working_session() {
    let (addr, seen) = start(SessionState::Working).await;
    post(addr, "/say", "text=also+check+tests").await;
    let steer = ClientMsg::Steer {
        session: "main".into(),
        text: "also check tests".into(),
        urgent: false,
    };
    assert!(saw(&seen, |m| *m == steer).await);
}

#[tokio::test]
async fn sessions_and_traces_pages() {
    let (addr, _) = start(SessionState::Idle).await;
    let sessions = reqwest::get(format!("http://{addr}/sessions"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(sessions.contains("<a href=\"/?session=main\">main</a>"));
    let traces = reqwest::get(format!("http://{addr}/traces"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(traces.contains("<pre>main  9 events</pre>"));
    let trace = reqwest::get(format!("http://{addr}/trace/main"))
        .await
        .unwrap();
    assert_eq!(trace.status(), 404);
}

#[tokio::test]
async fn captures_come_only_from_an_extension() {
    let (addr, _) = start(SessionState::Idle).await;
    let send = |origin: Option<&'static str>, body: &'static str| async move {
        let mut req = reqwest::Client::new()
            .post(format!("http://{addr}/capture"))
            .body(body);
        if let Some(o) = origin {
            req = req.header("Origin", o);
        }
        let r = req.send().await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    };
    let put = r#"{"type": "capture.put", "capture": "club", "exchange": {}}"#;
    let ext = Some("chrome-extension://abcdefghijklmnop");
    assert_eq!(send(ext, put).await, (200, "kept 1 exchange".into()));
    assert_eq!(send(Some("https://evil.example"), put).await.0, 403);
    assert_eq!(send(None, put).await.0, 403);
    assert_eq!(send(ext, r#"{"type": "say"}"#).await.0, 400);
    assert_eq!(
        send(ext, r#"{"type": "capture.put", "capture": "x"}"#).await,
        (400, "no such capture".into())
    );
}
