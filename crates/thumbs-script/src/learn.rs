//! Building an adapter from a capture (rule 13): `adapter_learn` starts a
//! builder subagent with the capture's name, the goal and three tools.
//! `capture_read` shows it the cleaned traffic, `adapter_write` saves and
//! loads what it writes, and `adapter_test` runs a script on fixtures made
//! from the capture, or live.  Nothing here ever holds a secret's value: the
//! capture has placeholders, and the vault is read only by `Connect`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::{ToolSource, ToolSpec};

use crate::adapter::Adapter;
use crate::auth::{Auth, MemVault, Vault};
use crate::capture::{Exchange, Store};
use crate::connect::{Connect, HttpRequest, HttpResponse, MemKv, Net};
use crate::fake::{FakeNet, Fixture};
use crate::tool::{Adapters, adapter_tools, step};
use crate::{Budget, run};

/// What `capture_read` shows of one body.
const BODY: usize = 3000;
/// Exchanges per `capture_read` page.
const PAGE: usize = 25;
/// The most an adapter's files may hold, all told.
const MAX_FILES: usize = 256 * 1024;

/// Where learned adapters go and what they need to run.
pub struct Learn {
    pub adapters: Adapters,
    /// `~/.thumbs/adapters`, outside the tree (rule 19).
    pub dir: PathBuf,
    pub captures: Arc<Store>,
    pub vault: Arc<dyn Vault>,
    pub net: Arc<dyn Net>,
    /// How a mapped adapter signs in, by host: the Lua of its manifest's
    /// `auth` table, from the node's config.
    pub sign_in: BTreeMap<String, String>,
    /// The model a researcher runs on, merged over the session's: one that
    /// can search and read the web.  None keeps the session's.
    pub research: Option<Json>,
    /// How the harness asks the user for a secret; None where it can't.
    pub ask: Option<crate::research::Ask>,
}

impl Learn {
    /// The public web, for the harness's own reading (rule 34).
    pub(crate) fn web(&self) -> Arc<dyn Net> {
        Arc::new(crate::packed::Web(self.net.clone()))
    }

    pub(crate) async fn load(&self, dir: &std::path::Path) -> Result<Adapter, String> {
        Adapter::load_with(dir, self.net.clone(), self.vault.clone(), &self.sign_in).await
    }
}

pub fn tools(learn: Arc<Learn>) -> Vec<Arc<dyn Tool>> {
    let base: Vec<Arc<dyn Tool>> = vec![
        Arc::new(LearnTool(learn.clone())),
        Arc::new(CaptureRead(learn.clone())),
        Arc::new(AdapterWrite(learn.clone())),
        Arc::new(AdapterTest(learn.clone())),
        Arc::new(crate::map::AdapterMap(learn.clone())),
        Arc::new(crate::map::AdapterOps(learn.clone())),
        Arc::new(crate::api::ApiMap(learn.clone())),
        Arc::new(crate::map::ToolSave(learn.clone())),
        Arc::new(crate::map::SignIn(learn.clone())),
        Arc::new(crate::teach::BrowserTeach(learn.clone())),
    ];
    base.into_iter()
        .chain(crate::research::tools(learn))
        .collect()
}

pub(crate) fn spec(name: &str, description: &str, input_schema: Json) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        input_schema,
        version: 1,
        source: "builtin".into(),
        domains: vec![],
        chest: None,
        keywords: String::new(),
    }
}

