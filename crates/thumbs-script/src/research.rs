//! Connecting any site, published API or not.  `adapter_research` starts a
//! researcher: a subagent, on a model that can search and read the web,
//! that finds how the site can be reached (an API description, documented
//! endpoints, the private API its own web app calls, an open source client
//! on GitHub that already knows it) and builds an adapter from what it
//! finds, the same adapter `adapter_map` and `adapter_learn` make.
//!
//! What the researcher needs from the user it asks the harness for, never
//! the chat: `credential_ask` shows the user a prompt the harness owns and
//! puts the answer in the vault (rule 28), and a capture with the teaching
//! extension is the user's to start when nothing else works.  What it is
//! doing shows as status lines in the session that asked for it, so a
//! client watching only that session sees the work go by.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::{EventKind, SessionId, ToolSpec};

use crate::connect::HttpRequest;
use crate::learn::{Learn, spec, word};

/// A researcher's session to the session that started it, so its status
/// lines show where the user is looking.
static WATCHED: LazyLock<Mutex<HashMap<SessionId, SessionId>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Shows a step of a researcher's work in the session that started it.
/// Steps of any other session stay where they are.
pub(crate) fn forward(cx: &ToolCx, what: &str, text: &str) {
    if !matches!(what, "status" | "sign_in" | "http") {
        return;
    }
    let Some(parent) = WATCHED.lock().unwrap().get(&cx.session).cloned() else {
        return;
    };
    cx.host.emit(
        &parent,
        None,
        EventKind::ScriptStep {
            what: what.into(),
            text: text.into(),
            body: None,
        },
    );
}

/// Asks the user for a secret, outside the chat: the prompt, and whether
/// the answer is hidden as it is typed.  `None` when they cancel.
pub type Ask = Arc<dyn Fn(&str, bool) -> Option<String> + Send + Sync>;

/// A native dialog on macOS, which is where a node with a user runs.
pub fn dialog() -> Option<Ask> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    Some(Arc::new(|prompt: &str, hidden: bool| {
        // The prompt goes in as an argument, never into the script's text.
        let show = format!(
            "text returned of (display dialog (item 1 of argv) default answer \"\"{} \
             with title \"Opposable Thumbs\" buttons {{\"Cancel\", \"Save\"}} \
             default button \"Save\" giving up after 600)",
            if hidden { " with hidden answer" } else { "" }
        );
        let out = std::process::Command::new("osascript")
            .args(["-e", "on run argv", "-e", &show, "-e", "end run", prompt])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let v = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
        (!v.is_empty()).then_some(v)
    }))
}

/// What a researcher may spend: more than a builder, since reading the web
/// takes turns, and still bounded (rule 29).
fn budget() -> Json {
    json!({"turns": 3, "steps": 200, "tokens": 8_000_000, "minutes": 45})
}

/// The tools a researcher starts with.  Search and fetch are the model's
/// own, from its config.
const TOOLS: &[&str] = &[
    "note",
    "github_search",
    "fetch",
    "site_scan",
    "adapter_map",
    "adapter_ops",
    "adapter_write",
    "adapter_test",
    "credential_ask",
    "capture_read",
    "browser_teach",
    "sign_in",
    "tool_save",
];

/// What the researcher is told.  The site and the goal go at the end.
/// Names the vault may already hold for a connection, told to the researcher.
const SAVED: &[&str] = &[
    "cred:email",
    "cred:username",
    "cred:user",
    "cred:login",
    "cred:password",
    "token",
];

/// Fields that all name the account a login signs in as.
const LOGIN_NAMES: &[&str] = &["email", "username", "user", "login"];

const TASK: &str = r#"You connect a website so an assistant can answer questions from the user's account on it. You build an adapter: a Lua manifest the harness loads, whose operations become tools, plus saved Lua tools that answer questions in one run. The harness signs in and holds every token and password; you never see one and never ask for one in words.

