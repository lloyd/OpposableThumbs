//! Tools for a site with a published API: `adapter_map` turns its OpenAPI
//! description into an adapter with every operation as a tool,
//! `adapter_ops` searches those operations, and `tool_save` adds a tool a
//! model wrote on top of them.  Both tiers are Lua on Lantern, with the
//! harness holding the credentials (rule 28).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::{ToolSource, ToolSpec};

use crate::adapter::{Adapter, ToolMeta};
use crate::connect::HttpRequest;
use crate::learn::{Learn, script_of, spec, word};
use crate::openapi;
use crate::tool::adapter_tools;

/// The most an API description may weigh.  GitHub's is about 12 MB.
const MAX_DOC: usize = 64 * 1024 * 1024;

/// Operations `adapter_ops` shows by default.
const SHOW: usize = 12;

/// Says what is happening in a few words, for whoever is watching.
pub(crate) fn status(cx: &ToolCx, text: &str) {
    cx.host.emit(
        &cx.session,
        Some(cx.call_seq),
        thumbs_proto::EventKind::ScriptStep {
            what: "status".into(),
            text: text.into(),
            body: None,
        },
    );
    crate::research::forward(cx, "status", text);
}

/// Registers every tool of `a` with the node, returning their names.
pub(crate) async fn register(
    cx: &ToolCx,
    a: &Arc<Adapter>,
    only: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for t in adapter_tools(a) {
        let spec = t.spec();
        if only.is_some_and(|o| spec.name != o) {
            continue;
        }
        let source = script_of(a, &spec.name).unwrap_or_default();
        cx.host
            .put_tool(
                spec.clone(),
                ToolSource::Script {
                    adapter: a.spec.name.clone(),
                    source,
                },
            )
            .await
            .map_err(|e| format!("registering {}: {e}", spec.name))?;
        names.push(spec.name);
    }
    Ok(names)
}

pub struct AdapterMap(pub Arc<Learn>);

#[async_trait]
impl Tool for AdapterMap {
    fn spec(&self) -> ToolSpec {
        spec(
            "adapter_map",
            "Connect a site that publishes an OpenAPI description: every operation in it becomes \
             a tool, <name>_<operation>, run as Lua by the harness, which also handles sign-in. \
             Give the site (such as stripe.com) and the harness looks for its description in the \
             public API directory and at the site's usual paths, or give spec_url if you know it. \
             GitHub's description is \
             https://raw.githubusercontent.com/github/rest-api-description/main/descriptions/api.github.com/api.github.com.json \
             (name it github). Mapping again keeps the tools saved on top.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Short name for the connection, such as github"},
                    "site": {"type": "string", "description": "The site's domain, such as stripe.com, to find its description"},
                    "spec_url": {"type": "string", "description": "The OpenAPI JSON document's URL, if you know it"},
                    "description": {"type": "string", "description": "What the site is, in a few words"}
                },
                "required": ["name"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        match self.map(&cx, input).await {
            Ok(s) => ToolResult::ok(s),
            Err(e) => ToolResult::err(e),
        }
    }
}

/// The public directory of published API descriptions.
const DIRECTORY: &str = "https://api.apis.guru/v2";

impl AdapterMap {
    /// GETs `url` as JSON, up to `MAX_DOC` bytes.
    async fn fetch(&self, url: &str) -> Result<Json, String> {
        let resp = self
            .0
            .web()
            .send(&HttpRequest {
                method: "GET".into(),
                url: url.into(),
                headers: vec![("Accept".into(), "application/json".into())],
                body: None,
            })
            .await
            .map_err(|e| format!("fetching {url}: {e}"))?;
        if resp.status >= 400 {
            return Err(format!("fetching {url}: status {}", resp.status));
        }
        if resp.body.len() > MAX_DOC {
            return Err(format!(
                "{url} is {} bytes, more than {MAX_DOC}",
                resp.body.len()
            ));
        }
        serde_json::from_str(&resp.body).map_err(|e| format!("{url} is not JSON: {e}"))
    }