pub(crate) fn word(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// What a builder may spend before it stops and closes: a few turns, so it
/// can answer a question from its parent, then it's done (rule 29's
/// budgets, for an agent).
pub(crate) fn builder_budget() -> Json {
    json!({"turns": 3, "steps": 120, "tokens": 4_000_000, "minutes": 30})
}

/// What the builder is told.  The capture and the goal go at the end.
const TASK: &str = r#"You build an adapter: Lua that answers questions from a site's private JSON API, learned from a browser session someone captured.

0. Call api_map with the capture's name and the web app's page. In one call it finds every REST and GraphQL call in the app's code and the capture, as operations with the exact query text. adapter_ops finds the ones for the goal; call them as ops.<operation>{...} instead of writing requests by hand. Never make up a GraphQL query: many servers refuse any the app doesn't send. adapter_write keeps the operations api_map found.
1. Read the capture with capture_read. Find the login, how the token or cookie is sent afterwards, and the calls that answer the goal. If capture_read says the user's signed-in session is kept, use the auth it gives and write no login. Values like {{cred:password}} and {{secret:body.auth.access_token}} are placeholders for secrets you will never see; the name says where the value first appeared.
2. Write the adapter with adapter_write. Its name is the capture's name. The manifest is Lua that returns a table:

   return {
     name = "NAME", description = "...",
     hosts = {"app.example.com"},           -- exact hosts, or "127.0.0.1:PORT" for a site on loopback
     base_url = "https://app.example.com",
     auth = {                                -- the harness logs in and sends the token; scripts never do
       login = {url = "...", headers = {["Content-Type"] = "application/json"},
                body = '{"email": "{{cred:email}}", "password": "{{cred:password}}"}'},
       token = {json = "auth.access_token"},  -- or {cookie = "sid"}
       send = {header = "Authorization", prefix = "Bearer "},
       -- a sign-in of several requests lists them as steps = {{url=..., take = {code = {query = "code"}}}, ...}
       -- instead of login; later steps use {{code}}, {{pkce:challenge}}, {{pkce:verifier}}, {{random:state}}
     },
     operations = {                          -- one GET or POST each, become tools NAME_op
       events = {path = "/api/teams/{team}/events", query = {"from", "to"}, description = "..."},
     },
     tools = {                               -- saved tools: tools/<name>.lua, become NAME_tool
       next_events = {description = "...", input = {type = "object", properties = {days = {type = "integer"}}}},
     },
   }

   A tool script reads the global `args` and returns its answer. It calls http.send{method, url, headers, body}, which returns {status, headers, body}; json.decode and json.encode; parallel{f, g} to fetch at once (results in order); now() in milliseconds; log(level, msg). There is no os or io. Never put a credential, token or placeholder in a script: auth is the manifest's job.
   A site may answer with HTML pages and forms instead of JSON. That's fine: an operation or http.send returns the page as body, and a script picks values out with string.match and string.gmatch. Pages in the capture have their code, styles and hidden fields' values ({{hidden}}) taken out; the live page has them. To submit a form, http.send the page first, read its hidden fields from the body, then POST them urlencoded to its action.
3. Test with adapter_test, first on the capture's fixtures (the default), then once with live = true. Fix and write again until the goal's tool gives the right answer live.
4. Reply with the tools you made, what each answers, and the live answer to the goal. Then stop.
"#;

struct LearnTool(Arc<Learn>);

#[async_trait]
impl Tool for LearnTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "adapter_learn",
            "Build tools for a site from a session the user captured with the teaching extension. \
             Starts a builder subagent that reads the capture, writes and tests an adapter, and \
             reports back to your inbox when its tools work. Secrets stay in the vault.",
            json!({
                "type": "object",
                "properties": {
                    "capture": {"type": "string", "description": "The capture's name, from the extension"},
                    "goal": {"type": "string", "description": "What the tools should answer, such as \"when is the next game?\""}
                },
                "required": ["capture", "goal"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let capture = input["capture"].as_str().unwrap_or("");
        let goal = input["goal"].as_str().unwrap_or("").trim();
        if !word(capture) || goal.is_empty() {
            return ToolResult::err("adapter_learn needs a capture name and a goal");
        }
        let n = match self.0.captures.read(capture) {
            Ok(x) if !x.is_empty() => x.len(),
            Err(e) if !e.contains("No such file") => {
                return ToolResult::err(format!("can't read capture {capture}: {e}"));
            }
            _ => {
                return ToolResult::err(format!(
                    "no capture {capture}: start one in the extension first"
                ));
            }
        };
        let task = format!("{TASK}\nThe capture is {capture} ({n} exchanges). The goal: {goal}\n");
        let tools = json!({
            "tools": {"start": ["api_map", "adapter_ops", "capture_read", "adapter_write", "adapter_test", "run"]},
            "budget": builder_budget(),
        });
        match cx
            .host
            .spawn_agent(
                &cx.session,
                &format!("builder_{capture}"),
                &task,
                Some(tools),
            )
            .await
        {
            Ok(id) => ToolResult::ok(format!(
                "Started the builder (session {id}) on {capture}'s {n} exchanges. It reports to your \
                 inbox when its tools work; they appear as {capture}_<name> in tool_search."
            )),
            Err(e) => ToolResult::err(format!("could not start the builder: {e}")),
        }
    }
}

struct CaptureRead(Arc<Learn>);

#[async_trait]
impl Tool for CaptureRead {
    fn spec(&self) -> ToolSpec {
        spec(
            "capture_read",
            "Show a captured browser session's API traffic, secrets replaced by placeholders, \
             25 exchanges a page.",
            json!({
                "type": "object",
                "properties": {
                    "capture": {"type": "string"},
                    "page": {"type": "integer", "description": "From 1"}
                },
                "required": ["capture"]
            }),
        )
    }

    async fn call(&self, _cx: ToolCx, input: Json) -> ToolResult {
        let name = input["capture"].as_str().unwrap_or("");
        let page = input["page"].as_u64().unwrap_or(1).max(1) as usize;
        let all = match self.0.captures.read(name) {
            Ok(x) => x,
            Err(e) => return ToolResult::err(format!("no capture {name}: {e}")),
        };
        let pages = all.len().div_ceil(PAGE).max(1);
        let mut out = format!("{name}: {} exchanges, page {page} of {pages}\n", all.len());
        if page == 1
            && let Some(note) = crate::teach::session_note(&self.0.captures, name)
        {
            out.push_str(&note);
        }
        for (i, ex) in all.iter().enumerate().skip((page - 1) * PAGE).take(PAGE) {
            out.push_str(&show(i + 1, ex));
        }
        ToolResult::ok(out)
    }
}

/// Headers worth a builder's tokens.
fn telling(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    matches!(
        k.as_str(),
        "authorization" | "cookie" | "set-cookie" | "content-type" | "location" | "accept"
    ) || k.starts_with("x-")
}

fn clip(s: &str) -> String {
    match s.char_indices().nth(BODY) {
        Some((i, _)) => format!("{}... [{} more bytes]", &s[..i], s.len() - i),
        None => s.to_string(),
    }
}

fn show(n: usize, ex: &Exchange) -> String {
    let mut out = format!("\n#{n} {} {} -> {}\n", ex.method, ex.url, ex.status);
    for (k, v) in ex.request_headers.iter().filter(|(k, _)| telling(k)) {
        out.push_str(&format!("  > {k}: {v}\n"));
    }
    if let Some(b) = ex.request_body.as_deref().filter(|b| !b.is_empty()) {
        out.push_str(&format!("  > {}\n", clip(b)));
    }
    for (k, v) in ex.response_headers.iter().filter(|(k, _)| telling(k)) {
        out.push_str(&format!("  < {k}: {v}\n"));
    }
    if let Some(b) = ex.response_body.as_deref().filter(|b| !b.is_empty()) {
        out.push_str(&format!("  < {}\n", clip(b)));
    }
    out
}

/// The capture as fixtures: matched by method and url, bodies left out so
/// a login written differently from the browser's still matches.
pub fn fixtures(capture: &[Exchange]) -> Vec<Fixture> {
    // The first match answers, so what worked goes before what was refused:
    // a 401 is often just the page finding out its token is old.
    let (good, bad): (Vec<_>, Vec<_>) = capture.iter().partition(|ex| ex.status < 400);
    good.into_iter()
        .chain(bad)
        .map(|ex| Fixture {
            request: HttpRequest {
                method: ex.method.clone(),
                url: ex.url.clone(),
                headers: vec![],
                // GraphQL sends everything to one URL: only the body tells.
                body: ex
                    .request_body
                    .clone()
                    .filter(|b| crate::fake::graphql(b).is_some()),
            },
            response: HttpResponse {
                status: ex.status,
                headers: ex.response_headers.clone(),
                body: ex.response_body.clone().unwrap_or_default(),
            },
        })
        .collect()
}

struct AdapterWrite(Arc<Learn>);

#[async_trait]
impl Tool for AdapterWrite {
    fn spec(&self) -> ToolSpec {
        spec(
            "adapter_write",
            "Save an adapter and load it: its manifest (Lua returning a table) and its saved \
             tools (name to Lua source). Replaces one of the same name. Its operations and \
             tools are registered at once as <name>_<tool>.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The capture's name"},
                    "manifest": {"type": "string", "description": "adapter.lua"},
                    "tools": {"type": "object", "additionalProperties": {"type": "string"}, "description": "tools/<name>.lua sources"}
                },
                "required": ["name", "manifest"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        match self.write(&cx, input).await {
            Ok(s) => ToolResult::ok(s),
            Err(e) => ToolResult::err(e),
        }
    }
}

impl AdapterWrite {
    async fn write(&self, cx: &ToolCx, input: Json) -> Result<String, String> {
        let name = input["name"].as_str().unwrap_or("");
        let manifest = input["manifest"]
            .as_str()
            .ok_or("adapter_write needs a manifest")?;
        if !word(name) {
            return Err("an adapter's name is letters, digits and _".into());
        }
        if crate::packed::reserved(name) {
            return Err(format!(
                "{name} is a connector that ships with thumbs: add to it with tool_save, or pick another name"
            ));
        }
        let mut tools = BTreeMap::new();
        if let Some(m) = input["tools"].as_object() {
            for (k, v) in m {
                let src = v
                    .as_str()
                    .ok_or_else(|| format!("tool {k} must be Lua source"))?;
                if !word(k) {
                    return Err(format!("tool name {k:?} is letters, digits and _"));
                }
                tools.insert(k.clone(), src.to_string());
            }
        }
        let size = manifest.len() + tools.values().map(String::len).sum::<usize>();
        if size > MAX_FILES {
            return Err(format!(
                "{size} bytes is more than an adapter may hold ({MAX_FILES})"
            ));
        }
        let dir = self.0.dir.join(name);
        let err = |e: std::io::Error| format!("{}: {e}", dir.display());
        // Build beside the old one, so a bad write leaves it working.
        let tmp = self.0.dir.join(format!(".{name}.new"));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("tools")).map_err(err)?;
        std::fs::write(tmp.join("adapter.lua"), crate::tidy(manifest)).map_err(err)?;
        for (k, src) in &tools {
            std::fs::write(tmp.join("tools").join(format!("{k}.lua")), crate::tidy(src))
                .map_err(err)?;
        }
        // What api_map found outlives a manifest written over it.
        let mapped = self.0.dir.join(name).join(crate::api::FILE);
        if mapped.exists() {
            std::fs::copy(&mapped, tmp.join(crate::api::FILE)).map_err(err)?;
        }
        if let Ok(capture) = self.0.captures.read(name) {
            let fx =
                serde_json::to_string_pretty(&fixtures(&capture)).map_err(|e| e.to_string())?;
            std::fs::write(tmp.join("fixtures.json"), fx).map_err(err)?;
        }
        let mut adapter = match self.0.load(&tmp).await {
            Ok(a) if a.spec.name == name => a,
            Ok(a) => {
                let _ = std::fs::remove_dir_all(&tmp);
                return Err(format!(
                    "the manifest's name is {:?}; it must be {name:?}",
                    a.spec.name
                ));
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&tmp);
                return Err(e.replace(&tmp.display().to_string(), name));
            }
        };
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::rename(&tmp, &dir).map_err(err)?;
        adapter.dir = dir;
        let a = self.0.adapters.insert(adapter);
        let mut names = Vec::new();
        for t in adapter_tools(&a) {
            let spec = t.spec();
            let source = script_of(&a, &spec.name).unwrap_or_default();
            cx.host
                .put_tool(
                    spec.clone(),
                    ToolSource::Script {
                        adapter: name.into(),
                        source,
                    },
                )
                .await
                .map_err(|e| format!("registering {}: {e}", spec.name))?;
            names.push(spec.name);
        }
        Ok(format!(
            "Saved and loaded {name}: {}. Test with adapter_test.",
            if names.is_empty() {
                "no tools yet".into()
            } else {
                names.join(", ")
            }
        ))
    }
}

