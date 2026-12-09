//! A site with a published API, end to end on a fake GitHub: map its
//! description into operations, sign in with a device code, write a tool
//! over the operations in Lua, and call it, with the token never shown.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Host, Tool, ToolCx, ToolResult};
use thumbs_proto::{EventKind, Seq, SessionId, SessionInfo, ToolSource, ToolSpec};
use thumbs_script::auth::{MemVault, Vault};
use thumbs_script::capture::Store;
use thumbs_script::connect::{HttpRequest, HttpResponse, Net};
use thumbs_script::learn::{Learn, tools};
use thumbs_script::tool::Adapters;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "gho_s3cret-t0ken-value";
const SPEC: &str = "https://example.com/openapi.json";

#[derive(Default)]
struct Rec {
    events: Mutex<Vec<String>>,
    put: Mutex<Vec<String>>,
    spawned: Mutex<Vec<Option<Json>>>,
    sessions: Mutex<Vec<SessionInfo>>,
}

#[async_trait]
impl Host for Rec {
    async fn invoke(&self, _: &ToolCx, name: &str, _: Json) -> ToolResult {
        ToolResult::err(format!("no {name}"))
    }
    fn emit(&self, session: &SessionId, _: Option<Seq>, kind: EventKind) -> Seq {
        self.events.lock().unwrap().push(format!(
            "{session} {}",
            serde_json::to_string(&kind).unwrap()
        ));
        0
    }
    async fn spawn_agent(
        &self,
        _: &SessionId,
        name: &str,
        _: &str,
        config: Option<Json>,
    ) -> anyhow::Result<SessionId> {
        self.spawned.lock().unwrap().push(config);
        Ok(format!("main.{name}"))
    }
    async fn send(&self, _: &SessionId, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn sessions(&self) -> Vec<SessionInfo> {
        self.sessions.lock().unwrap().clone()
    }
    fn tools(&self) -> Vec<ToolSpec> {
        vec![]
    }
    async fn put_tool(&self, spec: ToolSpec, _: ToolSource) -> anyhow::Result<u32> {
        self.put.lock().unwrap().push(spec.name);
        Ok(1)
    }
    fn trace_dir(&self) -> PathBuf {
        "/tmp".into()
    }
}

fn spec_doc() -> Json {
    json!({
        "openapi": "3.0.3",
        "info": {"title": "GitHub v3 REST API"},
        "servers": [{"url": "https://api.github.com"}],
        "paths": {
            "/user/repos": {"get": {"operationId": "repos/list-for-authenticated-user",
                "summary": "List repositories for the authenticated user",
                "parameters": [{"name": "per_page", "in": "query"}]}},
            "/repos/{owner}/{repo}/pulls": {"get": {"operationId": "pulls/list",
                "summary": "List pull requests",
                "parameters": [{"name": "owner", "in": "path"}, {"name": "repo", "in": "path"},
                               {"name": "state", "in": "query"}]}},
            "/repos/{owner}/{repo}/issues": {"get": {"operationId": "issues/list-for-repo",
                "summary": "List repository issues"}},
            "/zen": {"get": {"operationId": "meta/get-zen", "summary": "Get the Zen of GitHub"}}
        }
    })
}

/// GitHub as far as the test goes: the description, the device flow, and
/// two calls that need the token.
#[derive(Default)]
struct FakeGitHub {
    polls: Mutex<u32>,
    sent: Mutex<Vec<HttpRequest>>,
}

fn ok(body: Json) -> HttpResponse {
    HttpResponse {
        status: 200,
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: body.to_string(),
    }
}

#[async_trait]
impl Net for FakeGitHub {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        self.sent.lock().unwrap().push(req.clone());
        let authed = req
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && *v == format!("Bearer {TOKEN}"));
        Ok(match (req.method.as_str(), req.url.as_str()) {
            ("GET", SPEC) => ok(spec_doc()),
            ("POST", "https://github.com/login/device/code") => ok(json!({
                "device_code": "dev-123", "user_code": "WDJB-MJHT",
                "verification_uri": "https://github.com/login/device",
                "interval": 1, "expires_in": 900
            })),
            ("POST", "https://github.com/login/oauth/access_token") => {
                let mut n = self.polls.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    ok(json!({"error": "authorization_pending"}))
                } else {
                    ok(json!({"access_token": TOKEN, "token_type": "bearer"}))
                }
            }
            ("GET", "https://api.github.com/zen") => ok(json!("Keep it logically awesome.")),
            (_, _) if !authed => HttpResponse {
                status: 401,
                headers: vec![],
                body: json!({"message": "Requires authentication"}).to_string(),
            },
            ("GET", "https://api.github.com/user/repos?per_page=100") => ok(json!([
                {"name": "lantern", "owner": {"login": "lloyd"}},
                {"name": "sassy", "owner": {"login": "lloyd"}}
            ])),
            ("GET", "https://api.github.com/repos/lloyd/lantern/pulls?state=open") => {
                ok(json!([{"title": "Faster tables", "number": 7}]))
            }
            ("GET", "https://api.github.com/repos/lloyd/sassy/pulls?state=open") => {
                ok(json!([{"title": "Lint the TL;DR", "number": 3}]))
            }
            (m, u) => return Err(format!("no fake for {m} {u}")),
        })
    }
}

fn cx(host: Arc<Rec>) -> ToolCx {
    ToolCx {
        session: "main".into(),
        cwd: "/tmp".into(),
        call_seq: 1,
        host,
        cancel: CancellationToken::new(),
    }
}

async fn call(all: &[Arc<dyn Tool>], host: &Arc<Rec>, name: &str, input: Json) -> ToolResult {
    let t = all
        .iter()
        .find(|t| t.spec().name == name)
        .unwrap_or_else(|| panic!("no tool {name}"));
    t.call(cx(host.clone()), input).await
}