    /// Where `site` publishes its description: the public directory first,
    /// then the paths sites usually serve one at.
    async fn find(&self, cx: &ToolCx, site: &str) -> Result<String, String> {
        let site = domain(site);
        if site.is_empty() || !site.contains('.') {
            return Err("site must be a domain, such as stripe.com".into());
        }
        status(cx, &format!("Looking for {site}'s published API"));
        if let Ok(listing) = self.fetch(&format!("{DIRECTORY}/{site}.json")).await
            && let Some(apis) = listing["apis"].as_object()
        {
            let main = format!("{site}:api.{site}");
            let pick = apis
                .get(&site)
                .or_else(|| apis.get(&main))
                .or_else(|| apis.iter().min_by_key(|(k, _)| k.len()).map(|(_, v)| v));
            if let Some(url) = pick.and_then(|a| a["swaggerUrl"].as_str()) {
                let title = pick
                    .and_then(|a| a["info"]["title"].as_str())
                    .unwrap_or(&site);
                status(
                    cx,
                    &format!("Found the {title} in the public API directory"),
                );
                return Ok(url.to_string());
            }
        }
        for path in [
            "openapi.json",
            ".well-known/openapi.json",
            "swagger.json",
            "api/openapi.json",
        ] {
            for host in [site.clone(), format!("api.{site}")] {
                let url = format!("https://{host}/{path}");
                if let Ok(doc) = self.fetch(&url).await
                    && doc["paths"].is_object()
                {
                    status(
                        cx,
                        &format!("Found {site}'s API description at {host}/{path}"),
                    );
                    return Ok(url);
                }
            }
        }
        Err(format!(
            "{site} publishes no API description that I can find. To connect it anyway, \
             call adapter_research: a researcher finds another way in."
        ))
    }

