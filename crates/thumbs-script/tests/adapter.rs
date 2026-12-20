//! The synthetic adapter in `adapters/demo`, loaded and called as registry
//! tools, with the network off.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::search::{LexicalSearcher, SearchRequest, Searcher};
use thumbs_core::{Host, Tool, ToolCx, ToolResult};
use thumbs_proto::{BlobRef, EventKind, Seq, SessionId, SessionInfo, ToolSource, ToolSpec};
use thumbs_script::adapter::Adapter;
use thumbs_script::auth::MemVault;
use thumbs_script::connect::{HttpRequest, HttpResponse};
use thumbs_script::fake::{FakeNet, Fixture};
use thumbs_script::tool::{Adapters, saved, tools};
use tokio_util::sync::CancellationToken;

fn fixture(url: &str, body: Json) -> Fixture {
    Fixture {
        request: HttpRequest {
            method: "GET".into(),
            url: url.into(),
            headers: vec![],
            body: None,
        },
        response: HttpResponse {
            status: 200,
            headers: vec![],
            body: body.to_string(),
        },
    }
}

fn net() -> Arc<FakeNet> {
    Arc::new(FakeNet::new(vec![
        fixture(
            "https://api.example.com/me",
            json!({"name": "Sam", "teams": ["u17", "u15"]}),
        ),
        fixture(
            "https://api.example.com/teams/u17/events",
            json!({"events": [{"title": "vs Real Salt Lake", "start": "2026-12-12T15:00:00Z"}]}),
        ),
        fixture(
            "https://api.example.com/teams/u15/events",
            json!({"events": [{"title": "Training", "start": "2026-12-08T23:30:00Z"}]}),
        ),
        fixture(
            "https://api.example.com/teams/u%2017/events?from=2026-12-01",
            json!({"events": []}),
        ),
    ]))
}

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/demo")
}

async fn adapters() -> Adapters {
    let a = Adapter::load(&dir(), net(), Arc::new(MemVault::default()))
        .await
        .unwrap();
    Adapters::new([a])
}

/// Keeps what tools emit and store.
#[derive(Default)]
struct Rec {
    events: Mutex<Vec<(Option<Seq>, EventKind)>>,
    blobs: Mutex<Vec<String>>,
}

#[async_trait]
impl Host for Rec {
    async fn invoke(&self, _: &ToolCx, name: &str, _: Json) -> ToolResult {
        ToolResult::err(format!("no {name}"))
    }
    fn emit(&self, _: &SessionId, parent: Option<Seq>, kind: EventKind) -> Seq {
        let mut e = self.events.lock().unwrap();
        e.push((parent, kind));
        e.len() as Seq
    }
    async fn spawn_agent(
        &self,
        _: &SessionId,
        _: &str,
        _: &str,
        _: Option<Json>,
    ) -> anyhow::Result<SessionId> {
        anyhow::bail!("no agents")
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
    async fn put_tool(&self, _: ToolSpec, _: ToolSource) -> anyhow::Result<u32> {
        Ok(1)
    }
    fn trace_dir(&self) -> PathBuf {
        "/tmp".into()
    }
    fn put_blob(&self, bytes: &[u8]) -> BlobRef {
        self.blobs
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(bytes).into());
        BlobRef::new()
    }
}

fn blank(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: String::new(),
        input_schema: Json::Null,
        version: 1,
        source: String::new(),
        domains: vec![],
        chest: None,
        keywords: String::new(),
    }
}

fn cx(host: Arc<Rec>) -> ToolCx {
    ToolCx {
        session: "s".into(),
        cwd: "/tmp".into(),
        call_seq: 41,
        host,
        cancel: CancellationToken::new(),
    }
}

fn find<'a>(all: &'a [Arc<dyn Tool>], name: &str) -> &'a Arc<dyn Tool> {
    all.iter()
        .find(|t| t.spec().name == name)
        .unwrap_or_else(|| panic!("no tool {name}"))
}