const OPEN_PULLS: &str = r##"
local repos = ops.repos_list_for_authenticated_user{per_page = 100}.body
local fns = {}
for i, r in ipairs(repos) do
  fns[i] = function()
    return ops.pulls_list{owner = r.owner.login, repo = r.name, state = "open"}.body
  end
end
local out = {}
for i, pulls in ipairs(parallel(fns)) do
  for _, p in ipairs(pulls) do out[#out + 1] = repos[i].name .. "#" .. p.number .. " " .. p.title end
end
return out
"##;

#[tokio::test]
async fn map_sign_in_write_a_tool_and_use_it() {
    let dir = tempfile::tempdir().unwrap();
    let net = Arc::new(FakeGitHub::default());
    let adapters = Adapters::default();
    let learn = Learn {
        adapters: adapters.clone(),
        dir: dir.path().join("adapters"),
        captures: Arc::new(Store::new(dir.path().join("captures"))),
        vault: Arc::new(MemVault::default()),
        net: net.clone(),
        sign_in: [(
            "api.github.com".to_string(),
            r#"{device = {code_url = "https://github.com/login/device/code", token_url = "https://github.com/login/oauth/access_token", client_id = "Iv1.demo", scope = "repo"}}"#.to_string(),
        )]
        .into(),
        research: None,
        ask: None,
    };
    let all = tools(Arc::new(learn));
    let host = Arc::new(Rec::default());

    // The demo's prompt and start list name tools that exist.
    let prompt = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../demo/connect.txt"),
    )
    .unwrap();
    for name in [
        "adapter_map",
        "adapter_ops",
        "adapter_test",
        "tool_save",
        "sign_in",
    ] {
        assert!(all.iter().any(|t| t.spec().name == name), "no tool {name}");
        assert!(prompt.contains(name), "the prompt never says {name}");
    }

    let r = call(
        &all,
        &host,
        "adapter_map",
        json!({"name": "github", "spec_url": SPEC}),
    )
    .await;
    assert!(r.ok, "{}", r.content);
    assert!(r.content.contains("4 operations"), "{}", r.content);
    assert!(
        host.put
            .lock()
            .unwrap()
            .contains(&"github_pulls_list".to_string())
    );

    let r = call(
        &all,
        &host,
        "adapter_ops",
        json!({"adapter": "github", "query": "open pull requests"}),
    )
    .await;
    assert!(
        r.content
            .starts_with("pulls_list: GET /repos/{owner}/{repo}/pulls ?state"),
        "{}",
        r.content
    );

    // Public data works signed out; the rest says to sign in.
    let r = call(
        &all,
        &host,
        "adapter_test",
        json!({"adapter": "github", "tool": "meta_get_zen", "live": true}),
    )
    .await;
    assert!(
        r.ok && r.content.contains("logically awesome"),
        "{}",
        r.content
    );

    let r = call(&all, &host, "sign_in", json!({"connection": "github"})).await;
    assert!(r.ok, "{}", r.content);
    let events = host.events.lock().unwrap().join("\n");
    assert!(
        events.contains("Sign in at https://github.com/login/device with code WDJB-MJHT"),
        "{events}"
    );

    let r = call(
        &all,
        &host,
        "adapter_test",
        json!({"adapter": "github", "source": OPEN_PULLS, "live": true}),
    )
    .await;
    assert!(r.ok, "{}", r.content);
    assert!(
        r.content.contains("lantern#7 Faster tables")
            && r.content.contains("sassy#3 Lint the TL;DR"),
        "{}",
        r.content
    );

    let r = call(
        &all,
        &host,
        "tool_save",
        json!({
            "adapter": "github", "name": "open_pulls",
            "description": "Open pull requests across all of the user's repositories",
            "source": OPEN_PULLS
        }),
    )
    .await;
    assert!(r.ok, "{}", r.content);
    assert!(
        host.put
            .lock()
            .unwrap()
            .contains(&"github_open_pulls".to_string())
    );

    // Mapping again keeps the tool saved on top, and it still runs.
    let r = call(
        &all,
        &host,
        "adapter_map",
        json!({"name": "github", "spec_url": SPEC}),
    )
    .await;
    assert!(r.content.contains("github_open_pulls"), "{}", r.content);
    let mut script = thumbs_script::tool::tools(adapters.clone());
    script.retain(|t| t.spec().name == "github_open_pulls");
    let r = script[0].call(cx(host.clone()), json!({})).await;
    assert!(r.ok && r.content.contains("lantern#7"), "{}", r.content);

    let shown = format!(
        "{}\n{}",
        host.events.lock().unwrap().join("\n"),
        std::fs::read_to_string(dir.path().join("adapters/github/adapter.lua")).unwrap()
    );
    assert!(!shown.contains(TOKEN), "the token leaked:\n{shown}");
    for line in [
        "Building a connector for github",
        "Looking through github for open pull requests",
        "Trying a new tool on github",
        "It works: 3 calls to github",
        "Signed in to",
        "Saved github_open_pulls",
    ] {
        assert!(shown.contains(line), "no status {line:?}:\n{shown}");
    }
    assert!(
        net.sent
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.url.ends_with("/user/repos?per_page=100"))
    );
}

