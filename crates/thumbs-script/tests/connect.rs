use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_script::connect::{Connect, Event, HttpRequest, HttpResponse, Manifest, Net};
use thumbs_script::fake::{FakeNet, Fixture, Recorder};
use thumbs_script::{Budget, Run, ScriptError, replay, run};
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "sk-live-7f3a9c";

fn fixture(method: &str, url: &str, status: u16, headers: &[(&str, &str)], body: &str) -> Fixture {
    Fixture {
        request: HttpRequest {
            method: method.into(),
            url: url.into(),
            headers: vec![],
            body: None,
        },
        response: HttpResponse {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.into(),
        },
    }
}

fn fixtures() -> Vec<Fixture> {
    vec![
        fixture(
            "GET",
            "https://api.example.com/events?team=u17",
            200,
            &[
                ("content-type", "application/json"),
                ("set-cookie", "session=abc"),
            ],
            r#"{"events": [{"id": 1125899906842624, "title": "vs Real Salt Lake", "start": "2026-12-12T15:00:00Z"},
                           {"id": 2, "title": "Training", "start": "2026-12-08T23:30:00Z"}]}"#,
        ),
        fixture(
            "GET",
            "https://api.example.com/me",
            200,
            &[("authorization", TOKEN)],
            &format!(r#"{{"name": "Lloyd", "token": "{TOKEN}"}}"#),
        ),
        fixture(
            "GET",
            "https://api.example.com/old",
            302,
            &[("location", "/events?team=u17")],
            "",
        ),
        fixture(
            "GET",
            "https://api.example.com/away",
            302,
            &[("location", "https://evil.example.net/steal")],
            "",
        ),
    ]
}

fn manifest() -> Manifest {
    Manifest {
        name: "demo".into(),
        hosts: vec!["api.example.com".into()],
        ..Default::default()
    }
}

struct Setup {
    connect: Arc<Connect>,
    events: Arc<Mutex<Vec<Event>>>,
}

fn setup(net: Arc<dyn Net>) -> Setup {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let mut c = Connect::new(manifest(), net);
    c.sink = Arc::new(move |e| sink.lock().unwrap().push(e));
    c.clock = Arc::new(|| 1_765_000_000_000);
    c.secrets = vec![TOKEN.into()];
    Setup {
        connect: Arc::new(c),
        events,
    }
}

async fn go(s: &Setup, src: &str) -> Result<Run, ScriptError> {
    run(
        src,
        Json::Null,
        s.connect.clone(),
        Budget::default(),
        CancellationToken::new(),
    )
    .await
}

#[tokio::test]
async fn an_adapter_answers_from_fixtures_with_no_network() {
    let s = setup(Arc::new(FakeNet::new(fixtures())));
    let r = go(&s, r#"
        local r = http.send{url = "https://api.example.com/events?team=u17"}
        local events = json.decode(r.body).events
        local out = {}
        for i, e in ipairs(events) do out[i] = e.title end
        return {status = r.status, titles = out, first = events[1].id, cookie = r.headers["set-cookie"]}
    "#).await.unwrap();
    assert_eq!(
        r.value,
        json!({"status": 200, "titles": ["vs Real Salt Lake", "Training"], "first": 1125899906842624u64})
    );
    let r = go(&s, r#"return json.decode(http.send{url = "https://api.example.com/old"}.body).events[2].title"#).await;
    assert_eq!(r.unwrap().value, json!("Training"));
}

#[tokio::test]
async fn hosts_outside_the_manifest_are_denied() {
    let s = setup(Arc::new(FakeNet::new(fixtures())));
    for (src, why) in [
        (
            r#"return http.send{url = "https://evil.example.net/x"}"#,
            "host evil.example.net is not in the demo adapter's manifest",
        ),
        (
            r#"return http.send{url = "https://api.example.com/away"}"#,
            "host evil.example.net is not in the demo adapter's manifest",
        ),
        (
            r#"return http.send{url = "http://api.example.com/events"}"#,
            "only https is allowed",
        ),
    ] {
        let r = go(&s, src).await;
        assert!(
            matches!(&r, Err(ScriptError::Runtime(m)) if m.contains(why)),
            "{src}: {r:?}"
        );
    }
    let denied = s
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, Event::Denied { .. }))
        .count();
    assert_eq!(denied, 3);
}

type Headers = Vec<(String, String)>;

/// Answers every request and keeps the headers it was sent.
#[derive(Default)]
struct Spy(Mutex<Vec<(String, Headers)>>);

#[async_trait]
impl Net for Spy {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        self.0
            .lock()
            .unwrap()
            .push((req.url.clone(), req.headers.clone()));
        let headers = if req.url.ends_with("/hop") {
            vec![("location".into(), "https://cdn.example.com/x".into())]
        } else {
            vec![]
        };
        Ok(HttpResponse {
            status: if req.url.ends_with("/hop") { 302 } else { 200 },
            headers,
            body: "ok".into(),
        })
    }
}