Research first. web_search finds docs and pages; github_search finds code across public GitHub, which is where unofficial clients of a private API live (search for the API's host, its paths, or the site's name with words like client, api, scraper); fetch reads any public https URL, such as a raw source file, a README or an OpenAPI file. In order of preference:
1. An OpenAPI or Swagger description: on the site's developer pages, in the public API directory, or in a GitHub repository (the site's own, or an SDK's; fetch it from raw.githubusercontent.com). Give its URL to adapter_map as spec_url and the harness maps every operation for you.
2. Documented REST endpoints with no description: write the manifest yourself from the docs with adapter_write, one operation per endpoint you need.
3. No public API: the site's own web app calls a private JSON API. Look on GitHub for open source clients, scrapers, Home Assistant integrations, browser extensions or scripts that call it; their code shows the base URL, the login and the endpoints. Write the manifest from that.
4. Nothing on GitHub: read the web app itself. Call site_scan on the app's page (where signing in leads, often app. or a path like /app or /login; fetch the home page to find it). It lists the hosts the app's JavaScript calls, its sign-in request and the endpoint paths. If a host is behind sign-in, the endpoints still show. Pick the sign-in and the calls the goal needs, write the manifest, and test live; adapter_test with live = true and http.send lets you probe an endpoint to see its shape. Scan again with scripts = [...] for chunks the first scan names, picking the ones named for your goal (Calendar, Schedule, Events), or a micro-frontend's mf-manifest.json to read its modules. When signing in is its own app (an auth URL in Config, a login. or auth. host, or where the app's Sign in leads), site_scan that app too: its code holds the OAuth client config (issuer, client id, redirect URI, scopes) and shows how each sign-in request is made, which is what the steps need.
   Then sign in before hunting further: write the manifest with the sign-in and one simple call the code names (the user's profile or account, often /me, /user or /profile) and test it with adapter_test live. Signed in, probe the endpoints the code names for the goal with adapter_test live and a source of http.send calls: a path near the goal's words (events, calendar, schedule), on the API base the scan's Config gives, with date parameters if it takes them. A wrong guess costs one call; read the status and body and adjust.
5. Only if the app's code gives nothing to go on, a sign-in you wrote and tested reports a second factor or a bot check, or you signed in and probing found no endpoint for the goal, learn it from the user's browser: call browser_teach with the page to start on, the goal, and three to five short steps saying what to click so the site calls the API the goal needs ("Open Calendar", "Go forward two weeks", "Open one game"). thumbs opens Chrome on the site, the user clicks through while it records, and a builder writes and tests the adapter; the user stays signed in as themselves. Don't ask them to install or record anything in words: the page it opens tells them.

Every few steps call note with one short line on what you found or are doing, written for the user, such as "No public API; reading an open source client's calls". Keep notes under 70 characters, and don't repeat yourself.

The manifest is Lua returning a table:

   return {
     name = "NAME", description = "...",
     hosts = {"api.example.com"},             -- every host a request goes to
     base_url = "https://api.example.com",
     auth = { ... },                          -- how the harness signs in; scripts never do
     operations = {                           -- one request each, become tools NAME_op
       events = {method = "GET", path = "/v1/teams/{team}/events", query = {"from", "to"}, description = "..."},
     },
     tools = {                                -- saved tools: tools/<name>.lua, become NAME_tool
       next_events = {description = "...", input = {type = "object", properties = {days = {type = "integer"}}}},
     },
   }

Sign-in, in the auth table, the harness's job:
- A personal access token or API key the user creates on the site: auth = {send = {header = "Authorization", prefix = "Bearer "}}. Then call credential_ask with name "token" and the URL of the page where the user makes one; the harness asks the user and keeps it.
- A login with email and password, replayed by the harness: auth = {login = {url = "...", headers = {["Content-Type"] = "application/json"}, body = '{"email": "{{cred:email}}", "password": "{{cred:password}}"}'}, token = {json = "path.to.token"}, send = {header = "Authorization", prefix = "Bearer "}}, or token = {cookie = "session"} for a cookie. Then credential_ask for cred:email and cred:password. The placeholders are filled only in the login.
- OAuth's device flow, if the site offers it and an app is configured: call sign_in.
- A sign-in of several requests, such as an identity provider's password check then an OAuth authorize redirect and a token call, or a page whose form has a CSRF field: auth = {steps = {{...}, {...}}, token = {...}}. Each step is a request like login, plus take = {name = {json = "path"}} (or {cookie = "c"}, {header = "h"}, {query = "code"} for a parameter of the redirect it answers with, {input = "csrf"} for a hidden form field); later steps use it as {{name}}. The harness makes {{pkce:verifier}}, {{pkce:challenge}} (S256) and any {{random:state}}, carries cookies between steps, does not follow redirects, and takes token from the last step's response. JSON paths take array indexes: data.tokens.0.jwt. The client id, redirect URI and scopes are in the app's code: site_scan shows its config. If a step fails, the error names it and what came back (status, the JSON's keys); fix that step and test again. If it asks for a second factor (MFA, a code, a challenge), the harness can't replay it: switch to browser_teach.
- A sign-in only a browser can do: a captcha or bot check, or a second factor (a code by text, email or app). Cookies, CSRF fields, redirects and an identity provider (Okta, Auth0, Cognito, Azure AD, Keycloak and the like) are not reasons: write steps for those and test them first. Only when a tested sign-in reports a second factor or a bot check, or answers but the account calls come back empty, null or 401, call browser_teach, where the user signs in in their own Chrome and thumbs keeps the session. Don't ask for a password for it.