/// GitHub's real description, when THUMBS_GITHUB_SPEC names a copy of it.
#[test]
fn githubs_real_description_maps() {
    let Some(path) = std::env::var_os("THUMBS_GITHUB_SPEC") else {
        return;
    };
    let doc: Json = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let ops = thumbs_script::openapi::operations(&doc, "github".len());
    let lua = thumbs_script::openapi::manifest(
        "github",
        "GitHub",
        "https://api.github.com",
        &["api.github.com".into()],
        &ops,
        None,
    );
    eprintln!("{} operations, {} bytes of manifest", ops.len(), lua.len());
    assert!(ops.len() > 800);
    assert!(ops.iter().any(|o| o.name == "pulls_list"));
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("adapter.lua"), &lua).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let started = std::time::Instant::now();
    let a = rt
        .block_on(thumbs_script::adapter::Adapter::load(
            dir.path(),
            Arc::new(FakeGitHub::default()),
            Arc::new(MemVault::default()),
        ))
        .unwrap();
    eprintln!(
        "Lantern loaded {} operations in {:?}",
        a.spec.operations.len(),
        started.elapsed()
    );
    assert_eq!(a.spec.operations.len(), ops.len());
}

/// The real GitHub, signed out, when THUMBS_LIVE_GITHUB names a public
/// owner/repo: map the published description, write a tool over three
/// operations, save it, and call the saved tool.
#[tokio::test]
async fn live_github_maps_and_a_saved_tool_runs() {
    let Ok(repo) = std::env::var("THUMBS_LIVE_GITHUB") else {
        return;
    };
    let (owner, name) = repo.split_once('/').expect("owner/repo");
    let dir = tempfile::tempdir().unwrap();
    let adapters = Adapters::default();
    let learn = Learn {
        adapters: adapters.clone(),
        dir: dir.path().join("adapters"),
        captures: Arc::new(Store::new(dir.path().join("captures"))),
        vault: Arc::new(MemVault::default()),
        net: Arc::new(thumbs_script::net::RealNet::new().unwrap()),
        sign_in: Default::default(),
        research: None,
        ask: None,
    };
    let all = tools(Arc::new(learn));
    let host = Arc::new(Rec::default());
    let real = "https://raw.githubusercontent.com/github/rest-api-description/main/descriptions/api.github.com/api.github.com.json";
    let r = call(
        &all,
        &host,
        "adapter_map",
        json!({"name": "github", "spec_url": real}),
    )
    .await;
    assert!(r.ok, "{}", r.content);
    eprintln!("{}", r.content.lines().next().unwrap_or(""));
    let r = call(
        &all,
        &host,
        "adapter_ops",
        json!({"adapter": "github", "query": "list commits"}),
    )
    .await;
    eprintln!(
        "{}",
        r.content.lines().take(3).collect::<Vec<_>>().join("\n")
    );
    let src = r#"
local o, r = args.owner, args.repo
local got = parallel({
  function() return ops.repos_list_commits{owner = o, repo = r, per_page = 5}.body end,
  function() return ops.pulls_list{owner = o, repo = r, state = "open"}.body end,
  function() return ops.issues_list_for_repo{owner = o, repo = r, state = "open"}.body end,
})
local commits = {}
for _, c in ipairs(got[1]) do
  commits[#commits + 1] = c.sha:sub(1, 7) .. " " .. (c.commit.message:match("[^\n]*"))
end
return {recent_commits = commits, open_pulls = #got[2], open_issues = #got[3]}
"#;
    let r = call(
        &all,
        &host,
        "adapter_test",
        json!({"adapter": "github", "source": src, "live": true, "args": {"owner": owner, "repo": name}}),
    )
    .await;
    assert!(r.ok, "{}", r.content);
    let r = call(
        &all,
        &host,
        "tool_save",
        json!({"adapter": "github", "name": "repo_pulse",
               "description": "A repository's last five commits and how many pull requests and issues are open",
               "input": {"type": "object", "properties": {"owner": {"type": "string"}, "repo": {"type": "string"}}, "required": ["owner", "repo"]},
               "source": src}),
    )
    .await;
    assert!(r.ok, "{}", r.content);
    let mut saved = thumbs_script::tool::tools(adapters.clone());
    saved.retain(|t| t.spec().name == "github_repo_pulse");
    let r = saved[0]
        .call(cx(host.clone()), json!({"owner": owner, "repo": name}))
        .await;
    assert!(
        r.ok && r.content.contains("recent_commits"),
        "{}",
        r.content
    );
    eprintln!("github_repo_pulse {repo}:\n{}", r.content);
    let events = host.events.lock().unwrap();
    for e in events.iter().filter(|e| e.contains("\"status\"")) {
        eprintln!("{e}");
    }
}

#[tokio::test]
async fn a_token_already_in_the_vault_signs_in_without_the_device_flow() {
    let dir = tempfile::tempdir().unwrap();
    let net = Arc::new(FakeGitHub::default());
    let vault = Arc::new(MemVault::default());
    // What `security add-generic-password -s thumbs:github -a token` gives the keychain.
    vault.set("github", "token", TOKEN).unwrap();
    let learn = Learn {
        adapters: Adapters::default(),
        dir: dir.path().join("adapters"),
        captures: Arc::new(Store::new(dir.path().join("captures"))),
        vault,
        net: net.clone(),
        sign_in: [(
            "api.github.com".to_string(),
            r#"{send = {header = "Authorization", prefix = "Bearer "}}"#.to_string(),
        )]
        .into(),
        research: None,
        ask: None,
    };
    let all = tools(Arc::new(learn));
    let host = Arc::new(Rec::default());
    let r = call(
        &all,
        &host,
        "adapter_map",
        json!({"name": "github", "spec_url": SPEC}),
    )
    .await;
    assert!(r.ok, "{}", r.content);
    let r = call(
        &all,
        &host,
        "adapter_test",
        json!({"adapter": "github", "source": OPEN_PULLS, "live": true}),
    )
    .await;
    assert!(r.ok && r.content.contains("lantern#7"), "{}", r.content);
    assert!(
        !net.sent
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.url.contains("login/device")),
        "it ran the device flow"
    );
    let shown = host.events.lock().unwrap().join("\n");
    assert!(!shown.contains(TOKEN), "the token leaked:\n{shown}");
}

#[tokio::test]
async fn sign_in_asks_for_a_token_made_by_hand_where_there_is_no_device_flow() {
    let dir = tempfile::tempdir().unwrap();
    let net = Arc::new(FakeGitHub::default());
    let vault = Arc::new(MemVault::default());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let learn = Learn {
        adapters: Adapters::default(),
        dir: dir.path().join("adapters"),
        captures: Arc::new(Store::new(dir.path().join("captures"))),
        vault: vault.clone(),
        net: net.clone(),
        sign_in: [(
            "api.github.com".to_string(),
            r#"{page = "https://github.com/settings/personal-access-tokens/new"}"#.to_string(),
        )]
        .into(),
        research: None,
        ask: Some(Arc::new(move |prompt: &str, hidden: bool| {
            seen.lock().unwrap().push((prompt.to_string(), hidden));
            Some(format!(" {TOKEN}\n"))
        })),
    };
    let all = tools(Arc::new(learn));
    let host = Arc::new(Rec::default());
    let r = call(
        &all,
        &host,
        "adapter_map",
        json!({"name": "github", "spec_url": SPEC}),
    )
    .await;
    assert!(r.ok, "{}", r.content);
    let r = call(&all, &host, "sign_in", json!({"connection": "github"})).await;
    assert!(r.ok, "{}", r.content);
    assert!(!r.content.contains(TOKEN));
    assert_eq!(vault.get("github", "token").as_deref(), Some(TOKEN));
    let (prompt, hidden) = asked.lock().unwrap()[0].clone();
    assert!(
        hidden && prompt.contains("personal-access-tokens"),
        "{prompt}"
    );
    let r = call(
        &all,
        &host,
        "adapter_test",
        json!({"adapter": "github", "source": OPEN_PULLS, "live": true}),
    )
    .await;
    assert!(r.ok && r.content.contains("lantern#7"), "{}", r.content);
    let shown = host.events.lock().unwrap().join("\n");
    assert!(!shown.contains(TOKEN), "the token leaked:\n{shown}");
    assert!(shown.contains("Signed in to github"), "{shown}");
}

/// The public directory, a Swagger 2.0 description it lists, and a site
/// that serves its own OpenAPI description at the usual path.
struct FakeSites;

#[async_trait]
impl Net for FakeSites {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        let not_found = HttpResponse {
            status: 404,
            headers: vec![],
            body: "{}".into(),
        };
        Ok(match req.url.as_str() {
            "https://api.apis.guru/v2/pets.example.json" => ok(json!({"apis": {
                "pets.example:legacy": {"swaggerUrl": "https://wrong.example/x.json"},
                "pets.example": {"info": {"title": "Pet Store API"},
                                 "swaggerUrl": "https://api.apis.guru/v2/specs/pets.example/1/swagger.json"}
            }})),
            "https://api.apis.guru/v2/specs/pets.example/1/swagger.json" => ok(json!({
                "swagger": "2.0", "host": "api.pets.example", "basePath": "/v1/", "schemes": ["https"],
                "paths": {"/pets": {"get": {"operationId": "listPets", "summary": "List pets"}}}
            })),
            "https://api.notes.example/openapi.json" => ok(json!({
                "openapi": "3.0.0", "servers": [{"url": "https://api.notes.example"}],
                "paths": {"/notes": {"get": {"summary": "List notes"}},
                          "/notes/{id}": {"get": {"summary": "Get a note"}}}
            })),
            _ => not_found,
        })
    }
}