fn steps(host: &Rec) -> Vec<String> {
    let events = host.events.lock().unwrap();
    events
        .iter()
        .map(|(parent, k)| match k {
            EventKind::ScriptStep { what, text, .. } => {
                assert_eq!(*parent, Some(41), "every step is a child of the call");
                format!("{what}: {text}")
            }
            other => panic!("unexpected {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn operations_and_saved_tools_are_registry_tools() {
    let all = tools(adapters().await);
    let mut names: Vec<String> = all.iter().map(|t| t.spec().name).collect();
    names.sort();
    assert_eq!(names, ["demo_events", "demo_me", "demo_next_events", "run"]);
    let events = find(&all, "demo_events").spec();
    assert_eq!(events.domains, ["api.example.com"]);
    assert_eq!(events.input_schema["required"], json!(["team"]));
    let specs: Vec<Arc<ToolSpec>> = all.iter().map(|t| Arc::new(t.spec())).collect();
    let req = SearchRequest {
        looking_for: "a team's games and trainings".into(),
        goal: "when is the next game".into(),
        domains: vec!["api.example.com".into()],
    };
    let found = LexicalSearcher.search(&req, &specs).await.found;
    assert_eq!(
        found.first().map(String::as_str),
        Some("demo_events"),
        "{found:?}"
    );
}

#[tokio::test]
async fn an_operation_encodes_its_inputs_and_decodes_json() {
    let all = tools(adapters().await);
    let host = Arc::new(Rec::default());
    let r = find(&all, "demo_events")
        .call(
            cx(host.clone()),
            json!({"team": "u 17", "from": "2026-12-01"}),
        )
        .await;
    assert!(r.ok, "{}", r.content);
    let v: Json = serde_json::from_str(&r.content).unwrap();
    assert_eq!(v, json!({"status": 200, "body": {"events": []}}));
    let s = steps(&host);
    assert!(
        s[0].starts_with("http: GET api.example.com/teams/u%2017/events -> 200"),
        "{s:?}"
    );
    assert!(s.last().unwrap().starts_with("end: ended ok"), "{s:?}");
}

#[tokio::test]
async fn a_saved_tool_and_run_answer_from_fixtures() {
    let ads = adapters().await;
    let all = tools(ads.clone());
    let host = Arc::new(Rec::default());
    let r = find(&all, "demo_next_events")
        .call(cx(host.clone()), json!({"limit": 1}))
        .await;
    assert_eq!(r.content, "[\n  \"Training 2026-12-08T23:30:00Z\"\n]");
    assert_eq!(
        steps(&host)
            .iter()
            .filter(|s| s.starts_with("http:"))
            .count(),
        3
    );
    assert!(
        host.blobs
            .lock()
            .unwrap()
            .iter()
            .any(|b| b.contains("vs Real Salt Lake"))
    );

    let host = Arc::new(Rec::default());
    let src = r#"print("hi") return json.decode(http.send{url = "https://api.example.com/me"}.body).teams[args.i]"#;
    let r = find(&all, "run")
        .call(
            cx(host.clone()),
            json!({"connection": "demo", "source": src, "args": {"i": 2}}),
        )
        .await;
    assert_eq!(r.content, "\"u15\"");
    assert!(steps(&host).contains(&"log: [print] hi".to_string()));

    let r = find(&all, "run")
        .call(
            cx(host.clone()),
            json!({"connection": "nope", "source": "return 1"}),
        )
        .await;
    assert!(
        !r.ok && r.content.contains("no connection"),
        "{}",
        r.content
    );

    let spec = blank("demo_teams");
    let t = saved(
        &ads,
        spec,
        "demo",
        "return #json.decode(http.send{url = \"https://api.example.com/me\"}.body).teams".into(),
    )
    .unwrap();
    assert_eq!(t.spec().domains, ["api.example.com"]);
    assert_eq!(
        t.call(cx(Arc::new(Rec::default())), Json::Null)
            .await
            .content,
        "2"
    );
    assert!(saved(&ads, blank("x"), "nope", String::new()).is_err());
}

#[tokio::test]
async fn a_host_outside_the_manifest_fails_the_call_and_is_traced() {
    let all = tools(adapters().await);
    let host = Arc::new(Rec::default());
    let src = r#"return http.send{url = "https://evil.example.net/"}.status"#;
    let r = find(&all, "run")
        .call(
            cx(host.clone()),
            json!({"connection": "demo", "source": src}),
        )
        .await;
    assert!(!r.ok, "{}", r.content);
    let s = steps(&host);
    assert!(
        s[0].starts_with("denied: GET https://evil.example.net/"),
        "{s:?}"
    );
    assert!(s[1].starts_with("end: ended:"), "{s:?}");
}

#[tokio::test]
async fn a_bad_manifest_is_refused() {
    let d = tempfile::tempdir().unwrap();
    for (src, why) in [
        ("return {name = 'a.b', hosts = {}}", "letters, digits and _"),
        ("return {name = 'x'}", "bad manifest"),
        (
            "return http.send{url = 'https://x'}",
            "not available while loading",
        ),
        ("return {name = 'x', hosts = {}, tools = {t = {}}}", "t.lua"),
    ] {
        std::fs::write(d.path().join("adapter.lua"), src).unwrap();
        let e = Adapter::load(d.path(), net(), Arc::new(MemVault::default()))
            .await
            .err()
            .unwrap();
        assert!(e.contains(why), "{src}: {e}");
    }
}

#[tokio::test]
async fn a_manifest_says_how_to_log_in() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("adapter.lua"),
        r#"return {
          name = "club", hosts = {"app.example.com"},
          auth = {
            login = {url = "https://app.example.com/session",
                     headers = {["Content-Type"] = "application/x-www-form-urlencoded"},
                     body = "username={{cred:email}}&password={{cred:password}}"},
            token = {cookie = "sid"},
            renew = {401, 403},
          },
        }"#,
    )
    .unwrap();
    let vault = Arc::new(MemVault::default());
    use thumbs_script::auth::Vault;
    vault.set("club", "cred:email", "a+b@example.com").unwrap();
    vault.set("club", "cred:password", "p&ss word").unwrap();
    let a = Adapter::load(d.path(), net(), vault).await.unwrap();
    let auth = a.connect.auth.as_ref().expect("auth from the manifest");
    assert_eq!(auth.recipe.renew, [401, 403]);
    let req = auth.login_request().unwrap();
    assert_eq!(req.method, "POST");
    assert_eq!(
        req.body.as_deref(),
        Some("username=a%2Bb%40example.com&password=p%26ss%20word")
    );
}

