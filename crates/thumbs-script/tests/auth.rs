//! Login recipes: the harness logs in, carries the token and renews it, and
//! a script never sees a credential, a token or a 401.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_script::auth::{Auth, FileVault, MemVault, Recipe, Vault};
use thumbs_script::capture::{Exchange, Put, Store};
use thumbs_script::connect::{Connect, Event, HttpRequest, HttpResponse, Manifest, Net};
use thumbs_script::{Budget, run};
use tokio_util::sync::CancellationToken;

const EMAIL: &str = "parent@example.com";
const PASSWORD: &str = "Tr0ub4dor & \"3\"";

/// A site with a JSON login that hands out a new token each time, and an
/// API that takes only the newest.  `expire` makes the current one stale.
#[derive(Default)]
struct Site {
    logins: AtomicU32,
    current: Mutex<String>,
    seen: Mutex<Vec<HttpRequest>>,
}

impl Site {
    fn expire(&self) {
        *self.current.lock().unwrap() = "nobody-has-this".into();
    }
}

#[async_trait]
impl Net for Site {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        self.seen.lock().unwrap().push(req.clone());
        let ok = |body: Json| {
            Ok(HttpResponse {
                status: 200,
                headers: vec![],
                body: body.to_string(),
            })
        };
        let header = |name: &str| {
            req.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };
        if req.url.ends_with("/api/login") {
            let body: Json = serde_json::from_str(req.body.as_deref().unwrap_or(""))
                .map_err(|e| e.to_string())?;
            if body != json!({"email": EMAIL, "password": PASSWORD}) {
                return Ok(HttpResponse {
                    status: 403,
                    headers: vec![],
                    body: "{}".into(),
                });
            }
            let n = self.logins.fetch_add(1, Ordering::SeqCst) + 1;
            let token = format!("tok-{n}-a8f3c1d9");
            *self.current.lock().unwrap() = token.clone();
            return Ok(HttpResponse {
                status: 200,
                headers: vec![(
                    "Set-Cookie".into(),
                    format!("sid=sess-{n}-77e1; Path=/; HttpOnly"),
                )],
                body: json!({"auth": {"access_token": token}}).to_string(),
            });
        }
        let token = self.current.lock().unwrap().clone();
        let by_header = header("authorization") == Some(format!("Bearer {token}"));
        let by_cookie = header("cookie").is_some_and(|c| {
            c.contains(&format!(
                "sid=sess-{}-77e1",
                self.logins.load(Ordering::SeqCst)
            ))
        });
        if !(by_header || by_cookie) || token.is_empty() || token == "nobody-has-this" {
            return Ok(HttpResponse {
                status: 401,
                headers: vec![],
                body: "{}".into(),
            });
        }
        if req.url.ends_with("/api/echo") {
            return ok(json!({"headers": req.headers, "body": req.body}));
        }
        ok(json!({"events": [{"title": "vs Real Salt Lake"}]}))
    }
}

fn recipe(lua_like: Json) -> Recipe {
    serde_json::from_value(lua_like).unwrap()
}

fn json_login() -> Recipe {
    recipe(json!({
        "login": {
            "url": "https://app.example.com/api/login",
            "headers": {"Content-Type": "application/json"},
            "body": "{\"email\": \"{{cred:email}}\", \"password\": \"{{cred:password}}\"}"
        },
        "token": {"json": "auth.access_token"}
    }))
}

struct Setup {
    site: Arc<Site>,
    vault: Arc<MemVault>,
    connect: Arc<Connect>,
    events: Arc<Mutex<Vec<Event>>>,
}

fn setup(recipe: Recipe) -> Setup {
    let site = Arc::new(Site::default());
    let vault = Arc::new(MemVault::default());
    vault.set("club", "cred:email", EMAIL).unwrap();
    vault.set("club", "cred:password", PASSWORD).unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let mut c = Connect::new(
        Manifest {
            name: "club".into(),
            hosts: vec!["app.example.com".into()],
        },
        site.clone(),
    );
    c.auth = Some(Arc::new(Auth::new("club", recipe, vault.clone())));
    c.sink = Arc::new(move |e| sink.lock().unwrap().push(e));
    Setup {
        site,
        vault,
        connect: Arc::new(c),
        events,
    }
}

async fn go(s: &Setup, src: &str) -> Result<Json, String> {
    run(
        src,
        Json::Null,
        s.connect.clone(),
        Budget::default(),
        CancellationToken::new(),
    )
    .await
    .map(|r| r.value)
    .map_err(|e| e.to_string())
}

const EVENTS: &str = r#"
    local r = http.send{url = "https://app.example.com/api/events"}
    return {status = r.status, title = json.decode(r.body).events[1].title}
"#;

