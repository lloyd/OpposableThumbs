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
            ..Default::default()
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
            ..Default::default()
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

/// An OAuth-style sign-in of five requests: a page with a CSRF field and a
/// cookie, a password check that answers with a session token, an
/// authorize redirect carrying a code (PKCE), the code traded for an access
/// token, and that token exchanged for the API's own.
#[derive(Default)]
struct Oauth {
    challenge: Mutex<String>,
    seen: Mutex<Vec<HttpRequest>>,
}

fn b64url(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..=c.len() {
            out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

#[async_trait]
impl Net for Oauth {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        self.seen.lock().unwrap().push(req.clone());
        let header = |name: &str| {
            req.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        let reply = |status: u16, headers: Vec<(&str, String)>, body: String| {
            Ok(HttpResponse {
                status,
                headers: headers
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
                body,
            })
        };
        let no = || reply(403, vec![], "{}".into());
        let url = reqwest::Url::parse(&req.url).unwrap();
        let q = |k: &str| {
            url.query_pairs()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        };
        match (url.host_str().unwrap(), url.path()) {
            ("login.example.com", "/signin") => reply(
                200,
                vec![("Set-Cookie", "flow=F1; Domain=example.com; Path=/".into())],
                r#"<form><input type="hidden" name="csrf" value="c&amp;1"><input name=user></form>"#
                    .into(),
            ),
            ("login.example.com", "/api/authn") => {
                let body: Json = serde_json::from_str(req.body.as_deref().unwrap_or("")).unwrap();
                if body["pass"] == "needs-a-code" {
                    return reply(
                        200,
                        vec![],
                        json!({"status": "MFA_REQUIRED", "stateToken": "state-secret-1"}).to_string(),
                    );
                }
                if !header("cookie").contains("flow=F1")
                    || body != json!({"user": EMAIL, "pass": PASSWORD, "csrf": "c&1"})
                {
                    return no();
                }
                reply(200, vec![], json!({"sessionToken": "st-55e0d1"}).to_string())
            }
            ("login.example.com", "/authorize") => {
                if q("sessionToken") != "st-55e0d1" || q("code_challenge").len() != 43 {
                    return no();
                }
                *self.challenge.lock().unwrap() = q("code_challenge");
                let loc = format!(
                    "https://app.example.com/callback?code=code-91aa&state={}",
                    q("state")
                );
                reply(302, vec![("Location", loc)], String::new())
            }
            ("login.example.com", "/token") => {
                let form = req.body.clone().unwrap_or_default();
                let pairs: Vec<(String, String)> =
                    reqwest::Url::parse(&format!("https://x.invalid/?{form}"))
                        .unwrap()
                        .query_pairs()
                        .map(|(k, v)| (k.into_owned(), v.into_owned()))
                        .collect();
                let get = |k: &str| {
                    pairs
                        .iter()
                        .find(|(n, _)| n == k)
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default()
                };
                use sha2::Digest;
                let hashed = b64url(&sha2::Sha256::digest(get("code_verifier").as_bytes()));
                if get("code") != "code-91aa" || hashed != *self.challenge.lock().unwrap() {
                    return no();
                }
                reply(200, vec![], json!({"access_token": "at-3c0ffee"}).to_string())
            }
            ("api.example.com", "/exchange") => {
                if header("authorization") != "Bearer at-3c0ffee" {
                    return no();
                }
                reply(
                    200,
                    vec![],
                    json!({"data": {"tokens": [{"jwt": "jwt-final-7"}]}}).to_string(),
                )
            }
            ("api.example.com", "/events") => {
                if header("authorization") != "Bearer jwt-final-7" {
                    return reply(401, vec![], "{}".into());
                }
                reply(200, vec![], json!({"events": [{"title": "vs Real Salt Lake"}]}).to_string())
            }
            _ => reply(404, vec![], "{}".into()),
        }
    }
}

#[tokio::test]
async fn a_sign_in_of_several_steps_passes_values_along() {
    let site = Arc::new(Oauth::default());
    let vault = Arc::new(MemVault::default());
    vault.set("club", "cred:email", EMAIL).unwrap();
    vault.set("club", "cred:password", PASSWORD).unwrap();
    // As a Lua manifest arrives: tables, the steps an array.
    let recipe = recipe(json!({
        "steps": [
            {"method": "GET", "url": "https://login.example.com/signin",
             "take": {"csrf": {"input": "csrf"}}},
            {"url": "https://login.example.com/api/authn",
             "headers": {"Content-Type": "application/json"},
             "body": "{\"user\": \"{{cred:email}}\", \"pass\": \"{{cred:password}}\", \"csrf\": \"{{csrf}}\"}",
             "take": {"session": {"json": "sessionToken"}}},
            {"method": "GET",
             "url": "https://login.example.com/authorize?client_id=app&response_type=code&code_challenge={{pkce:challenge}}&code_challenge_method=S256&state={{random:state}}&sessionToken={{session}}",
             "take": {"code": {"query": "code"}, "state": {"query": "state"}}},
            {"url": "https://login.example.com/token",
             "headers": {"Content-Type": "application/x-www-form-urlencoded"},
             "body": "grant_type=authorization_code&code={{code}}&code_verifier={{pkce:verifier}}",
             "take": {"access": {"json": "access_token"}}},
            {"url": "https://api.example.com/exchange",
             "headers": {"Authorization": "Bearer {{access}}"}}
        ],
        "token": {"json": "data.tokens.0.jwt"}
    }));
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let mut c = Connect::new(
        Manifest {
            name: "club".into(),
            hosts: vec!["login.example.com".into(), "api.example.com".into()],
            ..Default::default()
        },
        site.clone(),
    );
    c.auth = Some(Arc::new(Auth::new("club", recipe, vault.clone())));
    c.sink = Arc::new(move |e| sink.lock().unwrap().push(e));
    let s = Setup {
        site: Arc::new(Site::default()),
        vault: vault.clone(),
        connect: Arc::new(c),
        events: events.clone(),
    };
    let src = r#"
        local r = http.send{url = "https://api.example.com/events"}
        return {status = r.status, title = json.decode(r.body).events[1].title}
    "#;
    assert_eq!(
        go(&s, src).await.unwrap(),
        json!({"status": 200, "title": "vs Real Salt Lake"})
    );
    assert_eq!(vault.get("club", "token").as_deref(), Some("jwt-final-7"));
    let seen = site.seen.lock().unwrap();
    assert_eq!(seen.len(), 6, "five steps, then the call: {seen:?}");
    let shown = format!("{:?}", events.lock().unwrap());
    assert!(
        shown.contains("login step 3 of 5 GET login.example.com/authorize"),
        "{shown}"
    );
    for secret in [
        PASSWORD,
        EMAIL,
        "st-55e0d1",
        "code-91aa",
        "at-3c0ffee",
        "jwt-final-7",
    ] {
        assert!(!shown.contains(secret), "{secret} in {shown}");
    }
}

#[tokio::test]
async fn a_step_that_finds_nothing_says_which_and_shows_no_secret() {
    let site = Arc::new(Oauth::default());
    let vault = Arc::new(MemVault::default());
    vault.set("club", "cred:email", EMAIL).unwrap();
    vault.set("club", "cred:password", PASSWORD).unwrap();
    let recipe = recipe(json!({
        "steps": [
            {"method": "GET", "url": "https://login.example.com/signin",
             "take": {"csrf": {"input": "xsrf_token"}}},
        ],
        "token": {"json": "x"}
    }));
    let mut c = Connect::new(
        Manifest {
            name: "club".into(),
            hosts: vec!["login.example.com".into(), "api.example.com".into()],
            ..Default::default()
        },
        site.clone(),
    );
    c.auth = Some(Arc::new(Auth::new("club", recipe, vault.clone())));
    let s = Setup {
        site: Arc::new(Site::default()),
        vault,
        connect: Arc::new(c),
        events: Arc::new(Mutex::new(Vec::new())),
    };
    let all = go(
        &s,
        r#"return http.send{url = "https://api.example.com/events"}"#,
    )
    .await
    .unwrap_err();
    assert!(
        all.contains("/signin") && all.contains("xsrf_token"),
        "{all}"
    );
    assert!(!all.contains(PASSWORD));
}

#[tokio::test]
async fn a_step_answered_without_its_value_says_what_came_back() {
    let vault = Arc::new(MemVault::default());
    vault.set("club", "cred:password", "needs-a-code").unwrap();
    let mut c = Connect::new(
        Manifest {
            name: "club".into(),
            hosts: vec!["login.example.com".into(), "api.example.com".into()],
            ..Default::default()
        },
        Arc::new(Oauth::default()),
    );
    c.auth = Some(Arc::new(Auth::new(
        "club",
        recipe(json!({
            "steps": [
                {"url": "https://login.example.com/api/authn",
                 "body": "{\"pass\": \"{{cred:password}}\"}",
                 "take": {"session": {"json": "sessionToken"}}},
                {"url": "https://login.example.com/token", "body": "s={{session}}"}
            ],
            "token": {"json": "x"}
        })),
        vault.clone(),
    )));
    let s = Setup {
        site: Arc::new(Site::default()),
        vault,
        connect: Arc::new(c),
        events: Arc::new(Mutex::new(Vec::new())),
    };
    let e = go(
        &s,
        r#"return http.send{url = "https://api.example.com/events"}"#,
    )
    .await
    .unwrap_err();
    assert!(
        e.contains("step 1 of 2") && e.contains("stateToken") && e.contains("MFA_REQUIRED"),
        "{e}"
    );
    assert!(
        !e.contains("state-secret-1") && !e.contains("needs-a-code"),
        "{e}"
    );
}