#[tokio::test]
async fn a_site_name_finds_its_published_description() {
    let dir = tempfile::tempdir().unwrap();
    let learn = Learn {
        adapters: Adapters::default(),
        dir: dir.path().join("adapters"),
        captures: Arc::new(Store::new(dir.path().join("captures"))),
        vault: Arc::new(MemVault::default()),
        net: Arc::new(FakeSites),
        sign_in: Default::default(),
        research: None,
        ask: None,
    };
    let all = tools(Arc::new(learn));
    let host = Arc::new(Rec::default());

    let r = call(
        &all,
        &host,
        "adapter_map",
        json!({"name": "pets", "site": "https://www.Pets.example/about"}),
    )
    .await;
    assert!(r.ok && r.content.contains("1 operations"), "{}", r.content);
    let manifest = std::fs::read_to_string(dir.path().join("adapters/pets/adapter.lua")).unwrap();
    assert!(
        manifest.contains("base_url = \"https://api.pets.example/v1\""),
        "{manifest}"
    );

    let r = call(
        &all,
        &host,
        "adapter_map",
        json!({"name": "notes", "site": "notes.example"}),
    )
    .await;
    assert!(r.ok && r.content.contains("2 operations"), "{}", r.content);

    let r = call(
        &all,
        &host,
        "adapter_map",
        json!({"name": "shop", "site": "shop.example"}),
    )
    .await;
    assert!(
        !r.ok && r.content.contains("adapter_research"),
        "{}",
        r.content
    );

    let events = host.events.lock().unwrap().join("\n");
    for line in [
        "Looking for pets.example's published API",
        "Found the Pet Store API in the public API directory",
        "Found notes.example's API description at api.notes.example/openapi.json",
    ] {
        assert!(events.contains(line), "no status {line:?}:\n{events}");
    }
}