#[tokio::test]
async fn a_manifest_lists_a_sign_in_of_several_steps() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("adapter.lua"),
        r#"return {
          name = "club", hosts = {"id.example.com", "app.example.com"},
          auth = {
            steps = {
              {url = "https://id.example.com/api/authn",
               headers = {["Content-Type"] = "application/json"},
               body = '{"username": "{{cred:email}}", "password": "{{cred:password}}"}',
               take = {session = {json = "sessionToken"}}},
              {method = "GET",
               url = "https://id.example.com/authorize?client_id=abc1&code_challenge={{pkce:challenge}}&state={{random:state}}&sessionToken={{session}}",
               take = {code = {query = "code"}}},
              {url = "https://app.example.com/token", headers = {}, take = {},
               body = "code={{code}}&code_verifier={{pkce:verifier}}"},
            },
            token = {json = "access_token"},
          },
        }"#,
    )
    .unwrap();
    let vault = Arc::new(MemVault::default());
    use thumbs_script::auth::Vault;
    vault.set("club", "cred:email", "a@example.com").unwrap();
    vault.set("club", "cred:password", "pw").unwrap();
    let a = Adapter::load(d.path(), net(), vault).await.unwrap();
    let auth = a.connect.auth.as_ref().expect("auth from the manifest");
    assert!(auth.recipe.replays());
    let steps = auth.steps().unwrap();
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[1].method, "GET");
    assert_eq!(
        steps[0].take["session"].json.as_deref(),
        Some("sessionToken")
    );
    assert_eq!(steps[1].take["code"].query.as_deref(), Some("code"));
    assert!(steps[2].take.is_empty());
    // The first request fills from the vault; the later ones need what
    // the earlier ones take.
    let run = auth.start().unwrap();
    let first = auth.request(&steps[0], &run).unwrap();
    assert_eq!(
        first.body.as_deref(),
        Some(r#"{"username": "a@example.com", "password": "pw"}"#)
    );
    let e = auth.request(&steps[1], &run).unwrap_err();
    assert!(
        e.contains("no session") && e.contains("no earlier step"),
        "{e}"
    );
}

