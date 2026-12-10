//! `api_map` on an app that shows a stranger only its sign-in page: the
//! extension says which scripts the signed-in app loaded, and those name
//! the rest of the API.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Host, ToolCx, ToolResult};
use thumbs_proto::{EventKind, Seq, SessionId, SessionInfo, ToolSource, ToolSpec};
use thumbs_script::auth::{MemVault, Vault};
use thumbs_script::capture::{Exchange, Put, Store};
use thumbs_script::connect::{HttpRequest, HttpResponse, Net};
use thumbs_script::learn::{Learn, tools};
use thumbs_script::tool::Adapters;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "s3cret-t0ken-value";

#[derive(Default)]
struct Rec(Mutex<Vec<String>>);

#[async_trait]
impl Host for Rec {
    async fn invoke(&self, _: &ToolCx, name: &str, _: Json) -> ToolResult {
        ToolResult::err(format!("no {name}"))
    }
    fn emit(&self, _: &SessionId, _: Option<Seq>, _: EventKind) -> Seq {
        0
    }
    async fn spawn_agent(
        &self,
        _: &SessionId,
        name: &str,
        _: &str,
        _: Option<Json>,
    ) -> anyhow::Result<SessionId> {
        Ok(name.into())
    }
    async fn send(&self, _: &SessionId, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn sessions(&self) -> Vec<SessionInfo> {
        vec![]
    }
    fn tools(&self) -> Vec<ToolSpec> {
        vec![]
    }
    async fn put_tool(&self, spec: ToolSpec, _: ToolSource) -> anyhow::Result<u32> {
        self.0.lock().unwrap().push(spec.name);
        Ok(1)
    }
    fn trace_dir(&self) -> PathBuf {
        "/tmp".into()
    }
}

#[derive(Default)]
struct Site(Mutex<Vec<HttpRequest>>);

const APP: &str = "const q=gql`query GetTeams { teams { id name } }`;\
    const m=gql`mutation DropTeam($id: ID!) { dropTeam(id: $id) }`;\
    const c={me:()=>fetch('/v1/me'),quit:()=>fetch('/v1/me',{method:'DELETE'}),\
    team:(id)=>fetch(`/v1/teams/${id}`),stage:()=>fetch('https://api.staging.example.com/v1/admin')};";

#[async_trait]
impl Net for Site {
    async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, String> {
        self.0.lock().unwrap().push(r.clone());
        let signed = r.headers.iter().any(|(_, v)| v.contains(TOKEN));
        let (status, body) = match (r.method.as_str(), r.url.as_str()) {
            ("GET", "https://app.example.com/" | "https://app.example.com") => (
                200,
                "<html><script src=\"/login.js\"></script></html>".into(),
            ),
            ("GET", "https://app.example.com/login.js") => {
                (200, "fetch('/v1/login',{method:'POST'})".into())
            }
            ("GET", "https://app.example.com/static/inner.js") => (200, APP.to_string()),
            ("GET", "https://api.example.com/v1/me") if signed => {
                (200, json!({"name": "Kim"}).to_string())
            }
            ("POST", "https://api.example.com/graphql") if signed => {
                (200, json!({"data": {"teams": [{"id": "1"}]}}).to_string())
            }
            _ if r.url.contains("api.example.com") => {
                (401, json!({"error": "sign in"}).to_string())
            }
            _ => (404, String::new()),
        };
        Ok(HttpResponse {
            status,
            headers: vec![],
            body,
        })
    }
}

#[tokio::test]
async fn a_signed_in_recording_opens_the_rest_of_the_api() {
    let root = std::env::temp_dir().join(format!("thumbs-apimap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = Arc::new(Store::new(root.join("captures")));
    let vault = Arc::new(MemVault::default());
    let site = Arc::new(Site::default());
    let host = Arc::new(Rec::default());
    let learn = Arc::new(Learn {
        adapters: Adapters::default(),
        dir: root.join("adapters"),
        captures: store.clone(),
        vault: vault.clone(),
        net: site.clone(),
        sign_in: Default::default(),
        research: None,
        ask: None,
    });
    let all = tools(learn);
    let map = all.iter().find(|t| t.spec().name == "api_map").unwrap();
    let run = |check: bool| {
        let cx = ToolCx {
            session: "main".into(),
            cwd: "/tmp".into(),
            call_seq: 1,
            host: host.clone(),
            cancel: CancellationToken::new(),
        };
        map.call(
            cx,
            json!({"name": "club", "url": "https://app.example.com/", "check": check}),
        )
    };
    let text = |r: ToolResult| format!("{r:?}");

    // A stranger sees the sign-in.
    let first = text(run(false).await);
    assert!(first.contains("1 operations"), "{first}");

    let seen = |method: &str, url: &str, mime: &str, sent: Option<&str>, got: Option<&str>| Put {
        capture: "club".into(),
        exchange: Exchange {
            method: method.into(),
            url: url.into(),
            status: 200,
            mime: mime.into(),
            request_headers: vec![
                ("Origin".into(), "https://app.example.com".into()),
                ("Authorization".into(), "{{secret:token}}".into()),
            ],
            request_body: sent.map(String::from),
            response_body: got.map(String::from),
            ..Exchange::default()
        },
    };
    for put in [
        seen(
            "GET",
            "https://app.example.com/static/inner.js",
            "text/javascript",
            None,
            None,
        ),
        seen(
            "GET",
            "https://api.example.com/v1/teams/7",
            "application/json",
            None,
            Some("{}"),
        ),
        seen(
            "POST",
            "https://api.example.com/graphql",
            "application/json",
            Some(r#"{"operationName":"GetTeams","query":"query GetTeams { teams { id name } }"}"#),
            Some("{}"),
        ),
    ] {
        store.put(put).unwrap();
    }
    assert_eq!(
        store.read("club").unwrap().len(),
        2,
        "a script isn't traffic"
    );

    // The recording kept the signed-in session, as the extension's does.
    vault
        .set("club", "token", &format!("Bearer {TOKEN}"))
        .unwrap();
    store.set_session("club", "Authorization").unwrap();
    site.0.lock().unwrap().clear();
    let second = text(run(true).await);
    let ops = thumbs_script::api::load(&root.join("adapters/club")).unwrap();
    for (method, path) in [
        ("GET", "/v1/me"),
        ("DELETE", "/v1/me"),
        ("GET", "/v1/teams/{id}"),
    ] {
        assert!(
            ops.values().any(|o| o.method == method
                && o.base.starts_with("https://api.example.com")
                && thumbs_map::find::shape(&o.path) == thumbs_map::find::shape(path)),
            "no {method} {path} in {ops:#?}"
        );
    }
    assert!(ops.contains_key("get_teams") && ops.contains_key("drop_team"));
    assert!(second.contains("2 of 2 reads tried work"), "{second}");

    let sent = site.0.lock().unwrap();
    assert!(
        !sent
            .iter()
            .any(|r| r.method == "DELETE"
                || r.body.as_deref().is_some_and(|b| b.contains("dropTeam"))),
        "only reads are tried"
    );
    assert!(
        !sent
            .iter()
            .any(|r| !r.url.starts_with("https://api.example.com/")
                && r.headers.iter().any(|h| h.1.contains(TOKEN))),
        "the token goes only where the browser sent it, not to a staging host"
    );
    assert!(!second.contains(TOKEN));
    let _ = std::fs::remove_dir_all(&root);
}