/// `THUMBS_LIVE_SITES=stripe.com,spotify.com` maps each from its name alone.
#[tokio::test]
async fn live_sites_map_from_their_names() {
    let Ok(sites) = std::env::var("THUMBS_LIVE_SITES") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let learn = Learn {
        adapters: Adapters::default(),
        dir: dir.path().join("adapters"),
        captures: Arc::new(Store::new(dir.path().join("captures"))),
        vault: Arc::new(MemVault::default()),
        net: Arc::new(thumbs_script::net::RealNet::new().unwrap()),
        sign_in: Default::default(),
        research: None,
        ask: None,
    };
    let all = tools(Arc::new(learn));
    let host = Arc::new(Rec::default());
    for site in sites.split(',') {
        let name: String = site
            .split('.')
            .next()
            .unwrap()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let r = call(
            &all,
            &host,
            "adapter_map",
            json!({"name": name, "site": site}),
        )
        .await;
        let base = std::fs::read_to_string(dir.path().join(format!("adapters/{name}/adapter.lua")))
            .ok()
            .and_then(|m| {
                m.lines()
                    .find(|l| l.contains("base_url"))
                    .map(str::to_string)
            })
            .unwrap_or_default();
        eprintln!(
            "{site}: ok={} {} | {}",
            r.ok,
            r.content.lines().next().unwrap_or(""),
            base.trim()
        );
    }
}

#[tokio::test]
async fn a_researcher_runs_on_its_model_asks_for_a_key_outside_the_chat_and_shows_its_progress() {
    let dir = tempfile::tempdir().unwrap();
    let vault = Arc::new(MemVault::default());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let learn = Learn {
        adapters: Adapters::default(),
        dir: dir.path().join("adapters"),
        captures: Arc::new(Store::new(dir.path().join("captures"))),
        vault: vault.clone(),
        net: Arc::new(FakeSites),
        sign_in: Default::default(),
        research: Some(json!({"model": "big", "server_tools": ["web_search", "web_fetch"]})),
        ask: Some(Arc::new(move |prompt: &str, hidden: bool| {
            seen.lock().unwrap().push((prompt.to_string(), hidden));
            Some(format!("{TOKEN}\n"))
        })),
    };
    let all = tools(Arc::new(learn));
    let host = Arc::new(Rec::default());
    let r = call(
        &all,
        &host,
        "adapter_research",
        json!({"site": "teamworks.com", "name": "teamworks", "goal": "next game"}),
    )
    .await;
    assert!(r.ok, "{}", r.content);
    let config = host.spawned.lock().unwrap()[0].clone().unwrap();
    assert_eq!(config["model"]["model"], "big");
    let start: Vec<&str> = config["tools"]["start"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(start.contains(&"credential_ask") && start.contains(&"adapter_write"));
    // Asked again while that researcher works, it doesn't start a second.
    host.sessions.lock().unwrap().push(SessionInfo {
        id: "main.research_teamworks".into(),
        cwd: String::new(),
        model: "big".into(),
        state: thumbs_proto::SessionState::Working,
        parent: Some("main".into()),
        name: None,
        created_at: String::new(),
        last_seq: 0,
        work: Default::default(),
    });
    let again = call(
        &all,
        &host,
        "adapter_research",
        json!({"site": "teamworks.com", "name": "teamworks", "goal": "wait"}),
    )
    .await;
    assert!(
        again.content.contains("already working"),
        "{}",
        again.content
    );
    assert_eq!(host.spawned.lock().unwrap().len(), 1);

    // The researcher's own calls run in its session; their lines show in main.
    let child = |host: Arc<Rec>| ToolCx {
        session: "main.research_teamworks".into(),
        ..cx(host)
    };
    let note = all.iter().find(|t| t.spec().name == "note").unwrap();
    let r = note
        .call(
            child(host.clone()),
            json!({"text": "No public API; reading a client"}),
        )
        .await;
    assert!(r.ok);
    let ask = all
        .iter()
        .find(|t| t.spec().name == "credential_ask")
        .unwrap();
    let r = ask
        .call(
            child(host.clone()),
            json!({"connection": "teamworks", "name": "token", "why": "Settings, API tokens"}),
        )
        .await;
    assert!(r.ok, "{}", r.content);
    assert_eq!(vault.get("teamworks", "token").as_deref(), Some(TOKEN));
    assert!(asked.lock().unwrap()[0].1, "a token is typed hidden");
    let shown = host.events.lock().unwrap().join("\n");
    assert!(!shown.contains(TOKEN) && !r.content.contains(TOKEN));
    assert!(
        shown.contains("main {") && shown.contains("No public API; reading a client"),
        "{shown}"
    );
    // Held already, it isn't asked for again, unless signing in failed.
    let r = ask
        .call(
            child(host.clone()),
            json!({"connection": "teamworks", "name": "token", "why": "Settings, API tokens"}),
        )
        .await;
    assert!(r.ok && r.content.contains("already holds"), "{}", r.content);
    assert_eq!(asked.lock().unwrap().len(), 1, "not asked twice");
    let r = ask
        .call(
            child(host.clone()),
            json!({"connection": "teamworks", "name": "token", "why": "x", "again": true}),
        )
        .await;
    assert!(r.ok, "{}", r.content);
    assert_eq!(asked.lock().unwrap().len(), 2, "asked again on request");
    let r = ask
        .call(
            child(host.clone()),
            json!({"connection": "teamworks", "name": "password", "why": "x"}),
        )
        .await;
    assert!(!r.ok, "only token or cred:<field> names a secret");

    // The account's name kept as cred:email answers an ask for cred:username.
    vault
        .set("teamworks", "cred:email", "sam@example.com")
        .unwrap();
    let before = asked.lock().unwrap().len();
    let r = ask
        .call(
            child(host.clone()),
            json!({"connection": "teamworks", "name": "cred:username", "why": "x"}),
        )
        .await;
    assert!(
        r.ok && r.content.contains("{{cred:email}}"),
        "{}",
        r.content
    );
    assert_eq!(asked.lock().unwrap().len(), before, "not asked");
}

/// GitHub's code search and two pages, for the researcher's own tools.
#[derive(Default)]
struct FakeWeb {
    sent: Mutex<Vec<HttpRequest>>,
}

#[async_trait]
impl Net for FakeWeb {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        self.sent.lock().unwrap().push(req.clone());
        let page = |ct: &str, body: &str| HttpResponse {
            status: 200,
            headers: vec![("Content-Type".into(), ct.into())],
            body: body.into(),
        };
        Ok(
            if req.url.starts_with("https://api.github.com/search/code?") {
                page(
                "application/json",
                &json!({"total_count": 3, "items": [{
                    "path": "teamworks/client.py",
                    "repository": {"full_name": "someone/teamworks-unofficial"},
                    "html_url": "https://github.com/someone/teamworks-unofficial/blob/abc123/teamworks/client.py",
                    "text_matches": [{"fragment": "BASE = \"https://app.teamworks.example/api\"\n  def login(self, email,"}]
                }]})
                .to_string(),
            )
            } else if req.url == "https://docs.example/start" {
                page(
                    "text/html; charset=utf-8",
                    "<html><head><style>p{color:red}</style><script>var k = 1;</script></head>\
                 <body><h1>Getting  started</h1><p>POST /api/login with email.</p></body></html>",
                )
            } else {
                HttpResponse {
                    status: 404,
                    headers: vec![],
                    body: String::new(),
                }
            },
        )
    }
}

