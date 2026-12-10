//! Learning an adapter, end to end, with no network but loopback: the
//! built `thumbs node --test-site` serves the made-up club site and takes a
//! session captured the way the extension sends it.  A scripted model then
//! does what the builder does (read the capture, write the adapter, test it
//! on fixtures and live) and uses the tool it made, before and after the
//! site expires its token.  Nothing the model saw, and nothing on disk but
//! the vault, holds the password, a token or a cookie.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use thumbs_proto::{ClientMsg, EventKind, ServerMsg, to_line};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

const BIN: &str = env!("CARGO_BIN_EXE_thumbs");
const WAIT: Duration = Duration::from_secs(30);
const EMAIL: &str = "sam.parent@example.com";
const PASSWORD: &str = "correct-horse-7";

/// A fake OpenAI-compatible model that answers each call with the next
/// reply queued for the session asking, and "(done)" when there's none.
/// The builder (its task says so) has a queue of its own.  A reply with a
/// `when` waits until the request holds that text.
struct Fake {
    url: String,
    queue: Arc<Mutex<VecDeque<Value>>>,
    builder: Arc<Mutex<VecDeque<Value>>>,
    seen: Arc<Mutex<Vec<Value>>>,
}

const BUILDER: &str = "You build an adapter: Lua that answers";

impl Fake {
    async fn start() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let queue: Arc<Mutex<VecDeque<Value>>> = Arc::default();
        let builder: Arc<Mutex<VecDeque<Value>>> = Arc::default();
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let (q, b, log) = (queue.clone(), builder.clone(), seen.clone());
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let body = read_body(&mut sock).await;
                let text = body.to_string();
                let q = if text.contains(BUILDER) { &b } else { &q };
                let next = {
                    let mut q = q.lock().unwrap();
                    let ready = q
                        .front()
                        .is_some_and(|r| r["when"].as_str().is_none_or(|w| text.contains(w)));
                    if ready { q.pop_front() } else { None }
                };
                if !text.contains(BUILDER) {
                    log.lock().unwrap().push(body);
                }
                sock.write_all(sse(next).as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
        });
        Fake {
            url,
            queue,
            builder,
            seen,
        }
    }

    fn call(&self, name: &str, args: Value) {
        self.queue
            .lock()
            .unwrap()
            .push_back(json!({"call": [name, args]}));
    }

    /// Main's call once the request holds `when`.
    fn call_when(&self, when: &str, name: &str, args: Value) {
        self.queue
            .lock()
            .unwrap()
            .push_back(json!({"call": [name, args], "when": when}));
    }

    fn build(&self, name: &str, args: Value) {
        self.builder
            .lock()
            .unwrap()
            .push_back(json!({"call": [name, args]}));
    }

    fn build_says(&self, text: &str) {
        self.builder
            .lock()
            .unwrap()
            .push_back(json!({"text": text}));
    }
}

async fn read_body(sock: &mut TcpStream) -> Value {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = sock.read(&mut chunk).await.unwrap();
        buf.extend_from_slice(&chunk[..n]);
        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
        let len: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map_or(0, |v| v.trim().parse().unwrap());
        while buf.len() < end + 4 + len {
            let n = sock.read(&mut chunk).await.unwrap();
            buf.extend_from_slice(&chunk[..n]);
        }
        return serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap();
    }
}

fn sse(next: Option<Value>) -> String {
    let (delta, finish) = match next {
        Some(r) if r["call"].is_array() => {
            let c = &r["call"];
            (
                json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                       "function": {"name": c[0], "arguments": c[1].to_string()}}]}),
                "tool_calls",
            )
        }
        Some(r) => (json!({"content": r["text"]}), "stop"),
        None => (json!({"content": "(done)"}), "stop"),
    };
    let events = [
        json!({"choices": [{"index": 0, "delta": delta}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 1}}),
    ];
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}data: [DONE]\n\n"
    )
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn ws_send(ws: &mut Ws, m: ClientMsg) {
    ws.send(Message::Text(to_line(&m).into())).await.unwrap();
}