    async fn map(&self, cx: &ToolCx, input: Json) -> Result<String, String> {
        let name = input["name"].as_str().unwrap_or("").trim();
        let site = input["site"].as_str().unwrap_or("").trim();
        let given = input["spec_url"].as_str().unwrap_or("").trim();
        if !word(name) {
            return Err("adapter_map needs a name: letters, digits and _".into());
        }
        status(cx, &format!("Building a connector for {name}"));
        let url = if !given.is_empty() {
            if !(given.starts_with("https://") || given.starts_with("http://127.0.0.1")) {
                return Err("spec_url must be https".into());
            }
            given.to_string()
        } else if !site.is_empty() {
            self.find(cx, site).await?
        } else {
            return Err("adapter_map needs the site or a spec_url".into());
        };
        let url = url.as_str();
        let doc = self.fetch(url).await?;
        if !doc["paths"].is_object() {
            return Err(format!(
                "{url} is not an OpenAPI description: it has no paths"
            ));
        }
        let (base_url, host) = openapi::base(&doc).ok_or("the description names no server url")?;
        if let Some(p) = self.0.adapters.get(name)
            && crate::packed::reserved(name)
            && (!p.spec.only.is_empty() || !p.spec.hosts.contains(&host))
        {
            return Err(format!(
                "{name} is a connector that ships with thumbs, and {host} isn't part of it: pick another name"
            ));
        }
        let ops = openapi::operations(&doc, name.len());
        if ops.is_empty() {
            return Err("the description has no operations".into());
        }
        status(cx, &format!("Mapping {} operations from {host}", ops.len()));
        let what = input["description"]
            .as_str()
            .map(str::to_string)
            .or_else(|| doc["info"]["title"].as_str().map(str::to_string))
            .unwrap_or_else(|| name.to_string());
        let auth = self.0.sign_in.get(&host).cloned();
        let manifest = openapi::manifest(
            name,
            &what,
            &base_url,
            std::slice::from_ref(&host),
            &ops,
            auth.as_deref(),
        );
        let dir = self.0.dir.join(name);
        let tmp = self.0.dir.join(format!(".{name}.new"));
        let err = |e: std::io::Error| format!("{}: {e}", tmp.display());
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("tools")).map_err(err)?;
        std::fs::write(tmp.join("adapter.lua"), crate::tidy(&manifest)).map_err(err)?;
        let _ = std::fs::copy(dir.join(crate::api::FILE), tmp.join(crate::api::FILE));
        // Tools saved on top of an earlier mapping stay.
        if let Ok(entries) = std::fs::read_dir(dir.join("tools")) {
            for e in entries.flatten() {
                let _ = std::fs::copy(e.path(), tmp.join("tools").join(e.file_name()));
            }
        }
        let mut adapter = self
            .0
            .load(&tmp)
            .await
            .map_err(|e| e.replace(&tmp.display().to_string(), name))?;
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::rename(&tmp, &dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        adapter.dir = dir;
        let a = self.0.adapters.insert(adapter);
        status(cx, &format!("Registering {} tools", ops.len()));
        let names = register(cx, &a, None).await?;
        let saved: Vec<&String> = a.spec.tools.keys().collect();
        let signin = match &a.connect.auth {
            Some(auth) if auth.recipe.replays() => {
                "The harness signs in the first time a call needs it."
            }
            Some(_) => "Call sign_in before anything about the user's own account.",
            None => "No sign-in is set up for this host, so only public data works.",
        };
        status(cx, &format!("Connected {name}: {} tools", names.len()));
        Ok(format!(
            "Mapped {name} from {host}: {} operations, registered as {name}_<operation>. {signin} \
             Find operations with adapter_ops; call one with tool_call or from Lua as \
             ops.<operation>{{...}} in run. Saved tools: {}.",
            ops.len(),
            if saved.is_empty() {
                "none yet".to_string()
            } else {
                saved
                    .iter()
                    .map(|s| format!("{name}_{s}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ))
    }
}

pub struct AdapterOps(pub Arc<Learn>);

#[async_trait]
impl Tool for AdapterOps {
    fn spec(&self) -> ToolSpec {
        spec(
            "adapter_ops",
            "Search a connection's operations by what they do. Shows each one's name, method, \
             path, query parameters and description, best first.",
            json!({
                "type": "object",
                "properties": {
                    "adapter": {"type": "string"},
                    "query": {"type": "string", "description": "What you need, in words"},
                    "limit": {"type": "integer", "description": "How many, 12 if not given"}
                },
                "required": ["adapter", "query"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let name = input["adapter"].as_str().unwrap_or("");
        let Some(a) = self.0.adapters.get(name) else {
            return ToolResult::err(format!(
                "no connection {name}; there are {}",
                self.0.adapters.listed()
            ));
        };
        let query = input["query"].as_str().unwrap_or("");
        status(&cx, &format!("Looking through {name} for {query}"));
        let limit = input["limit"]
            .as_u64()
            .map_or(SHOW, |n| n.clamp(1, 50) as usize);
        let ops: Vec<(&String, &crate::adapter::Operation)> = a.spec.operations.iter().collect();
        let docs: Vec<String> = ops
            .iter()
            .map(|(n, op)| {
                format!(
                    "{} {} {}",
                    n.replace('_', " "),
                    op.how()
                        .replace(['/', '{', '}', '-', '_', '.', '?', '&'], " "),
                    op.description,
                )
            })
            .collect();
        let best = thumbs_core::search::bm25(query, &docs);
        if best.is_empty() {
            return ToolResult::ok(format!("No operation of {name} matches {query:?}."));
        }
        let lines: Vec<String> = best
            .into_iter()
            .take(limit)
            .map(|i| {
                let (n, op) = ops[i];
                if !op.graphql.is_empty() {
                    let vars: Vec<String> =
                        op.vars.iter().map(|(k, t)| format!("{k}: {t}")).collect();
                    return format!("{n}({})\n  {}", vars.join(", "), op.description);
                }
                format!("{n}: {}\n  {}", op.how(), op.description)
            })
            .collect();
        ToolResult::ok(lines.join("\n"))
    }
}

pub struct ToolSave(pub Arc<Learn>);

#[async_trait]
impl Tool for ToolSave {
    fn spec(&self) -> ToolSpec {
        spec(
            "tool_save",
            "Save a Lua script as a new tool on a connection, <adapter>_<name>, so it can be found \
             with tool_search and called again. The script reads the global `args` and returns \
             the answer; ops.<operation>{...} calls the connection's operations and returns \
             {status, body}, or {code, body} for one that runs a program, and parallel{f, g} \
             runs calls at once. Test it with adapter_test \
             first.",
            json!({
                "type": "object",
                "properties": {
                    "adapter": {"type": "string"},
                    "name": {"type": "string", "description": "letters, digits and _"},
                    "description": {"type": "string", "description": "What it answers, for search"},
                    "input": {"type": "object", "description": "JSON schema of args"},
                    "source": {"type": "string", "description": "The Lua"}
                },
                "required": ["adapter", "name", "description", "source"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        match self.save(&cx, input).await {
            Ok(s) => ToolResult::ok(s),
            Err(e) => ToolResult::err(e),
        }
    }
}

impl ToolSave {
    async fn save(&self, cx: &ToolCx, input: Json) -> Result<String, String> {
        let adapter = input["adapter"].as_str().unwrap_or("");
        let name = input["name"].as_str().unwrap_or("");
        let source = input["source"]
            .as_str()
            .ok_or("tool_save needs the Lua source")?;
        let Some(dir) = self.0.adapters.get(adapter).map(|a| a.dir.clone()) else {
            return Err(format!(
                "tool_save needs one of the connections, not {adapter:?}: tool_search finds them as <connection>_<operation>"
            ));
        };
        // Beside the adapter it came from; a packed connector has no folder
        // of its own, so its saved tools start one in the adapters directory.
        let dir = if dir.as_os_str().is_empty() {
            self.0.dir.join(adapter)
        } else {
            dir
        };
        if !word(name) {
            return Err("tool_save needs a name of letters, digits and _".into());
        }
        if crate::packed::find(adapter).is_some_and(|p| p.tools.iter().any(|(t, _)| *t == name)) {
            return Err(format!(
                "{adapter}_{name} ships with thumbs: pick another name"
            ));
        }
        let meta = ToolMeta {
            description: input["description"].as_str().unwrap_or("").to_string(),
            input: input
                .get("input")
                .cloned()
                .unwrap_or(json!({"type": "object"})),
            ..ToolMeta::default()
        };
        let tools = dir.join("tools");
        let err = |e: std::io::Error| format!("{}: {e}", tools.display());
        std::fs::create_dir_all(&tools).map_err(err)?;
        std::fs::write(tools.join(format!("{name}.lua")), crate::tidy(source)).map_err(err)?;
        // Saved again after a delete, it's back.
        let _ = std::fs::remove_file(tools.join(format!("{name}.deleted")));
        std::fs::write(
            tools.join(format!("{name}.json")),
            serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?,
        )
        .map_err(err)?;
        let loaded = self.0.load(&dir).await?;
        let a = self.0.adapters.insert(loaded);
        let full = format!("{adapter}_{name}");
        register(cx, &a, Some(&full)).await?;
        status(cx, &format!("Saved {full}"));
        Ok(format!("Saved {full}. It is in tool_search from now on."))
    }
}

pub struct SignIn(pub Arc<Learn>);

/// The longest a device code is waited on, whatever the site allows.
const SIGN_IN_WAIT: std::time::Duration = std::time::Duration::from_secs(600);

#[async_trait]
impl Tool for SignIn {
    fn spec(&self) -> ToolSpec {
        spec(
            "sign_in",
            "Sign the user in to a connection. The harness shows the user a code to approve on \
             the site, in their own browser, waits for them, and keeps the token; you never see \
             it. Call it only when the user asked for something from their own account there, \
             never to look something up or to research another site.",
            json!({
                "type": "object",
                "properties": {"connection": {"type": "string"}},
                "required": ["connection"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        match self.sign_in(&cx, input).await {
            Ok(s) => ToolResult::ok(s),
            Err(e) => ToolResult::err(e),
        }
    }
}

/// `v` percent-encoded for a query or form value.
pub(crate) fn encode(v: &str) -> String {
    v.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A form body, each value percent-encoded.
fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={}", encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

impl SignIn {
    async fn post(&self, url: &str, body: String) -> Result<Json, String> {
        let resp = self
            .0
            .net
            .send(&HttpRequest {
                method: "POST".into(),
                url: url.into(),
                headers: vec![
                    ("Accept".into(), "application/json".into()),
                    (
                        "Content-Type".into(),
                        "application/x-www-form-urlencoded".into(),
                    ),
                ],
                body: Some(body),
            })
            .await?;
        serde_json::from_str(&resp.body)
            .map_err(|_| format!("{url} answered {} without JSON", resp.status))
    }

    async fn sign_in(&self, cx: &ToolCx, input: Json) -> Result<String, String> {
        let name = input["connection"].as_str().unwrap_or("");
        let a = self.0.adapters.get(name).ok_or_else(|| {
            format!(
                "no connection {name}; there are {}",
                self.0.adapters.listed()
            )
        })?;
        if crate::packed::signed_out(&cx.session, name) {
            return Err(format!(
                "research stays signed out of {name}: carry on without signing in"
            ));
        }
        let auth = a
            .connect
            .auth
            .clone()
            .ok_or_else(|| format!("{name} has no sign-in set up; only public data works"))?;
        let Some(d) = auth.recipe.device.clone() else {
            if auth.recipe.replays() {
                return Err(format!(
                    "{name} signs in with a login the harness replays, not a code"
                ));
            }
            return self.paste_token(cx, &a, &auth).await;
        };
        let code = self
            .post(
                &d.code_url,
                form(&[("client_id", &d.client_id), ("scope", &d.scope)]),
            )
            .await?;
        let (Some(device_code), Some(user_code), Some(uri)) = (
            code["device_code"].as_str(),
            code["user_code"].as_str(),
            code["verification_uri"].as_str(),
        ) else {
            return Err(format!(
                "{} did not give a device code: {}",
                d.code_url,
                code["error_description"]
                    .as_str()
                    .or(code["error"].as_str())
                    .unwrap_or("no reason")
            ));
        };
        let site = uri
            .split("://")
            .nth(1)
            .unwrap_or(uri)
            .split('/')
            .next()
            .unwrap_or(uri);
        cx.host.emit(
            &cx.session,
            Some(cx.call_seq),
            thumbs_proto::EventKind::ScriptStep {
                what: "sign_in".into(),
                text: format!("Sign in at {uri} with code {user_code}"),
                body: None,
            },
        );
        crate::research::forward(
            cx,
            "sign_in",
            &format!("Sign in at {uri} with code {user_code}"),
        );
        open_browser(uri);
        let mut every = code["interval"].as_u64().unwrap_or(5).max(1);
        let expires = code["expires_in"].as_u64().unwrap_or(900);
        let until =
            std::time::Instant::now() + SIGN_IN_WAIT.min(std::time::Duration::from_secs(expires));
        let grant = "urn:ietf:params:oauth:grant-type:device_code";
        loop {
            tokio::select! {
                _ = cx.cancel.cancelled() => return Err("sign-in cancelled".into()),
                _ = tokio::time::sleep(std::time::Duration::from_secs(every)) => {}
            }
            if std::time::Instant::now() > until {
                return Err(format!(
                    "the code for {site} expired before it was approved"
                ));
            }
            let r = self
                .post(
                    &d.token_url,
                    form(&[
                        ("client_id", &d.client_id),
                        ("device_code", device_code),
                        ("grant_type", grant),
                    ]),
                )
                .await?;
            if let Some(t) = r["access_token"].as_str() {
                auth.keep(t.to_string())?;
                status(cx, &format!("Signed in to {site}"));
                return Ok(format!(
                    "Signed in to {name}. Its tools now act as the user."
                ));
            }
            match r["error"].as_str().unwrap_or("") {
                "authorization_pending" => {}
                "slow_down" => every += 5,
                "access_denied" => return Err("the user declined the sign-in".into()),
                "expired_token" => return Err(format!("the code for {site} expired")),
                other => return Err(format!("sign-in failed: {other}")),
            }
        }
    }
}

impl SignIn {
    /// A site with a token the user makes by hand: open the page where they
    /// make it, ask for it outside the chat, and keep it in the vault.
    async fn paste_token(
        &self,
        cx: &ToolCx,
        a: &Adapter,
        auth: &crate::auth::Auth,
    ) -> Result<String, String> {
        let name = a.spec.name.as_str();
        let what = auth.recipe.asks.as_deref().unwrap_or("token");
        let page = auth.recipe.page.clone().unwrap_or_default();
        if let Some(e) = auth.vault.locked() {
            return Err(format!("{}: {e}", crate::research::LOCKED));
        }
        status(cx, &format!("Asking you for your {name} {what}"));
        let mut why = auth
            .recipe
            .why
            .clone()
            .unwrap_or_else(|| format!("A {name} {what}, so its tools act as you."));
        if !page.is_empty() {
            why.push_str(&format!(" Make one at {page}"));
        }
        let asked = cx
            .host
            .ask_secret(
                &cx.session,
                thumbs_core::SecretAsk {
                    connection: name.into(),
                    name: "token".into(),
                    why: why.clone(),
                    hidden: true,
                },
            )
            .await;
        let answer = match (asked, self.0.ask.clone()) {
            (Ok(v), _) => v,
            (Err(_), Some(ask)) => {
                let prompt = format!("{name} {what}\n\n{why}");
                tokio::task::spawn_blocking(move || ask(&prompt, true))
                    .await
                    .ok()
                    .flatten()
            }
            (Err(_), None) => {
                return Err(format!(
                    "no one can be asked for a {name} token here; the user can store it \
                     under {name} / token in the vault"
                ));
            }
        };
        let token = answer
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .ok_or("the user didn't give a token")?;
        crate::packed::check(a, &token).await?;
        auth.keep(token)?;
        status(cx, &format!("Signed in to {name}"));
        Ok(format!(
            "Signed in to {name}. Its tools now act as the user."
        ))
    }
}

/// Opens the approval page for the user, where the node runs on their own Mac.
pub(crate) fn open_browser(url: &str) {
    if cfg!(target_os = "macos") && std::env::var_os("THUMBS_NO_BROWSER").is_none() {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
}

/// Opens `url` where the thumbs extension is, whatever the default browser.
/// False when there's no such browser.
pub(crate) fn open_chrome(url: &str) -> bool {
    const HOMES: [&str; 3] = [
        "com.google.Chrome",
        "com.brave.Browser",
        "com.microsoft.edgemac",
    ];
    if !cfg!(target_os = "macos") || std::env::var_os("THUMBS_NO_BROWSER").is_some() {
        return true;
    }
    HOMES.iter().any(|id| {
        std::process::Command::new("open")
            .args(["-b", id, url])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// `site` as a bare lowercase domain: no scheme, path, port or www.
fn domain(site: &str) -> String {
    let s = site.trim().to_ascii_lowercase();
    let s = s.split_once("://").map_or(s.as_str(), |(_, r)| r);
    let s = s.split(['/', '?', '#', ':']).next().unwrap_or("");
    s.strip_prefix("www.").unwrap_or(s).to_string()
}