#[tokio::test]
async fn auth_headers_stay_behind_on_a_redirect_to_another_host() {
    let spy = Arc::new(Spy::default());
    let mut c = Connect::new(
        Manifest {
            name: "demo".into(),
            hosts: vec!["api.example.com".into(), "cdn.example.com".into()],
            ..Default::default()
        },
        spy.clone(),
    );
    c.secrets = vec![TOKEN.into()];
    let r = run(
        r#"return http.send{url = "https://api.example.com/hop", headers = {Authorization = "Bearer x", Accept = "text/plain"}}.body"#,
        Json::Null, Arc::new(c), Budget::default(), CancellationToken::new(),
    ).await.unwrap();
    assert_eq!(r.value, json!("ok"));
    let seen = spy.0.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].1.iter().any(|(k, _)| k == "Authorization"));
    assert_eq!(
        seen[1].1,
        vec![("Accept".to_string(), "text/plain".to_string())]
    );
}

#[tokio::test]
async fn no_secret_reaches_a_script_a_trace_or_a_fixture() {
    let rec = Arc::new(Recorder::new(
        Arc::new(FakeNet::new(fixtures())),
        vec![TOKEN.into()],
    ));
    let s = setup(rec.clone());
    let r = go(&s, &format!(r#"
        local r = http.send{{url = "https://api.example.com/me", headers = {{Authorization = "Bearer {TOKEN}"}}}}
        log("info", r.body)
        print(r.body)
        return {{body = r.body, headers = r.headers}}
    "#)).await.unwrap();
    let everything = format!(
        "{} {:?} {:?} {}",
        r.value,
        r.output,
        s.events.lock().unwrap(),
        rec.to_json()
    );
    assert!(!everything.contains(TOKEN), "{everything}");
    assert!(r.value["body"].as_str().unwrap().contains("[redacted]"));
}

#[tokio::test]
async fn deadline_now_kv_and_log() {
    let s = setup(Arc::new(FakeNet::new(fixtures())));
    let r = go(&s, r#"
        local a, why = deadline(30, function() sleep(5000) return "late" end)
        local b = deadline(1000, function() return http.send{url = "https://api.example.com/me"}.status end)
        local ok, e = pcall(deadline, 1000, function() error("inner", 0) end)
        kv.set("cursor", {page = 3})
        log("info", "hello")
        return {a = a, why = why, b = b, e = e, now = now(), cursor = kv.get("cursor").page, none = kv.get("nope")}
    "#).await.unwrap();
    assert_eq!(
        r.value,
        json!({"why": "timeout", "b": 200, "e": "inner", "now": 1_765_000_000_000i64, "cursor": 3})
    );
    assert!(
        r.used.wall < Duration::from_millis(1000),
        "{:?}",
        r.used.wall
    );
    assert_eq!(
        r.used.requests, 1,
        "only http.send counts against the request budget"
    );
    let events = s.events.lock().unwrap();
    assert!(events.contains(&Event::Log {
        level: "info".into(),
        msg: "hello".into()
    }));
    assert!(events.contains(&Event::Kv {
        op: "set",
        key: "cursor".into()
    }));
}

/// Answers from fixtures after a delay that differs by url, and from one
/// instance to another, so replies arrive in different orders.
struct Jitter(FakeNet, u64);

#[async_trait]
impl Net for Jitter {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        let n = req.url.len() as u64 * self.1 % 23;
        tokio::time::sleep(Duration::from_millis(n)).await;
        self.0.send(req).await
    }
}

#[tokio::test]
async fn a_replay_sees_replies_in_the_recorded_order() {
    let mut fx = Vec::new();
    for i in 0..8 {
        fx.push(fixture(
            "GET",
            &format!("https://api.example.com/{}", "x".repeat(i)),
            200,
            &[],
            &i.to_string(),
        ));
    }
    // Each branch appends when its reply lands, so the order shows.
    let src = r#"
        local order = {}
        local fns = {}
        for i = 0, 7 do
          fns[i + 1] = function()
            local r = http.send{url = "https://api.example.com/" .. string.rep("x", i)}
            order[#order + 1] = r.body
          end
        end
        parallel(fns)
        return order
    "#;
    let first = setup(Arc::new(Jitter(FakeNet::new(fx.clone()), 7)));
    let recorded = go(&first, src).await.unwrap();
    for seed in [3, 11, 13] {
        let s = setup(Arc::new(Jitter(FakeNet::new(fx.clone()), seed)));
        let again = replay(
            src,
            Json::Null,
            s.connect.clone(),
            Budget::default(),
            CancellationToken::new(),
            recorded.batches.clone(),
        )
        .await
        .unwrap();
        assert_eq!(again.value, recorded.value, "seed {seed}");
        assert_eq!(again.batches, recorded.batches);
    }
}