#[tokio::test]
async fn the_researcher_searches_github_code_signed_in_and_reads_pages_as_text() {
    let dir = tempfile::tempdir().unwrap();
    let net = Arc::new(FakeWeb::default());
    let vault = Arc::new(MemVault::default());
    let learn = Learn {
        adapters: Adapters::default(),
        dir: dir.path().join("adapters"),
        captures: Arc::new(Store::new(dir.path().join("captures"))),
        vault: vault.clone(),
        net: net.clone(),
        sign_in: Default::default(),
        research: None,
        ask: None,
    };
    let all = tools(Arc::new(learn));
    let host = Arc::new(Rec::default());
    let q = json!({"query": "app.teamworks.example/api"});

    let r = call(&all, &host, "github_search", q.clone()).await;
    assert!(
        !r.ok && r.content.contains("credential_ask"),
        "{}",
        r.content
    );

    vault.set("github", "token", TOKEN).unwrap();
    let r = call(&all, &host, "github_search", q).await;
    assert!(r.ok, "{}", r.content);
    assert!(
        r.content
            .contains("someone/teamworks-unofficial  teamworks/client.py")
    );
    assert!(r.content.contains(
        "raw: https://raw.githubusercontent.com/someone/teamworks-unofficial/abc123/teamworks/client.py"
    ));
    assert!(r.content.contains("def login(self, email,"));
    let sent = net.sent.lock().unwrap().last().cloned().unwrap();
    assert!(
        sent.url.contains("q=app.teamworks.example%2Fapi"),
        "{}",
        sent.url
    );
    assert!(
        sent.headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v.ends_with(TOKEN))
    );
    let shown = host.events.lock().unwrap().join("\n");
    assert!(!shown.contains(TOKEN) && !r.content.contains(TOKEN));

    let r = call(
        &all,
        &host,
        "fetch",
        json!({"url": "https://docs.example/start"}),
    )
    .await;
    assert_eq!(r.content, "Getting started POST /api/login with email.");
    let sent = net.sent.lock().unwrap().last().cloned().unwrap();
    assert!(
        !sent
            .headers
            .iter()
            .any(|(k, _)| k == "Authorization" || k == "Cookie")
    );
    let r = call(
        &all,
        &host,
        "fetch",
        json!({"url": "http://docs.example/start"}),
    )
    .await;
    assert!(!r.ok, "plain http off loopback is refused");
}

/// A web app with no published API: its page loads a webpack bundle whose
/// code names an OAuth client and a token exchange, and a chunk that calls
/// the schedule.  Signing in takes a password check, an authorize
/// redirect with PKCE, a token call and an exchange.
#[derive(Default)]
struct FakeApp {
    challenge: Mutex<String>,
    sent: Mutex<Vec<HttpRequest>>,
}

const APP_PASSWORD: &str = "hunter2 & co";

#[async_trait]
impl Net for FakeApp {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        self.sent.lock().unwrap().push(req.clone());
        let reply = |status: u16, headers: Vec<(String, String)>, body: String| {
            Ok(HttpResponse {
                status,
                headers,
                body,
            })
        };
        let header = |n: &str| {
            req.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(n))
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        let u = reqwest::Url::parse(&req.url).unwrap();
        let q = |k: &str| {
            u.query_pairs()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        };
        let form = |k: &str| {
            reqwest::Url::parse(&format!(
                "https://x.invalid/?{}",
                req.body.clone().unwrap_or_default()
            ))
            .unwrap()
            .query_pairs()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default()
        };
        match (u.host_str().unwrap(), u.path()) {
            ("app.club.example", "/") => reply(
                200,
                vec![],
                r#"<html><script defer src="/static/js/index.1a.js"></script></html>"#.into(),
            ),
            ("app.club.example", "/static/js/index.1a.js") => reply(
                200,
                vec![],
                r#"(()=>{r.u=e=>"static/js/async/"+(({7:"Schedule",9:"lib-react"})[e]||e)+"."+({7:"aa",9:"bb"})[e]+".js"})(),r.p="/";
const CB="https://app.club.example/login/callback";
const auth=new Auth({issuer:"https://id.club.example/oauth2",clientId:"club4web",redirectUri:CB,scopes:["openid","games:read"]});
function swap(t){return fetch(`${API}/auth/exchange`,{method:"POST",headers:{Authorization:`Bearer ${t}`}})}
function authn(e){return post(issuerOrigin+"/api/v1/authn",{username:e.u,password:e.p})}"#
                    .into(),
            ),
            ("app.club.example", "/static/js/async/Schedule.aa.js") => reply(
                200,
                vec![],
                r#"const API="https://api.club.example";export const games=t=>get(`${API}/v2/me/games?from=${t}`);"#.into(),
            ),
            ("id.club.example", "/api/v1/authn") => {
                let b: Json = serde_json::from_str(req.body.as_deref().unwrap_or("")).unwrap();
                if b != json!({"username": "sam@club.example", "password": APP_PASSWORD}) {
                    return reply(401, vec![], "{}".into());
                }
                reply(200, vec![], json!({"status": "SUCCESS", "sessionToken": "st-1f"}).to_string())
            }
            ("id.club.example", "/oauth2/v1/authorize") => {
                if q("sessionToken") != "st-1f" || q("client_id") != "club4web" {
                    return reply(400, vec![], "{}".into());
                }
                *self.challenge.lock().unwrap() = q("code_challenge");
                reply(
                    302,
                    vec![(
                        "Location".into(),
                        format!("https://app.club.example/login/callback?code=c-77&state={}", q("state")),
                    )],
                    String::new(),
                )
            }
            ("id.club.example", "/oauth2/v1/token") => {
                if form("code") != "c-77" || form("code_verifier").len() < 43 || self.challenge.lock().unwrap().is_empty() {
                    return reply(400, vec![], "{}".into());
                }
                reply(200, vec![], json!({"access_token": "okta-at-5"}).to_string())
            }
            ("api.club.example", "/auth/exchange") => {
                if header("authorization") != "Bearer okta-at-5" {
                    return reply(401, vec![], "{}".into());
                }
                reply(200, vec![], json!({"access_token": "club-jwt-9"}).to_string())
            }
            ("api.club.example", "/v2/me/games") => {
                if header("authorization") != "Bearer club-jwt-9" {
                    return reply(401, vec![], "{}".into());
                }
                reply(
                    200,
                    vec![],
                    json!({"games": [{"opponent": "Real Salt Lake", "start": "2026-12-12T15:00:00Z"}]}).to_string(),
                )
            }
            _ => reply(404, vec![], String::new()),
        }
    }
}