async fn ws_next(ws: &mut Ws) -> ServerMsg {
    loop {
        let frame = timeout(WAIT, ws.next())
            .await
            .expect("no frame from the node")
            .unwrap()
            .unwrap();
        if let Message::Text(t) = frame {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

/// Says `text` to main and returns the turn's events.
async fn turn(ws: &mut Ws, text: &str) -> Vec<EventKind> {
    ws_send(
        ws,
        ClientMsg::Say {
            session: "main".into(),
            text: text.into(),
        },
    )
    .await;
    let mut out = vec![];
    loop {
        if let ServerMsg::Event(e) = ws_next(ws).await {
            let end = matches!(e.kind, EventKind::TurnEnded { .. });
            out.push(e.kind);
            if end {
                return out;
            }
        }
    }
}

/// Starts the node with HOME in `root`, returning it and its address.
async fn node(root: &Path, fake: &Fake) -> (Child, String) {
    let mut child = Command::new(BIN)
        .args(["--config"])
        .arg(root.join("config.toml"))
        .args([
            "node",
            "--listen",
            "127.0.0.1:0",
            "--test-site",
            "--base-url",
            &fake.url,
            "--model",
            "fake",
        ])
        .arg("--cwd")
        .arg(root.join("work"))
        .env("HOME", root)
        .env("THUMBS_VAULT", root.join(".thumbs/vault.json"))
        .env("THUMBS_NO_BROWSER", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = timeout(WAIT, out.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let addr = first
        .split_whitespace()
        .find_map(|w| w.strip_prefix("http://"))
        .map(|w| w.trim_end_matches('/').to_string())
        .unwrap_or_else(|| panic!("no address in {first:?}"));
    tokio::spawn(async move { while let Ok(Some(_)) = out.next_line().await {} });
    (child, addr)
}

/// Uses the site the way its web app would, sending each exchange to the
/// node as the extension does.  Returns the token and cookie the browser got.
async fn browse(addr: &str) -> (String, String) {
    let http = reqwest::Client::new();
    let site = format!("http://{addr}/site");
    let mut token = String::new();
    let mut cookie = String::new();
    let calls: Vec<(&str, String, Option<Value>)> = vec![
        (
            "POST",
            "/api/login".into(),
            Some(json!({"email": EMAIL, "password": PASSWORD})),
        ),
        ("GET", "/api/me".into(), None),
        (
            "GET",
            "/api/teams/u17/events?from=2026-12-07&to=2026-12-13".into(),
            None,
        ),
        (
            "GET",
            "/api/teams/u15/events?from=2026-12-07&to=2026-12-13".into(),
            None,
        ),
    ];
    for (method, path, body) in calls {
        let url = format!("{site}{path}");
        let mut req = http.request(method.parse().unwrap(), &url);
        let mut headers = vec![("Accept".to_string(), "application/json".to_string())];
        if !token.is_empty() {
            headers.push(("Authorization".into(), format!("Bearer {token}")));
        }
        if body.is_some() {
            headers.push(("Content-Type".into(), "application/json".into()));
        }
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        if let Some(b) = &body {
            req = req.body(b.to_string());
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let resp_headers: Vec<(String, String)> = resp
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_string()))
            .collect();
        let text = resp.text().await.unwrap();
        assert_eq!(status, 200, "{method} {path}: {text}");
        if let Some((_, c)) = resp_headers.iter().find(|(k, _)| k == "set-cookie") {
            cookie = c
                .split(';')
                .next()
                .unwrap()
                .trim_start_matches("sid=")
                .to_string();
        }
        if path == "/api/login" {
            token = serde_json::from_str::<Value>(&text).unwrap()["auth"]["access_token"]
                .as_str()
                .unwrap()
                .into();
        }
        let put = json!({"type": "capture.put", "capture": "club", "exchange": {
            "method": method, "url": url, "status": status,
            "request_headers": headers, "request_body": body.map(|b| b.to_string()),
            "response_headers": resp_headers, "response_body": text, "mime": "application/json"
        }});
        let r = http
            .post(format!("http://{addr}/capture"))
            .header("Origin", "chrome-extension://teacher")
            .body(put.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    }
    assert!(cookie.len() > 8, "the login set a cookie");
    (token, cookie)
}

fn manifest(addr: &str) -> String {
    format!(
        r#"return {{
  name = "club", description = "The club's schedule",
  hosts = {{"{addr}"}},
  base_url = "http://{addr}/site",
  auth = {{
    login = {{url = "http://{addr}/site/api/login", headers = {{["Content-Type"] = "application/json"}},
             body = '{{"email": "{{{{cred:email}}}}", "password": "{{{{cred:password}}}}"}}'}},
    token = {{json = "auth.access_token"}},
  }},
  operations = {{me = {{path = "/api/me", description = "The account and its teams"}}}},
  tools = {{
    this_week = {{description = "Every team's games and trainings between two dates",
                  input = {{type = "object", properties = {{from = {{type = "string"}}, to = {{type = "string"}}}}}}}},
  }},
}}"#
    )
}

fn this_week(addr: &str) -> String {
    format!(
        r#"local base = "http://{addr}/site"
local me = json.decode(http.send{{url = base .. "/api/me"}}.body)
local fns = {{}}
for i, t in ipairs(me.teams) do
  fns[i] = function()
    local r = http.send{{url = base .. "/api/teams/" .. t.id .. "/events?from=" .. args.from .. "&to=" .. args.to}}
    local out = {{}}
    for j, e in ipairs(json.decode(r.body).events) do
      out[j] = t.name .. ": " .. e.title .. " at " .. e.start
    end
    return out
  end
end
local all = {{}}
for _, list in ipairs(parallel(fns)) do
  for _, e in ipairs(list) do all[#all + 1] = e end
end
table.sort(all, function(a, b) return string.sub(a, -20) < string.sub(b, -20) end)
return all
"#
    )
}

/// Every file under `dir`, as text.
fn all_text(dir: &Path) -> String {
    let mut out = String::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p: PathBuf = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push_str(&String::from_utf8_lossy(&std::fs::read(&p).unwrap()));
            }
        }
    }
    out
}

/// What a tool call returned, from the last model request's messages.
fn results(fake: &Fake) -> Vec<String> {
    let seen = fake.seen.lock().unwrap();
    let last = seen.last().unwrap();
    last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap_or_default().to_string())
        .collect()
}