#[tokio::test]
async fn the_harness_logs_in_and_the_script_never_knows() {
    let s = setup(json_login());
    let want = json!({"status": 200, "title": "vs Real Salt Lake"});
    assert_eq!(go(&s, EVENTS).await.unwrap(), want);
    assert_eq!(go(&s, EVENTS).await.unwrap(), want);
    assert_eq!(
        s.site.logins.load(Ordering::SeqCst),
        1,
        "the token is reused"
    );
    assert_eq!(
        s.vault.get("club", "token").as_deref(),
        Some("tok-1-a8f3c1d9")
    );

    // An expired token is renewed and the request retried, once.
    s.site.expire();
    assert_eq!(go(&s, EVENTS).await.unwrap(), want);
    assert_eq!(s.site.logins.load(Ordering::SeqCst), 2);

    // Parallel branches that all see a 401 log in once between them.
    s.site.expire();
    let src = format!(
        "return parallel{{function() {EVENTS} end, function() {EVENTS} end, function() {EVENTS} end}}"
    );
    let all = go(&s, &src).await.unwrap();
    assert_eq!(all, json!([want, want, want]));
    assert_eq!(s.site.logins.load(Ordering::SeqCst), 3);

    let events = format!("{:?}", s.events.lock().unwrap());
    assert!(events.contains("token expired"), "{events}");
    for secret in [
        PASSWORD,
        EMAIL,
        "tok-1-a8f3c1d9",
        "tok-2-a8f3c1d9",
        "tok-3-a8f3c1d9",
    ] {
        assert!(!events.contains(secret), "{secret} in {events}");
    }
}

#[tokio::test]
async fn a_script_sees_no_token_and_cant_ask_for_a_credential() {
    let s = setup(json_login());
    // The site echoes what it got: the harness's header and the script's
    // placeholder, which nothing fills in.
    let out = go(&s, r#"
        local r = http.send{method = "POST", url = "https://app.example.com/api/echo", body = "{{cred:password}}"}
        return {body = r.body, hdr = r.headers}
    "#).await.unwrap();
    let text = out.to_string();
    assert!(!text.contains("tok-1"), "{text}");
    assert!(!text.contains("Tr0ub4dor"), "{text}");
    assert!(text.contains("Bearer [redacted]"), "{text}");
    assert!(text.contains("{{cred:password}}"), "{text}");
    let sent = s.site.seen.lock().unwrap();
    assert_eq!(
        sent.last().unwrap().body.as_deref(),
        Some("{{cred:password}}")
    );
    // The login went out with the password escaped for JSON.
    let login: Json = serde_json::from_str(sent[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(login["password"], PASSWORD);
}

#[tokio::test]
async fn a_cookie_session_and_a_failed_login() {
    let s = setup(recipe(json!({
        "login": json_login().login,
        "token": {"cookie": "sid"},
        "renew": [401, 403]
    })));
    assert_eq!(go(&s, EVENTS).await.unwrap()["status"], 200);
    let sent = s.site.seen.lock().unwrap().last().unwrap().headers.clone();
    assert_eq!(
        sent,
        vec![("Cookie".to_string(), "sid=sess-1-77e1".to_string())]
    );

    s.vault.set("club", "cred:password", "wrong").unwrap();
    s.site.expire();
    let e = go(&s, EVENTS).await.unwrap_err();
    assert!(e.contains("login failed with 403"), "{e}");
    assert!(!e.contains("wrong"), "{e}");

    let none = setup(json_login());
    none.vault.set("club", "cred:email", "").unwrap();
    let fresh = Arc::new(MemVault::default());
    let mut c = Connect::new(
        Manifest {
            name: "club".into(),
            hosts: vec!["app.example.com".into()],
        },
        none.site.clone(),
    );
    c.auth = Some(Arc::new(Auth::new("club", json_login(), fresh)));
    let r = run(
        EVENTS,
        Json::Null,
        Arc::new(c),
        Budget::default(),
        CancellationToken::new(),
    )
    .await;
    let e = r.unwrap_err().to_string();
    assert!(e.contains("no cred:email for club in the vault"), "{e}");
}

#[tokio::test]
async fn a_capture_fills_the_vault_that_the_recipe_reads() {
    let d = tempfile::tempdir().unwrap();
    let vault = FileVault::new(d.path().join("vault.json"));
    let store = Store::new(d.path().join("captures"));
    let login = Exchange {
        method: "POST".into(),
        url: "https://app.example.com/api/login".into(),
        status: 200,
        request_body: Some(json!({"email": EMAIL, "password": PASSWORD}).to_string()),
        response_body: Some(json!({"auth": {"access_token": "tok-from-browser-1234"}}).to_string()),
        ..Exchange::default()
    };
    let moved = store
        .put_into(
            Put {
                capture: "club".into(),
                exchange: login,
            },
            &vault,
        )
        .unwrap();
    assert_eq!(moved, 3);
    assert_eq!(
        vault.get("club", "cred:password").as_deref(),
        Some(PASSWORD)
    );
    assert_eq!(
        vault
            .get("club", "secret:body.auth.access_token")
            .as_deref(),
        Some("tok-from-browser-1234")
    );
    let mut values = vault.values("club");
    values.sort();
    assert_eq!(values.len(), 3);

    // A new handle reads what the last one wrote, from a file only its owner can read.
    let again = FileVault::new(d.path().join("vault.json"));
    assert_eq!(again.get("club", "cred:email").as_deref(), Some(EMAIL));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(d.path().join("vault.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let captured = std::fs::read_to_string(d.path().join("captures/club.jsonl")).unwrap();
    assert!(
        !captured.contains(PASSWORD) && !captured.contains("tok-from-browser"),
        "{captured}"
    );
}