A tool script reads the global `args` and returns its answer. Call operations as ops.<operation>{...}, which returns {status, body} with the body decoded; or http.send{method, url, headers, body}, which returns {status, headers, body}. Also json.decode and json.encode, parallel{f, g} to fetch at once (results in order), now() in milliseconds, log(level, msg). There is no os or io. Never put a credential, token or placeholder in a script.

Test with adapter_test with live = true and fix until the goal's tool gives the right answer. Then reply with: the tools you made and what each answers, the live answer to the goal, and anything the user still has to do. Then stop.
"#;

/// `adapter_research`, `credential_ask`, `note`, `github_search`, `fetch`
/// and `site_scan`.
pub fn tools(learn: Arc<Learn>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(Research(learn.clone())),
        Arc::new(CredentialAsk(learn.clone())),
        Arc::new(Note),
        Arc::new(GithubSearch(learn.clone())),
        Arc::new(Fetch(learn.clone())),
        Arc::new(crate::scan::SiteScan(learn)),
    ]
}

/// What `fetch` reads of a page at most, and shows of it.
const FETCH_MAX: usize = 4 * 1024 * 1024;
const FETCH_SHOW: usize = 40_000;
/// Code search results shown.
const HITS: usize = 15;

/// Whether `url` is one `fetch` may read: public https, or loopback for tests.
pub(crate) fn fetchable(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://127.0.0.1")
}

/// `body` without each `<name ...>...</name>` block.
fn drop_blocks(body: &str, name: &str) -> String {
    let (open, close) = (format!("<{name}"), format!("</{name}>"));
    let mut out = String::new();
    let mut rest = body;
    while let Some(i) = rest.find(&open) {
        out.push_str(&rest[..i]);
        rest = match rest[i..].find(&close) {
            Some(j) => &rest[i + j + close.len()..],
            None => "",
        };
    }
    out.push_str(rest);
    out
}