const WEEK: [&str; 4] = [
    "U17 Boys: Training at 2026-12-08T23:30:00Z",
    "U15 Boys: Training at 2026-12-09T23:00:00Z",
    "U17 Boys: vs Real Salt Lake U17 at 2026-12-12T17:00:00Z",
    "U15 Boys: vs Sporting KC U15 at 2026-12-13T16:00:00Z",
];

#[tokio::test]
async fn a_captured_session_becomes_a_working_adapter_with_no_secret_in_sight() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    std::fs::create_dir_all(root.join("work")).unwrap();
    // A start list keeps tool_search and tool_call, which is how a session
    // reaches a tool made after it opened (rule 11).
    std::fs::write(
        root.join("config.toml"),
        "goals = false\n[tools]\nstart = [\"capture_read\", \"adapter_write\", \"adapter_test\"]\n",
    )
    .unwrap();
    let fake = Fake::start().await;
    let (_node, addr) = node(root, &fake).await;
    let (browser_token, cookie) = browse(&addr).await;

    let week = json!({"from": "2026-12-07", "to": "2026-12-13"});
    fake.call("capture_read", json!({"capture": "club"}));
    fake.call("adapter_write", json!({"name": "club", "manifest": manifest(&addr), "tools": {"this_week": this_week(&addr)}}));
    fake.call(
        "adapter_test",
        json!({"adapter": "club", "tool": "this_week", "args": week}),
    );
    fake.call(
        "adapter_test",
        json!({"adapter": "club", "tool": "this_week", "args": week, "live": true}),
    );
    fake.call(
        "tool_search",
        json!({"looking_for": "this week's games and trainings", "goal": "what's on this week", "domains": [addr]}),
    );
    fake.call(
        "tool_call",
        json!({"name": "club_this_week", "input": week}),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    ws_send(
        &mut ws,
        ClientMsg::Hello {
            client: "test".into(),
            filter: None,
        },
    )
    .await;
    ws_send(
        &mut ws,
        ClientMsg::Attach {
            session: "main".into(),
            from: 0,
        },
    )
    .await;
    while !matches!(ws_next(&mut ws).await, ServerMsg::Live { .. }) {}
    let first = turn(&mut ws, "what's on this week?").await;

    let r = results(&fake);
    assert_eq!(r.len(), 6, "{r:#?}");
    assert!(
        r[4].contains("club_this_week"),
        "search finds it by its domain: {}",
        r[4]
    );
    assert!(
        r[0].contains(r#""password":"{{cred:password}}""#),
        "{}",
        r[0]
    );
    assert!(
        r[0].contains("Authorization: Bearer {{secret:body.auth.access_token}}"),
        "{}",
        r[0]
    );
    assert!(
        r[1].starts_with("Saved and loaded club: club_me, club_this_week"),
        "{}",
        r[1]
    );
    assert!(r[2].starts_with("ok on fixtures"), "{}", r[2]);
    assert!(r[3].starts_with("ok live"), "{}", r[3]);
    for answer in [&r[2], &r[3], &r[5]] {
        let at: Vec<usize> = WEEK
            .iter()
            .map(|w| {
                answer
                    .find(w)
                    .unwrap_or_else(|| panic!("{w} not in {answer}"))
            })
            .collect();
        assert!(at.windows(2).all(|p| p[0] < p[1]), "out of order: {answer}");
    }

    // The site forgets its tokens; the harness logs in again and the
    // script never notices.
    let http = reqwest::Client::new();
    http.post(format!("http://{addr}/site/api/expire"))
        .send()
        .await
        .unwrap();
    fake.call(
        "tool_search",
        json!({"looking_for": "this week's games", "goal": "what's on this week", "domains": [addr]}),
    );
    fake.call(
        "tool_call",
        json!({"name": "club_this_week", "input": week}),
    );
    let second = turn(&mut ws, "and again?").await;
    let again = results(&fake).last().unwrap().clone();
    assert!(again.contains(WEEK[3]), "{again}");
    let steps: Vec<String> = second
        .iter()
        .filter_map(|k| match k {
            EventKind::ScriptStep { what, text, .. } => Some(format!("{what}: {text}")),
            _ => None,
        })
        .collect();
    assert!(
        steps
            .iter()
            .any(|s| s.starts_with("auth: token expired -> 401")),
        "{steps:#?}"
    );
    assert!(
        steps
            .iter()
            .any(|s| s.starts_with("auth: login POST 127.0.0.1/site/api/login -> 200")),
        "{steps:#?}"
    );

    // The secrets are in the vault and nowhere else.
    let vault: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(".thumbs/vault.json")).unwrap())
            .unwrap();
    assert_eq!(vault["club"]["cred:password"], PASSWORD);
    let node_token = vault["club"]["token"].as_str().unwrap().to_string();
    assert_ne!(node_token, browser_token);
    let seen = format!("{:?} {first:?} {second:?}", fake.seen.lock().unwrap());
    let disk = format!(
        "{} {} {}",
        all_text(&root.join(".thumbs/adapters")),
        all_text(&root.join(".thumbs/captures")),
        all_text(&root.join(".thumbs/traces"))
    );
    assert!(
        disk.contains("vs Real Salt Lake U17"),
        "the trace and fixtures hold the answers"
    );
    for secret in [
        PASSWORD,
        EMAIL,
        browser_token.as_str(),
        node_token.as_str(),
        cookie.as_str(),
    ] {
        assert!(!seen.contains(secret), "{secret} reached the model");
        assert!(
            !disk.contains(secret),
            "{secret} is on disk outside the vault"
        );
    }
}