/// Deleting a tool thumbs wrote removes its file, and the adapter still
/// loads without it.  A tool built into the node stays.
#[tokio::test]
async fn a_tool_thumbs_made_deletes_and_its_adapter_still_loads() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("tools")).unwrap();
    std::fs::write(
        d.path().join("adapter.lua"),
        r#"return {name = "club", hosts = {"app.example.com"}, base_url = "https://app.example.com",
                   tools = {next = {description = "next game"}, roster = {description = "who plays"}}}"#,
    )
    .unwrap();
    std::fs::write(d.path().join("tools/next.lua"), "return 1").unwrap();
    std::fs::write(d.path().join("tools/roster.lua"), "return 2").unwrap();
    let vault = || Arc::new(MemVault::default());
    let a = Adapter::load(d.path(), net(), vault()).await.unwrap();
    let all = tools(Adapters::new([a]));
    let next = all.iter().find(|t| t.spec().name == "club_next").unwrap();
    next.forget().unwrap();
    assert!(!d.path().join("tools/next.lua").exists());

    let a = Adapter::load(d.path(), net(), vault()).await.unwrap();
    let names: Vec<String> = tools(Adapters::new([a]))
        .iter()
        .map(|t| t.spec().name)
        .collect();
    assert!(names.contains(&"club_roster".to_string()), "{names:?}");
    assert!(!names.contains(&"club_next".to_string()), "{names:?}");

    let own = all
        .iter()
        .find(|t| !t.spec().name.starts_with("club_"))
        .unwrap();
    assert!(own.forget().is_err(), "{} deleted itself", own.spec().name);
}

#[tokio::test]
async fn a_query_name_no_model_takes_gets_a_name_it_does() {
    let d = tempfile::tempdir().unwrap();
    let src = "return {name = 'g', hosts = {'api.example.com'}, base_url = 'https://api.example.com', \
               operations = {list = {path = '/x', query = {'$.xgafv', 'group_by[]', 'page'}}}}";
    std::fs::write(d.path().join("adapter.lua"), src).unwrap();
    let net = Arc::new(FakeNet::new(vec![fixture(
        "https://api.example.com/x?$.xgafv=2&group_by[]=day",
        json!({"ok": true}),
    )]));
    let a = Adapter::load(d.path(), net, Arc::new(MemVault::default()))
        .await
        .unwrap();
    let op = &a.spec.operations["list"];
    let names: Vec<String> = a.operation_schema(op)["properties"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(names, ["_.xgafv", "group_by__", "page"]);
    let all = tools(Adapters::new([a]));
    let r = find(&all, "g_list")
        .call(
            cx(Arc::new(Rec::default())),
            json!({"_.xgafv": "2", "group_by__": "day"}),
        )
        .await;
    assert!(r.ok, "{}", r.content);
    let v: Json = serde_json::from_str(&r.content).unwrap();
    assert_eq!(v["body"], json!({"ok": true}));
}