const CLUB_MANIFEST: &str = r#"return {
  name = "club", description = "Games on the club app",
  hosts = {"id.club.example", "api.club.example"},
  base_url = "https://api.club.example",
  auth = {
    steps = {
      {url = "https://id.club.example/api/v1/authn",
       headers = {["Content-Type"] = "application/json"},
       body = '{"username": "{{cred:email}}", "password": "{{cred:password}}"}',
       take = {session = {json = "sessionToken"}}},
      {method = "GET",
       url = "https://id.club.example/oauth2/v1/authorize?client_id=club4web&response_type=code&scope=openid%20games%3Aread&redirect_uri=https%3A%2F%2Fapp.club.example%2Flogin%2Fcallback&state={{random:state}}&code_challenge={{pkce:challenge}}&code_challenge_method=S256&sessionToken={{session}}",
       take = {code = {query = "code"}}},
      {url = "https://id.club.example/oauth2/v1/token",
       headers = {["Content-Type"] = "application/x-www-form-urlencoded"},
       body = "grant_type=authorization_code&client_id=club4web&redirect_uri=https://app.club.example/login/callback&code={{code}}&code_verifier={{pkce:verifier}}",
       take = {okta = {json = "access_token"}}},
      {url = "https://api.club.example/auth/exchange",
       headers = {Authorization = "Bearer {{okta}}"}},
    },
    token = {json = "access_token"},
    send = {header = "Authorization", prefix = "Bearer "},
  },
  tools = {
    next_game = {description = "The next game on the user's schedule",
                 input = {type = "object", properties = {}}},
  },
}"#;

const NEXT_GAME: &str = r#"
local r = http.send{url = "https://api.club.example/v2/me/games?from=" .. now()}
local g = json.decode(r.body).games[1]
return {opponent = g.opponent, start = g.start}
"#;

#[tokio::test]
async fn an_app_with_no_api_is_read_from_its_code_signed_in_through_oauth_and_used() {
    let dir = tempfile::tempdir().unwrap();
    let net = Arc::new(FakeApp::default());
    let vault = Arc::new(MemVault::default());
    vault.set("club", "cred:email", "sam@club.example").unwrap();
    vault.set("club", "cred:password", APP_PASSWORD).unwrap();
    let adapters = Adapters::default();
    let learn = Learn {
        adapters: adapters.clone(),
        dir: dir.path().join("adapters"),
        captures: Arc::new(Store::new(dir.path().join("captures"))),
        vault: vault.clone(),
        net: net.clone(),
        sign_in: Default::default(),
        research: None,
        ask: None,
    };
    let all = tools(Arc::new(learn));
    let host = Arc::new(Rec::default());

    // The researcher reads the app's code: the sign-in, its OAuth client
    // and the schedule's endpoint, which is in a chunk loaded on demand.
    let r = call(
        &all,
        &host,
        "site_scan",
        json!({"url": "https://app.club.example/"}),
    )
    .await;
    assert!(r.ok, "{}", r.content);
    for want in [
        "Schedule.aa.js",
        "clientId: club4web",
        "issuer: https://id.club.example/oauth2",
        "redirectUri: https://app.club.example/login/callback",
        "scopes: openid games:read",
        "/auth/exchange",
        "Bearer ${t}",
        "/api/v1/authn",
        "/v2/me/games?from={t}",
    ] {
        assert!(r.content.contains(want), "no {want:?} in:\n{}", r.content);
    }
    let (app, lib) = (
        r.content.find("Schedule.aa.js").unwrap(),
        r.content.find("lib-react.bb.js").unwrap(),
    );
    assert!(app < lib, "the app's chunk is read before a library's");

    // It writes the sign-in as steps and a tool, and tests it live.
    let r = call(
        &all,
        &host,
        "adapter_write",
        json!({"name": "club", "manifest": CLUB_MANIFEST, "tools": {"next_game": NEXT_GAME}}),
    )
    .await;
    assert!(r.ok, "{}", r.content);
    let r = call(
        &all,
        &host,
        "adapter_test",
        json!({"adapter": "club", "tool": "next_game", "live": true}),
    )
    .await;
    assert!(
        r.ok && r.content.contains("Real Salt Lake"),
        "{}",
        r.content
    );
    assert_eq!(vault.get("club", "token").as_deref(), Some("club-jwt-9"));

    // Main calls the tool it made.
    let mut script = thumbs_script::tool::tools(adapters.clone());
    script.retain(|t| t.spec().name == "club_next_game");
    let r = script[0].call(cx(host.clone()), json!({})).await;
    assert!(
        r.ok && r.content.contains("Real Salt Lake"),
        "{}",
        r.content
    );

    let shown = format!("{}\n{}", host.events.lock().unwrap().join("\n"), r.content);
    for line in ["Signing in to id.club.example", "Signed in (4 steps)"] {
        assert!(shown.contains(line), "no status {line:?}:\n{shown}");
    }
    for secret in [APP_PASSWORD, "st-1f", "c-77", "okta-at-5", "club-jwt-9"] {
        assert!(!shown.contains(secret), "{secret} shown:\n{shown}");
    }
}