/// The Lua behind one of an adapter's tools, by its registry name.
pub(crate) fn script_of(a: &Adapter, tool: &str) -> Option<String> {
    let short = tool.strip_prefix(&format!("{}_", a.spec.name))?;
    if let Some(src) = a.sources.get(short) {
        return Some(src.clone());
    }
    a.spec
        .operations
        .get(short)
        .map(|op| a.operation_source(short, op))
}

struct AdapterTest(Arc<Learn>);

#[async_trait]
impl Tool for AdapterTest {
    fn spec(&self) -> ToolSpec {
        spec(
            "adapter_test",
            "Run one of an adapter's tools, or a Lua source, on fixtures made from its capture \
             (no network), or live. Shows the answer and every request it made. In Lua, \
             ops.<operation>{...} returns {status, body}, the body decoded from JSON; now() is \
             the time in milliseconds, and there is no os or io.",
            json!({
                "type": "object",
                "properties": {
                    "adapter": {"type": "string"},
                    "tool": {"type": "string", "description": "A tool's short or full name"},
                    "source": {"type": "string", "description": "Lua to run instead of a tool"},
                    "args": {"type": "object"},
                    "live": {"type": "boolean", "description": "Use the real site; false by default"}
                },
                "required": ["adapter"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let name = input["adapter"].as_str().unwrap_or("");
        let Some(a) = self.0.adapters.get(name) else {
            return ToolResult::err(format!(
                "no adapter {name}; write it with adapter_write first"
            ));
        };
        let src = match (input["source"].as_str(), input["tool"].as_str()) {
            (Some(s), _) => s.to_string(),
            (None, Some(t)) => {
                let full = if t.starts_with(&format!("{name}_")) {
                    t.to_string()
                } else {
                    format!("{name}_{t}")
                };
                match script_of(&a, &full) {
                    Some(s) => s,
                    None => return ToolResult::err(format!("{name} has no tool {t}")),
                }
            }
            (None, None) => return ToolResult::err("give a tool or a source"),
        };
        let src = a.with_ops(&src);
        let live = input["live"].as_bool().unwrap_or(false);
        if live {
            let what = input["tool"].as_str().unwrap_or("a new tool");
            crate::map::status(&cx, &format!("Trying {what} on {name}"));
        }
        let c: Connect = if live {
            let mut c = a.connect_for(&cx.session);
            c.signed_out |= input["source"].is_null()
                && input["tool"]
                    .as_str()
                    .is_some_and(|t| a.public(t) || a.public(&format!("{name}_{t}")));
            c
        } else {
            match self.offline(&a) {
                Ok(c) => c,
                Err(e) => return ToolResult::err(e),
            }
        };
        let lines = Arc::new(Mutex::new(Vec::new()));
        let (tcx, keep) = (cx.clone(), lines.clone());
        let mut c = c.asking(Arc::new(crate::tool::Asker(cx.clone())));
        c.sink = Arc::new(move |e| {
            let line = step(&tcx, e);
            keep.lock().unwrap().push(line);
        });
        let args = input.get("args").cloned().unwrap_or(Json::Null);
        let r = run(
            &src,
            args,
            Arc::new(c),
            Budget::default(),
            cx.cancel.clone(),
        )
        .await;
        let steps = lines.lock().unwrap().join("\n");
        let mode = if live { "live" } else { "on fixtures" };
        if live {
            let n = lines
                .lock()
                .unwrap()
                .iter()
                .filter(|l| l.starts_with("http: "))
                .count();
            let calls = format!("{n} call{} to {name}", if n == 1 { "" } else { "s" });
            match &r {
                // Nothing came back: the site answered, but not with data,
                // which is how a sign-in the harness can't do looks.
                Ok(r) if empty(&r.value) => {
                    crate::map::status(&cx, &format!("It answered, but empty: {calls}"))
                }
                Ok(_) => crate::map::status(&cx, &format!("It works: {calls}")),
                Err(_) => crate::map::status(&cx, "That didn't work; fixing it"),
            }
        }
        match r {
            Ok(r) => {
                let value = serde_json::to_string_pretty(&r.value).unwrap_or_default();
                let printed = if r.output.is_empty() {
                    String::new()
                } else {
                    format!("\nprinted:\n{}", r.output.join("\n"))
                };
                ToolResult::ok(format!("ok {mode}:\n{value}{printed}\nsteps:\n{steps}"))
            }
            Err(e) => ToolResult::err(format!("failed {mode}: {e}\nsteps:\n{steps}")),
        }
    }
}

impl AdapterTest {
    /// The adapter's host functions on its capture's fixtures, with a vault
    /// whose every value is its own placeholder, so a login matches the
    /// captured one and the token is the capture's placeholder.
    fn offline(&self, a: &Adapter) -> Result<Connect, String> {
        let capture = self
            .0
            .captures
            .read(&a.spec.name)
            .map_err(|_| format!("no capture {} to test on", a.spec.name))?;
        let mut c = a.connect.clone();
        c.net = Arc::new(FakeNet::new(fixtures(&capture)));
        c.kv = Arc::new(MemKv::default());
        if let Some(auth) = &a.connect.auth {
            let vault = MemVault::default();
            let text = auth
                .steps()
                .unwrap_or_default()
                .iter()
                .map(|l| {
                    format!(
                        "{} {:?} {}",
                        l.url,
                        l.headers,
                        l.body.as_deref().unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join(" ");
            for name in text
                .split("{{")
                .skip(1)
                .filter_map(|s| s.split_once("}}").map(|(n, _)| n))
            {
                vault.set(&a.spec.name, name, &format!("{{{{{name}}}}}"))?;
            }
            c.auth = Some(Arc::new(Auth::new(
                &a.spec.name,
                auth.recipe.clone(),
                Arc::new(vault),
            )));
        }
        Ok(c)
    }
}

/// Whether a script's answer holds nothing: null, "null", or a table of
/// those beside nothing but numbers (statuses and counts aren't data).
fn empty(v: &Json) -> bool {
    match v {
        Json::Null => true,
        Json::String(s) => s.trim().is_empty() || s.trim() == "null",
        Json::Array(a) => a.iter().all(empty),
        Json::Object(o) => o.values().any(empty) && o.values().all(|v| empty(v) || v.is_number()),
        _ => false,
    }
}

#[cfg(test)]
mod empty_tests {
    use super::*;

    #[test]
    fn a_null_answer_beside_its_status_is_empty() {
        assert!(empty(&json!({"member": "null", "member_status": 200})));
        assert!(empty(&json!(null)));
        assert!(empty(&json!([])));
        assert!(!empty(&json!({"count": 3})));
        assert!(!empty(&json!({"games": ["vs RSL"], "status": 200})));
    }
}