/// The manifest the builder writes from a kept browser session: no login,
/// the session rides in the header the browser sent it in.
fn session_manifest(addr: &str) -> String {
    format!(
        r#"return {{
  name = "club", description = "The club's schedule",
  hosts = {{"{addr}"}},
  base_url = "http://{addr}/site",
  auth = {{send = {{header = "Authorization"}}}},
  operations = {{me = {{path = "/api/me", description = "The account and its teams"}}}},
  tools = {{
    this_week = {{description = "Every team's games and trainings between two dates",
                  input = {{type = "object", properties = {{from = {{type = "string"}}, to = {{type = "string"}}}}}}}},
  }},
}}"#
    )
}

#[tokio::test]
async fn a_browser_lesson_becomes_a_tool_main_answers_with() {
    // The demo, start to finish: main asks thumbs to learn the site in the
    // browser, the extension (played here) records the user signed in,
    // Done starts the builder, which writes and tests a tool on the kept
    // session, and main answers the question with that tool.
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    std::fs::create_dir_all(root.join("work")).unwrap();
    std::fs::write(
        root.join("config.toml"),
        "goals = false\n[tools]\nstart = [\"browser_teach\", \"capture_read\", \"adapter_write\", \"adapter_test\"]\n",
    )
    .unwrap();
    let fake = Fake::start().await;
    let (_node, addr) = node(root, &fake).await;
    let week = json!({"from": "2026-12-07", "to": "2026-12-13"});
    fake.call(
        "browser_teach",
        json!({"site": format!("http://{addr}/site/app"), "goal": "what's on this week",
               "steps": ["Sign in", "Open Calendar: U17 Boys", "Then click Done"], "capture": "club"}),
    );
    fake.build("capture_read", json!({"capture": "club"}));
    fake.build(
        "adapter_write",
        json!({"name": "club", "manifest": session_manifest(&addr), "tools": {"this_week": this_week(&addr)}}),
    );
    fake.build(
        "adapter_test",
        json!({"adapter": "club", "tool": "this_week", "args": week, "live": true}),
    );
    fake.build_says("club_this_week answers what's on between two dates.");
    let report = "club_this_week answers";
    fake.call_when(
        report,
        "tool_search",
        json!({"looking_for": "this week's games and trainings", "goal": "what's on this week", "domains": [addr]}),
    );
    fake.call_when(
        report,
        "tool_call",
        json!({"name": "club_this_week", "input": week}),
    );

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    ws_send(
        &mut ws,
        ClientMsg::Hello {
            client: "test".into(),
            filter: None,
        },
    )
    .await;
    ws_send(
        &mut ws,
        ClientMsg::Attach {
            session: "main".into(),
            from: 0,
        },
    )
    .await;
    while !matches!(ws_next(&mut ws).await, ServerMsg::Live { .. }) {}
    ws_send(
        &mut ws,
        ClientMsg::Say {
            session: "main".into(),
            text: "what's on this week?".into(),
        },
    )
    .await;

    // The extension: it sees the page thumbs opened and takes the lesson.
    let http = reqwest::Client::new();
    let page = http
        .get(format!("http://{addr}/teach?c=club"))
        .send()
        .await
        .unwrap();
    assert_eq!(page.status().as_u16(), 200);
    let lesson = loop {
        let r = http
            .post(format!("http://{addr}/teach/lesson"))
            .header("Origin", "chrome-extension://teacher")
            .body(json!({"capture": "club"}).to_string())
            .send()
            .await
            .unwrap();
        if r.status().is_success() {
            break r.json::<Value>().await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(lesson["capture"], "club");
    assert_eq!(lesson["steps"][1], "Open Calendar: U17 Boys");
    let (browser_token, cookie) = browse(&addr).await;
    let done = http
        .post(format!("http://{addr}/teach/done"))
        .header("Origin", "chrome-extension://teacher")
        .body(json!({"capture": "club"}).to_string())
        .send()
        .await
        .unwrap();
    assert!(done.status().is_success(), "{}", done.text().await.unwrap());

    // Main's two turns: the lesson, then the builder's report.
    let mut statuses = vec![];
    let mut ends = 0;
    while ends < 2 {
        if let ServerMsg::Event(e) = ws_next(&mut ws).await {
            match e.kind {
                EventKind::ScriptStep { what, text, .. } if what == "status" => statuses.push(text),
                EventKind::TurnEnded { .. } => ends += 1,
                _ => {}
            }
        }
    }
    let shown = statuses.join("\n");
    for line in [
        "Opening 127.0.0.1",
        "Recording 127.0.0.1",
        "Recorded 4 requests from 127.0.0.1",
        ", signed in as you",
    ] {
        assert!(shown.contains(line), "{line} not in:\n{shown}");
    }
    let answer = results(&fake).last().unwrap().clone();
    for w in WEEK {
        assert!(answer.contains(w), "{w} not in {answer}");
    }
    // The browser's session is the adapter's token, in the vault only.
    let vault: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(".thumbs/vault.json")).unwrap())
            .unwrap();
    assert_eq!(vault["club"]["token"], format!("Bearer {browser_token}"));
    let seen = format!("{:?}", fake.seen.lock().unwrap());
    let disk = format!(
        "{} {} {}",
        all_text(&root.join(".thumbs/adapters")),
        all_text(&root.join(".thumbs/captures")),
        all_text(&root.join(".thumbs/traces"))
    );
    for secret in [PASSWORD, browser_token.as_str(), cookie.as_str()] {
        assert!(!seen.contains(secret), "{secret} reached the model");
        assert!(
            !disk.contains(secret),
            "{secret} is on disk outside the vault"
        );
    }
}