/// A page as text: scripts, styles and tags out, whitespace folded.
fn text_of(body: &str, html: bool) -> String {
    if !html {
        return body.to_string();
    }
    let body = drop_blocks(&drop_blocks(body, "script"), "style");
    let mut text = String::new();
    let mut tag = false;
    for c in body.chars() {
        match c {
            '<' => tag = true,
            '>' if tag => {
                tag = false;
                text.push(' ');
            }
            _ if !tag => text.push(c),
            _ => {}
        }
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct Fetch(Arc<Learn>);

#[async_trait]
impl Tool for Fetch {
    fn spec(&self) -> ToolSpec {
        spec(
            "fetch",
            "Read a public https page or file: a raw source file, a README, docs, an OpenAPI \
             file. Sends no cookies or tokens. HTML comes back as text.",
            json!({
                "type": "object",
                "properties": {"url": {"type": "string"}},
                "required": ["url"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let url = input["url"].as_str().unwrap_or("").trim();
        if !fetchable(url) {
            return ToolResult::err("fetch reads https URLs only");
        }
        let resp = match self
            .0
            .net
            .send(&HttpRequest {
                method: "GET".into(),
                url: url.into(),
                headers: vec![("User-Agent".into(), "thumbs-researcher".into())],
                body: None,
            })
            .await
        {
            Ok(r) => r,
            Err(e) => return ToolResult::err(format!("{url}: {e}")),
        };
        let host = url.split('/').nth(2).unwrap_or(url);
        forward(&cx, "http", &format!("GET {host} -> {}", resp.status));
        if resp.status >= 400 {
            return ToolResult::err(format!("{url} answered {}", resp.status));
        }
        if resp.body.len() > FETCH_MAX {
            return ToolResult::err(format!("{url} is over {FETCH_MAX} bytes"));
        }
        let html = resp
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.contains("html"))
            || resp.body.trim_start().starts_with('<');
        let text = text_of(&resp.body, html);
        let cut: String = text.chars().take(FETCH_SHOW).collect();
        let more = if cut.len() < text.len() {
            format!(
                "\n[cut at {FETCH_SHOW} of {} characters]",
                text.chars().count()
            )
        } else {
            String::new()
        };
        ToolResult::ok(format!("{cut}{more}"))
    }
}

struct GithubSearch(Arc<Learn>);

#[async_trait]
impl Tool for GithubSearch {
    fn spec(&self) -> ToolSpec {
        spec(
            "github_search",
            "Search code across public GitHub, with the user's GitHub sign-in. Finds the files \
             that call a site's API: give a host such as api.example.com, a path, or words like \
             \"example client\". Returns repositories, paths, matching lines and a raw URL for \
             fetch.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "GitHub code search syntax, such as \"app.example.com/api\" language:python"}
                },
                "required": ["query"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let q = input["query"].as_str().unwrap_or("").trim();
        if q.is_empty() {
            return ToolResult::err("github_search needs a query");
        }
        // Code search wants a signed-in user; the GitHub connection's token
        // serves, and the model never sees it.
        let Some(token) = self.0.vault.get("github", "token") else {
            return ToolResult::err(
                "GitHub code search needs the user's GitHub token: call credential_ask with \
                 connection github and name token, url https://github.com/settings/tokens",
            );
        };
        let url = format!(
            "https://api.github.com/search/code?per_page={HITS}&q={}",
            crate::map::encode(q)
        );
        let resp = self
            .0
            .net
            .send(&HttpRequest {
                method: "GET".into(),
                url,
                headers: vec![
                    (
                        "Accept".into(),
                        "application/vnd.github.text-match+json".into(),
                    ),
                    ("Authorization".into(), format!("Bearer {token}")),
                    ("User-Agent".into(), "thumbs-researcher".into()),
                ],
                body: None,
            })
            .await;
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                return ToolResult::err(format!("GitHub search: {}", e.replace(&token, "***")));
            }
        };
        forward(
            &cx,
            "http",
            &format!("GET api.github.com/search/code -> {}", resp.status),
        );
        let body: Json = serde_json::from_str(&resp.body).unwrap_or_default();
        if resp.status >= 400 {
            return ToolResult::err(format!(
                "GitHub search answered {}: {}",
                resp.status,
                body["message"].as_str().unwrap_or("")
            ));
        }
        let items = body["items"].as_array().cloned().unwrap_or_default();
        crate::map::status(
            &cx,
            &format!("Searched GitHub for {q}: {} files", body["total_count"]),
        );
        let mut out = format!(
            "{} files match; the first {}:\n",
            body["total_count"],
            items.len()
        );
        for it in &items {
            let repo = it["repository"]["full_name"].as_str().unwrap_or("");
            let path = it["path"].as_str().unwrap_or("");
            let raw = it["html_url"]
                .as_str()
                .unwrap_or("")
                .replacen(
                    "https://github.com/",
                    "https://raw.githubusercontent.com/",
                    1,
                )
                .replacen("/blob/", "/", 1);
            out.push_str(&format!("\n{repo}  {path}\n  raw: {raw}\n"));
            for m in it["text_matches"].as_array().into_iter().flatten().take(2) {
                let frag: String = m["fragment"]
                    .as_str()
                    .unwrap_or("")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(200)
                    .collect();
                out.push_str(&format!("  | {frag}\n"));
            }
        }
        ToolResult::ok(out)
    }
}

struct Research(Arc<Learn>);

#[async_trait]
impl Tool for Research {
    fn spec(&self) -> ToolSpec {
        spec(
            "adapter_research",
            "Connect any website, with or without a published API. Starts a researcher that \
             searches the web and GitHub for the site's API (documented, or the private one its \
             web app uses), builds and tests tools for the goal, and reports to your inbox when \
             they work. Use it when adapter_map finds no API description. Its progress shows \
             to the user as it goes.",
            json!({
                "type": "object",
                "properties": {
                    "site": {"type": "string", "description": "The site's name or domain, such as teamworks.com"},
                    "name": {"type": "string", "description": "The connection's name: letters, digits and _"},
                    "goal": {"type": "string", "description": "What the tools should answer"}
                },
                "required": ["site", "name", "goal"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let site = input["site"].as_str().unwrap_or("").trim();
        let name = input["name"].as_str().unwrap_or("").trim();
        let goal = input["goal"].as_str().unwrap_or("").trim();
        if site.is_empty() || goal.is_empty() || !word(name) {
            return ToolResult::err(
                "adapter_research needs a site, a name (letters, digits and _) and a goal",
            );
        }
        // One researcher per connection: a second call while the first
        // works would race it to the same adapter.
        let mine = format!("research_{name}");
        let busy = {
            let watched = WATCHED.lock().unwrap();
            cx.host.sessions().into_iter().find(|i| {
                watched.get(&i.id) == Some(&cx.session)
                    && {
                        let last = i.id.rsplit('.').next().unwrap_or(&i.id);
                        last == mine || last.starts_with(&format!("{mine}-"))
                    }
                    && i.state == thumbs_proto::SessionState::Working
            })
        };
        if let Some(i) = busy {
            return ToolResult::ok(format!(
                "The researcher (session {}) is already working on {name}; it reports to your \
                 inbox when the tools work. Don't start another; wait for its report.",
                i.id
            ));
        }
        let mut config = json!({
            "tools": {"start": TOOLS},
            "budget": budget(),
        });
        if let Some(m) = &self.0.research {
            config["model"] = m.clone();
        }
        let mut task =
            format!("{TASK}\nThe site: {site}. Name the adapter {name}. The goal: {goal}\n");
        let held: Vec<&str> = SAVED
            .iter()
            .copied()
            .filter(|n| self.0.vault.get(name, n).is_some())
            .collect();
        if !held.is_empty() {
            task.push_str(&format!(
                "The vault already holds {} for {name}: write those placeholders, and the harness fills them.\n",
                held.join(", ")
            ));
        }
        crate::map::status(&cx, &format!("Researching how to connect {site}"));
        match cx
            .host
            .spawn_agent(
                &cx.session,
                &format!("research_{name}"),
                &task,
                Some(config),
            )
            .await
        {
            Ok(id) => {
                WATCHED
                    .lock()
                    .unwrap()
                    .insert(id.clone(), cx.session.clone());
                ToolResult::ok(format!(
                    "Started the researcher (session {id}) on {site}. Its progress shows to the \
                     user as it goes, and it reports to your inbox when the tools work; they \
                     appear as {name}_<name> in tool_search. Tell the user in one line that it's \
                     working, then wait."
                ))
            }
            Err(e) => ToolResult::err(format!("could not start the researcher: {e}")),
        }
    }
}

struct CredentialAsk(Arc<Learn>);

#[async_trait]
impl Tool for CredentialAsk {
    fn spec(&self) -> ToolSpec {
        spec(
            "credential_ask",
            "Have the harness ask the user for a token, key or login and keep it in the vault \
             for a connection. The user answers in a prompt the harness shows, not the chat; \
             you only learn whether it was saved. Names: token, or cred:<field> for a login's \
             placeholder. One the vault already holds is used as is; set again = true only \
             when a sign-in with it failed.",
            json!({
                "type": "object",
                "properties": {
                    "connection": {"type": "string"},
                    "name": {"type": "string", "description": "token, or cred:email, cred:password ..."},
                    "why": {"type": "string", "description": "One line for the user: what it is and where to find it"},
                    "url": {"type": "string", "description": "The https page where the user gets it, opened for them"},
                    "again": {"type": "boolean", "description": "Ask even though the vault holds one, because signing in with it failed"}
                },
                "required": ["connection", "name", "why"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let connection = input["connection"].as_str().unwrap_or("");
        let name = input["name"].as_str().unwrap_or("");
        let why = input["why"].as_str().unwrap_or("").trim();
        let named = name == "token"
            || name
                .strip_prefix("cred:")
                .is_some_and(|f| word(f) && f.len() <= 32);
        if !word(connection) || !named {
            return ToolResult::err(
                "credential_ask needs a connection and a name: token or cred:<field>",
            );
        }
        let field = name.strip_prefix("cred:").unwrap_or("token");
        // Kept from before, or stored by the user themselves: don't ask twice.
        let again = input["again"].as_bool().unwrap_or(false);
        if !again && self.0.vault.get(connection, name).is_some() {
            let what = field.replace('_', " ");
            crate::map::status(&cx, &format!("Using your saved {connection} {what}"));
            return ToolResult::ok(format!(
                "The vault already holds {name} for {connection}; the harness uses it. \
                 If signing in with it fails, call again with again = true."
            ));
        }
        // The account's name kept under another of its names: use that one.
        if !again && LOGIN_NAMES.contains(&field) {
            let held = LOGIN_NAMES
                .iter()
                .find(|f| self.0.vault.get(connection, &format!("cred:{f}")).is_some());
            if let Some(f) = held {
                crate::map::status(&cx, &format!("Using your saved {connection} {f}"));
                return ToolResult::ok(format!(
                    "The vault holds the account's name as cred:{f} for {connection}, not {name}: \
                     write {{{{cred:{f}}}}} in the login where you wrote {{{{{name}}}}}."
                ));
            }
        }
        if let Some(url) = input["url"].as_str().filter(|u| u.starts_with("https://")) {
            crate::map::open_browser(url);
        }
        let hidden = !matches!(field, "email" | "username" | "user" | "login");
        let what = field.replace('_', " ");
        crate::map::status(&cx, &format!("Asking you for your {connection} {what}"));
        // The client the user is watching asks first, in its own sheet; a
        // node with none attached falls back to a dialog of its own.
        let asked = cx
            .host
            .ask_secret(
                &cx.session,
                thumbs_core::SecretAsk {
                    connection: connection.into(),
                    name: name.into(),
                    why: why.into(),
                    hidden,
                },
            )
            .await;
        let answer = match (asked, self.0.ask.clone()) {
            (Ok(v), _) => v,
            (Err(_), Some(ask)) => {
                let prompt = format!("{connection} {what}\n\n{why}");
                tokio::task::spawn_blocking(move || ask(&prompt, hidden))
                    .await
                    .ok()
                    .flatten()
            }
            (Err(_), None) => {
                let hint = if cfg!(target_os = "macos") {
                    format!("security add-generic-password -s thumbs:{connection} -a {name} -w")
                } else {
                    format!("~/.thumbs/vault.json, under {connection} / {name}")
                };
                return ToolResult::err(format!(
                    "no one can be asked here; the user can store it themselves: {hint}"
                ));
            }
        };
        let Some(value) = answer else {
            return ToolResult::err("the user didn't give it");
        };
        match self.0.vault.set(connection, name, value.trim()) {
            Ok(()) => {
                crate::map::status(&cx, &format!("Saved your {connection} {what}"));
                ToolResult::ok(format!(
                    "Saved {name} for {connection} in the vault. The harness uses it; you never \
                     see it."
                ))
            }
            Err(e) => ToolResult::err(format!("couldn't keep it: {e}")),
        }
    }
}

struct Note;

#[async_trait]
impl Tool for Note {
    fn spec(&self) -> ToolSpec {
        spec(
            "note",
            "Show the user one short line on what you're doing or found.",
            json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let text: String = input["text"]
            .as_str()
            .unwrap_or("")
            .trim()
            .chars()
            .take(120)
            .collect();
        if text.is_empty() {
            return ToolResult::err("note needs text");
        }
        crate::map::status(&cx, &text);
        ToolResult::ok("shown")
    }
}