/// The node's test site, reached as a loopback host the way a node serves it.
struct Served(thumbs_script::testsite::Site);

const SERVED: &str = "http://127.0.0.1:9/site";

#[async_trait]
impl Net for Served {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        let path = req
            .url
            .strip_prefix(SERVED)
            .ok_or_else(|| format!("not the test site: {}", req.url))?;
        let mut r = req.clone();
        r.headers.push(("Host".into(), "127.0.0.1:9".into()));
        Ok(self.0.handle(&r, path))
    }
}

#[tokio::test]
async fn the_test_sites_hub_is_found_in_its_code_and_signed_in_through_its_identity_provider() {
    use thumbs_script::testsite::{EMAIL, HUB_CLIENT, PASSWORD};
    let dir = tempfile::tempdir().unwrap();
    let vault = Arc::new(MemVault::default());
    vault.set("hub", "cred:email", EMAIL).unwrap();
    vault.set("hub", "cred:password", PASSWORD).unwrap();
    let learn = Learn {
        adapters: Adapters::default(),
        dir: dir.path().join("adapters"),
        captures: Arc::new(Store::new(dir.path().join("captures"))),
        vault: vault.clone(),
        net: Arc::new(Served(Default::default())),
        sign_in: Default::default(),
        research: None,
        ask: None,
    };
    let all = tools(Arc::new(learn));
    let host = Arc::new(Rec::default());
    let r = call(
        &all,
        &host,
        "site_scan",
        json!({"url": format!("{SERVED}/hub/")}),
    )
    .await;
    assert!(r.ok, "{}", r.content);
    for want in [
        &format!("clientId: {HUB_CLIENT}") as &str,
        "issuer: http://127.0.0.1:9/site/id",
        "redirectUri: http://127.0.0.1:9/site/hub/login/callback",
        "/api/v1/authn",
        "/v1/authorize",
        "/v1/token",
        "/auth/exchange",
        "/v1/me/schedule?from={f}&to={t}",
    ] {
        assert!(r.content.contains(want), "no {want:?} in:\n{}", r.content);
    }
    let manifest = format!(
        r#"return {{
  name = "hub", hosts = {{"127.0.0.1:9"}},
  auth = {{
    steps = {{
      {{url = "{SERVED}/id/api/v1/authn", headers = {{["Content-Type"] = "application/json"}},
       body = '{{"username": "{{{{cred:email}}}}", "password": "{{{{cred:password}}}}"}}',
       take = {{session = {{json = "sessionToken"}}}}}},
      {{method = "GET",
       url = "{SERVED}/id/v1/authorize?client_id={HUB_CLIENT}&response_type=code&scope=openid&redirect_uri=http%3A%2F%2F127.0.0.1%3A9%2Fsite%2Fhub%2Flogin%2Fcallback&state={{{{random:state}}}}&code_challenge={{{{pkce:challenge}}}}&code_challenge_method=S256&sessionToken={{{{session}}}}",
       take = {{code = {{query = "code"}}}}}},
      {{url = "{SERVED}/id/v1/token", headers = {{["Content-Type"] = "application/x-www-form-urlencoded"}},
       body = "grant_type=authorization_code&client_id={HUB_CLIENT}&redirect_uri=http://127.0.0.1:9/site/hub/login/callback&code={{{{code}}}}&code_verifier={{{{pkce:verifier}}}}",
       take = {{id = {{json = "access_token"}}}}}},
      {{url = "{SERVED}/hub-api/auth/exchange", headers = {{Authorization = "Bearer {{{{id}}}}"}}}},
    }},
    token = {{json = "access_token"}},
  }},
  tools = {{next_events = {{description = "The next events", input = {{type = "object", properties = {{}}}}}}}},
}}"#
    );
    let src = format!(
        r#"local r = http.send{{url = "{SERVED}/hub-api/v1/me/schedule?from=2026-12-10&to=2026-12-31"}}
return json.decode(r.body).data.items[1]"#
    );
    let r = call(
        &all,
        &host,
        "adapter_write",
        json!({"name": "hub", "manifest": manifest, "tools": {"next_events": src}}),
    )
    .await;
    assert!(r.ok, "{}", r.content);
    let r = call(
        &all,
        &host,
        "adapter_test",
        json!({"adapter": "hub", "tool": "next_events", "live": true}),
    )
    .await;
    assert!(
        r.ok && r.content.contains("vs Real Salt Lake U17"),
        "{}",
        r.content
    );
    let shown = host.events.lock().unwrap().join("\n");
    assert!(shown.contains("Signed in (4 steps)"), "{shown}");
    assert!(!shown.contains(PASSWORD));
}
