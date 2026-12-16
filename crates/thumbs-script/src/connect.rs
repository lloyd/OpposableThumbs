//! The host functions an adapter's scripts call, behind its manifest (rule
//! 28).  Requests go only to the manifest's hosts, redirects included.
//! Programs run only as the manifest's commands, and only those the node's
//! config allows.  Responses lose their cookies and auth echoes, and every
//! known secret value is redacted before a script, a trace or a fixture sees
//! it.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::HostFns;
use crate::auth::Auth;

/// Redirects one request may follow.
const MAX_REDIRECTS: usize = 5;
/// Headers a script never sees in a response.
const HIDDEN: [&str; 3] = ["set-cookie", "set-cookie2", "authorization"];
/// Headers that don't follow a redirect to another host.
const PRIVATE: [&str; 3] = ["authorization", "cookie", "proxy-authorization"];
pub const REDACTED: &str = "[redacted]";

/// What an adapter may reach.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Manifest {
    pub name: String,
    /// Exact host names, such as `api.example.com`.
    pub hosts: Vec<String>,
    /// The program runs its scripts may make, by operation name.
    #[serde(skip)]
    pub commands: BTreeMap<String, Command>,
    /// Requests that only read though they aren't GETs, as `METHOD /path`,
    /// where a path that ends in `*` covers what it begins: a search that
    /// takes a POST, a GraphQL endpoint the server holds the queries of.
    #[serde(default)]
    pub reads: Vec<String>,
}

/// What a node does when a script is about to change something on a site.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Writes {
    /// Ask whoever is watching, and refuse when nobody is.
    #[default]
    Ask,
    Allow,
    Deny,
}

/// Asks the people watching a run whether it may make a write.
#[async_trait]
pub trait Confirm: Send + Sync {
    /// `Ok` when someone allowed it; else why not, for the script's error.
    async fn ask(&self, connection: &str, what: &str) -> Result<(), String>;
}

/// A program run: the words that start it and the options it takes.  A
/// script names the command and gives option values, and the harness builds
/// the argv, so a script can't run anything the manifest doesn't describe.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Command {
    /// The program and the words before any option, such as
    /// `["git", "log", "--format=%H"]`.
    pub argv: Vec<String>,
    /// Shared with the operation, since a big adapter's options weigh more
    /// than the rest of it.
    pub options: Arc<BTreeMap<String, Opt>>,
    /// Whether running this command changes state and needs write confirmation.
    pub write: bool,
    /// Fixed words placed right after `--`, before any `rest` arguments.
    pub rest_prefix: Vec<String>,
}

/// One option of a command.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Opt {
    /// A JSON schema type: string, integer, number, boolean or array.
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub required: bool,
    /// `--name`, with `_` as `-`, unless given.
    #[serde(default)]
    pub flag: Option<String>,
    /// 1-based position after flags, for commands that take positional args.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub positional: Option<usize>,
    /// Passed after `--` as trailing argv words.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rest: bool,
    /// Repeat `--flag=value` per element instead of comma-joining an array.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub repeated: bool,
    /// Sent on the program's stdin rather than in argv.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stdin: bool,
}

impl Command {
    /// Builds the argv and optional stdin for one run: the command's words,
    /// one `--flag=value` per flag option (a bare `--flag` for true), then
    /// positional args in order, then `--`, any fixed `rest_prefix` words and
    /// trailing `rest` words.
    pub fn prepare(&self, given: &Json) -> Result<(Vec<String>, Option<String>), String> {
        static EMPTY: std::sync::LazyLock<serde_json::Map<String, Json>> =
            std::sync::LazyLock::new(serde_json::Map::new);
        let given = match given {
            Json::Object(m) => m,
            Json::Null => &EMPTY,
            Json::Array(a) if a.is_empty() => &EMPTY,
            _ => return Err("options are a table of name = value".into()),
        };
        let mut argv = self.argv.clone();
        let mut positionals: Vec<(usize, &str, &Json)> = Vec::new();
        let mut rest: Vec<String> = Vec::new();
        let mut stdin: Option<String> = None;
        let as_str = |x: &Json| x.as_str().map_or_else(|| x.to_string(), str::to_string);
        for (name, v) in given {
            let opt = self.options.get(name).ok_or_else(|| {
                let names: Vec<&str> = self.options.keys().map(String::as_str).collect();
                format!("no option {name}; it takes {}", names.join(", "))
            })?;
            if opt.stdin {
                if !v.is_null() {
                    stdin = Some(as_str(v));
                }
                continue;
            }
            if let Some(pos) = opt.positional {
                if !v.is_null() {
                    positionals.push((pos, name.as_str(), v));
                }
                continue;
            }
            if opt.rest {
                match v {
                    Json::Null => {}
                    Json::Array(a) => rest.extend(a.iter().map(as_str)),
                    other => rest.push(as_str(other)),
                }
                continue;
            }
            let flag = opt
                .flag
                .clone()
                .filter(|f| f.starts_with("--"))
                .unwrap_or_else(|| format!("--{}", name.replace('_', "-")));
            match v {
                Json::Null | Json::Bool(false) => continue,
                Json::Bool(true) => {
                    argv.push(flag);
                    continue;
                }
                Json::Array(a) if opt.repeated => {
                    for x in a {
                        argv.push(format!("{flag}={}", as_str(x)));
                    }
                    continue;
                }
                Json::Array(a) => {
                    let joined = a.iter().map(as_str).collect::<Vec<_>>().join(",");
                    argv.push(format!("{flag}={joined}"));
                }
                other => argv.push(format!("{flag}={}", as_str(other))),
            }
        }
        let missing: Vec<&str> = self
            .options
            .iter()
            .filter(|(n, o)| o.required && given.get(*n).is_none_or(Json::is_null))
            .map(|(n, _)| n.as_str())
            .collect();
        if !missing.is_empty() {
            return Err(format!("missing {}", missing.join(", ")));
        }
        positionals.sort_by_key(|(pos, name, _)| (*pos, *name));
        for (_, _, v) in positionals {
            match v {
                Json::Array(a) => argv.extend(a.iter().map(as_str)),
                other => argv.push(as_str(other)),
            }
        }
        if !self.rest_prefix.is_empty() || !rest.is_empty() {
            argv.push("--".into());
            argv.extend(self.rest_prefix.iter().cloned());
            argv.extend(rest);
        }
        Ok((argv, stdin))
    }

    pub fn argv(&self, given: &Json) -> Result<Vec<String>, String> {
        self.prepare(given).map(|(argv, _)| argv)
    }
}

/// How one program run ended.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Exit {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct HttpResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body: String,
}

/// The world outside a script: one network round trip, with no redirects
/// followed (`Connect` follows them itself, so it can check each hop), or
/// one program run.
#[async_trait]
pub trait Net: Send + Sync {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String>;
    /// Runs `argv` with no shell and no stdin.  Only programs the node's
    /// config names may run, so by default none do.
    async fn run(&self, argv: &[String]) -> Result<Exit, String> {
        Err(format!(
            "this node runs no programs; {} needs to be in `programs` in its config",
            argv.first().map_or("", String::as_str)
        ))
    }
    /// Runs `argv`, optionally writing `stdin` to the program's standard input.
    async fn run_stdin(&self, argv: &[String], stdin: Option<&[u8]>) -> Result<Exit, String> {
        if stdin.is_some() {
            return Err("this node does not pass stdin to programs".into());
        }
        self.run(argv).await
    }
    /// What the node's config says about writes.  Only the real network
    /// has anything to ask about: fixtures change nothing.
    fn writes(&self) -> Writes {
        Writes::Allow
    }
}

/// An adapter's store, kept between runs.
pub trait Kv: Send + Sync {
    fn get(&self, key: &str) -> Option<Json>;
    fn set(&self, key: &str, value: Json);
}

#[derive(Default)]
pub struct MemKv(Mutex<HashMap<String, Json>>);

impl Kv for MemKv {
    fn get(&self, key: &str) -> Option<Json> {
        self.0.lock().unwrap().get(key).cloned()
    }
    fn set(&self, key: &str, value: Json) {
        self.0.lock().unwrap().insert(key.to_string(), value);
    }
}

/// What a script did, for the trace (rule 29).  Bodies are redacted.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Http {
        method: String,
        host: String,
        path: String,
        status: u16,
        ms: u64,
        request_body: Option<String>,
        response_body: String,
    },
    Denied {
        method: String,
        url: String,
        why: String,
    },
    Kv {
        op: &'static str,
        key: String,
    },
    Log {
        level: String,
        msg: String,
    },
    /// The harness logged in for the script: never a body, only how it went.
    Auth {
        what: String,
        status: u16,
        ms: u64,
    },
    /// A program run, its output redacted.
    Run {
        argv: Vec<String>,
        code: i32,
        ms: u64,
        stdout: String,
        stderr: String,
    },
}

pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The host functions for one adapter.
#[derive(Clone)]
pub struct Connect {
    pub manifest: Manifest,
    pub net: Arc<dyn Net>,
    pub kv: Arc<dyn Kv>,
    /// Milliseconds since the Unix epoch, for `now()`.
    pub clock: Clock,
    pub sink: Sink,
    /// Values that must never reach a script, a trace or a fixture.
    pub secrets: Vec<String>,
    /// Logging in and carrying the token, when the manifest says how.
    pub auth: Option<Arc<Auth>>,
    /// Never carry the token, for a tool that must not act as the user.
    pub signed_out: bool,
    /// The only requests allowed, as `METHOD /path`, where a path that ends
    /// in `*` allows what it begins.  Empty allows any to the hosts.
    pub only: Vec<String>,
    /// Reaches any host: the harness's own `web` connector, and no other.
    pub any_host: bool,
    /// Who to ask before a write, where the node asks; none refuses it.
    pub confirm: Option<Arc<dyn Confirm>>,
    /// How long this run has waited on a person, and since when it's
    /// waiting now.  Its wall budget doesn't count that time.
    waited: Arc<Mutex<(Duration, Option<Instant>)>>,
}

impl Connect {
    pub fn new(manifest: Manifest, net: Arc<dyn Net>) -> Connect {
        Connect {
            manifest,
            net,
            kv: Arc::new(MemKv::default()),
            clock: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as i64)
            }),
            sink: Arc::new(|_| {}),
            secrets: Vec::new(),
            auth: None,
            signed_out: false,
            only: Vec::new(),
            any_host: false,
            confirm: None,
            waited: Arc::default(),
        }
    }

    /// The same host functions for one run, with someone to ask before a
    /// write.  The time spent asking is this run's alone.
    pub fn asking(mut self, confirm: Arc<dyn Confirm>) -> Connect {
        self.confirm = Some(confirm);
        self.waited = Arc::default();
        self
    }

    /// Whether the request changes something: anything but a GET that
    /// isn't a GraphQL query, unless the manifest calls it a read.
    fn is_write(&self, req: &HttpRequest, url: &Url) -> bool {
        let get = matches!(req.method.as_str(), "GET" | "HEAD" | "OPTIONS");
        let asked = match get {
            true => url
                .query_pairs()
                .find(|(k, _)| k == "query")
                .map(|(_, v)| v.into_owned()),
            false => req.body.clone(),
        };
        match asked.as_deref().and_then(graphql_reads) {
            Some(reads) => !reads,
            None if get => false,
            None => !covers(&self.manifest.reads, &req.method, url),
        }
    }

    /// Settles a write before it's sent, as the node's config says.
    async fn confirm_write(&self, req: &HttpRequest, url: &Url) -> Result<(), String> {
        let what = format!(
            "{} {}{}",
            req.method,
            url.host_str().unwrap_or(""),
            self.redact(url.path())
        );
        self.confirm_write_what(&what).await
    }

    async fn confirm_write_what(&self, what: &str) -> Result<(), String> {
        let name = &self.manifest.name;
        match (self.net.writes(), &self.confirm) {
            (Writes::Allow, _) => Ok(()),
            (Writes::Deny, _) => Err(format!(
                "{what} is a write, and this node's config refuses writes"
            )),
            (Writes::Ask, None) => Err(format!(
                "{what} is a write, and nobody is here to confirm it"
            )),
            (Writes::Ask, Some(c)) => {
                self.waited.lock().unwrap().1 = Some(Instant::now());
                let answer = c.ask(name, what).await;
                let mut w = self.waited.lock().unwrap();
                if let Some(since) = w.1.take() {
                    w.0 += since.elapsed();
                }
                answer
            }
        }
    }

    /// Hides the configured secrets and everything the vault holds for
    /// this adapter, the token in use included.
    fn redact(&self, text: &str) -> String {
        match &self.auth {
            None => redact(text, &self.secrets),
            Some(a) => {
                let mut all = self.secrets.clone();
                all.extend(a.vault.values(&a.adapter));
                all.extend(a.token());
                // Longest first, so a value inside another is not left half shown.
                all.sort_by_key(|s| std::cmp::Reverse(s.len()));
                redact(text, &all)
            }
        }
    }

    /// Logs in unless someone already replaced `stale`, the token that failed.
    async fn login(&self, a: &Auth, stale: Option<&str>) -> Result<String, String> {
        let _one = a.gate.lock().await;
        if let Some(t) = a.token()
            && Some(t.as_str()) != stale
        {
            return Ok(t);
        }
        let steps = a.steps()?;
        let mut run = a.start()?;
        let mut resp = None;
        let began = Instant::now();
        let mut first = String::new();
        for (n, step) in steps.iter().enumerate() {
            let req = a.request(step, &run)?;
            let hide = |text: &str, run: &crate::auth::Run| {
                let mut all = run.values();
                all.sort_by_key(|s| std::cmp::Reverse(s.len()));
                redact(&self.redact(text), &all)
            };
            let url = self
                .allowed(&req.url)
                .map_err(|why| format!("login: {}", hide(&why, &run)))?;
            if n == 0 {
                first = url.host_str().unwrap_or("").to_string();
            }
            let started = Instant::now();
            let r = self
                .net
                .send(&req)
                .await
                .map_err(|e| format!("login: {}", hide(&e, &run)))?;
            let which = if steps.len() > 1 {
                format!(" step {} of {}", n + 1, steps.len())
            } else {
                String::new()
            };
            (self.sink)(Event::Auth {
                what: format!(
                    "login{which} {} {}{}",
                    req.method,
                    url.host_str().unwrap_or(""),
                    url.path()
                ),
                status: r.status,
                ms: started.elapsed().as_millis() as u64,
            });
            if r.status >= 400 {
                return Err(format!(
                    "login{which} failed with {}: check the account still works in a browser, then check that step of the manifest",
                    r.status
                ));
            }
            if let Err(e) = a.take(step, &req.url, &r, &mut run) {
                return Err(format!("login{which}: {}", hide(&e, &run)));
            }
            resp = Some(r);
        }
        let resp = resp.ok_or("login has no steps")?;
        let token = a.token_from(&resp).ok_or_else(|| {
            let mut all = self.secrets.clone();
            all.extend(a.vault.values(&a.adapter));
            redact(
                &format!(
                    "login answered {}, but not with a token where the manifest's token says{}",
                    resp.status,
                    crate::auth::shape(&resp)
                ),
                &all,
            )
        })?;
        a.keep(token.clone())?;
        // Said once the token is kept, so "signed in" is never early.
        (self.sink)(Event::Auth {
            what: format!("login signed in to {first} in {} steps", steps.len()),
            status: resp.status,
            ms: began.elapsed().as_millis() as u64,
        });
        Ok(token)
    }

    fn allowed(&self, url: &str) -> Result<Url, String> {
        let u = Url::parse(url).map_err(|e| format!("bad url {url}: {e}"))?;
        let host = u.host_str().unwrap_or("");
        // A manifest entry with a port names that port alone: how a test
        // site on loopback is reached, over plain http since nothing on the
        // network can see it.
        let host_port = u.port().map(|p| format!("{host}:{p}"));
        let named = |h: &String| h == host || Some(h) == host_port.as_ref();
        let loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]");
        match u.scheme() {
            "https" => {}
            "http"
                if loopback
                    && host_port
                        .as_ref()
                        .is_some_and(|hp| self.any_host || self.manifest.hosts.contains(hp)) => {}
            other => {
                return Err(format!(
                    "only https is allowed, not {other}, except to a loopback host:port the manifest names"
                ));
            }
        }
        if !self.any_host && !self.manifest.hosts.iter().any(named) {
            return Err(format!(
                "host {host} is not in the {} adapter's manifest",
                self.manifest.name
            ));
        }
        Ok(u)
    }

    /// Whether the manifest's `only` lets a script make this request.
    fn may(&self, method: &str, url: &Url) -> Result<(), String> {
        if self.only.is_empty() || covers(&self.only, method, url) {
            Ok(())
        } else {
            Err(format!(
                "the {} connector doesn't make {method} {} requests",
                self.manifest.name,
                url.path()
            ))
        }
    }

    async fn http(&self, args: Json) -> Result<Json, String> {
        let mut req = HttpRequest {
            method: args["method"]
                .as_str()
                .unwrap_or("GET")
                .to_ascii_uppercase(),
            url: args["url"]
                .as_str()
                .ok_or("http.send needs a url")?
                .to_string(),
            headers: headers_of(&args["headers"]),
            body: match &args["body"] {
                Json::Null => None,
                Json::String(s) => Some(s.clone()),
                other => Some(other.to_string()),
            },
        };
        let mut hops = 0;
        let mut renewed = false;
        loop {
            if hops > MAX_REDIRECTS {
                return Err(format!("http.send: more than {MAX_REDIRECTS} redirects"));
            }
            let checked = self
                .allowed(&req.url)
                .and_then(|u| self.may(&req.method, &u).map(|()| u));
            let url = match checked {
                Ok(u) => u,
                Err(why) => {
                    (self.sink)(Event::Denied {
                        method: req.method.clone(),
                        url: self.redact(&req.url),
                        why: why.clone(),
                    });
                    return Err(format!("http.send: {why}"));
                }
            };
            // Asked once: a redirect that keeps the method repeats a write
            // someone already allowed.
            if hops == 0
                && !renewed
                && self.is_write(&req, &url)
                && let Err(why) = self.confirm_write(&req, &url).await
            {
                (self.sink)(Event::Denied {
                    method: req.method.clone(),
                    url: self.redact(&req.url),
                    why: why.clone(),
                });
                return Err(format!("http.send: {why}"));
            }
            // The token goes on the wire, never into `req`, which the script built.
            let mut wire = req.clone();
            let mut token = None;
            let auth = self.auth.as_ref().filter(|_| !self.signed_out);
            if let Some(a) = auth {
                let t = match a.token() {
                    Some(t) => Some(t),
                    // Signed out of a site with no login to replay: public
                    // data still works, and sign_in is how to get the rest.
                    None if !a.recipe.replays() => None,
                    None => Some(
                        self.login(a, None)
                            .await
                            .map_err(|e| format!("http.send: {e}"))?,
                    ),
                };
                if let Some(t) = &t {
                    a.apply(&mut wire, t);
                }
                token = t;
            }
            let started = Instant::now();
            let resp = self
                .net
                .send(&wire)
                .await
                .map_err(|e| format!("http.send: {}", self.redact(&e)))?;
            if let Some(a) = auth
                && !renewed
                && a.recipe.replays()
                && a.recipe.renew.contains(&resp.status)
            {
                (self.sink)(Event::Auth {
                    what: "token expired".into(),
                    status: resp.status,
                    ms: started.elapsed().as_millis() as u64,
                });
                self.login(a, token.as_deref())
                    .await
                    .map_err(|e| format!("http.send: {e}"))?;
                renewed = true;
                continue;
            }
            let body = self.redact(&resp.body);
            (self.sink)(Event::Http {
                method: req.method.clone(),
                host: url.host_str().unwrap_or("").to_string(),
                path: self.redact(url.path()),
                status: resp.status,
                ms: started.elapsed().as_millis() as u64,
                request_body: req.body.as_deref().map(|b| self.redact(b)),
                response_body: body.clone(),
            });
            let location = resp
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("location"))
                .map(|(_, v)| v.clone());
            let follow = args["follow"] != false;
            if let (300..=399, Some(loc), true) = (resp.status, location, follow) {
                let next = url
                    .join(&loc)
                    .map_err(|e| format!("http.send: bad redirect {loc}: {e}"))?;
                if next.host_str() != url.host_str() {
                    req.headers
                        .retain(|(k, _)| !PRIVATE.iter().any(|p| k.eq_ignore_ascii_case(p)));
                }
                if resp.status == 303
                    || ((resp.status == 301 || resp.status == 302) && req.method == "POST")
                {
                    req.method = "GET".into();
                    req.body = None;
                }
                req.url = next.to_string();
                hops += 1;
                continue;
            }
            let mut headers = serde_json::Map::new();
            for (k, v) in &resp.headers {
                let k = k.to_ascii_lowercase();
                if !HIDDEN.contains(&k.as_str()) {
                    headers.insert(k, Json::String(self.redact(v)));
                }
            }
            return Ok(json!({"status": resp.status, "headers": headers, "body": body}));
        }
    }
}

impl Connect {
    async fn command(&self, args: Json) -> Result<Json, String> {
        let name = args["command"]
            .as_str()
            .ok_or("cli.run needs the name of one of the manifest's commands")?;
        let Some(cmd) = self.manifest.commands.get(name) else {
            let why = format!(
                "no command {name} in the {} adapter's manifest",
                self.manifest.name
            );
            (self.sink)(Event::Denied {
                method: "RUN".into(),
                url: name.into(),
                why: why.clone(),
            });
            return Err(format!("cli.run: {why}"));
        };
        let (argv, stdin) = cmd
            .prepare(&args["args"])
            .map_err(|e| format!("{name}: {e}"))?;
        if cmd.write {
            let line = self.redact(&argv.join(" "));
            let what = if line.len() > 160 {
                let mut end = 160;
                while !line.is_char_boundary(end) {
                    end -= 1;
                }
                format!("{}...", &line[..end])
            } else {
                line
            };
            if let Err(why) = self.confirm_write_what(&what).await {
                (self.sink)(Event::Denied {
                    method: "RUN".into(),
                    url: what,
                    why: why.clone(),
                });
                return Err(format!("cli.run: {why}"));
            }
        }
        let started = Instant::now();
        let r = self
            .net
            .run_stdin(&argv, stdin.as_deref().map(str::as_bytes))
            .await
            .map_err(|e| format!("{name}: {}", self.redact(&e)))?;
        let exit = Exit {
            code: r.code,
            stdout: self.redact(&r.stdout),
            stderr: self.redact(&r.stderr),
        };
        (self.sink)(Event::Run {
            argv: argv.iter().map(|a| self.redact(a)).collect(),
            code: exit.code,
            ms: started.elapsed().as_millis() as u64,
            stdout: exit.stdout.clone(),
            stderr: exit.stderr.clone(),
        });
        Ok(json!(exit))
    }
}

#[async_trait]
impl HostFns for Connect {
    fn waited(&self) -> Duration {
        let w = self.waited.lock().unwrap();
        w.0 + w.1.map_or(Duration::ZERO, |since| since.elapsed())
    }
    async fn call(&self, name: &str, args: Json) -> Result<Json, String> {
        match name {
            "http.send" => self.http(args).await,
            "cli.run" => self.command(args).await,
            "sleep" => {
                let ms = args["ms"].as_u64().unwrap_or(0);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok(Json::Null)
            }
            "now" => Ok(json!((self.clock)())),
            "kv.get" => {
                let key = args["key"].as_str().ok_or("kv.get needs a string key")?;
                (self.sink)(Event::Kv {
                    op: "get",
                    key: key.to_string(),
                });
                Ok(self
                    .kv
                    .get(&format!("{}/{key}", self.manifest.name))
                    .unwrap_or(Json::Null))
            }
            "kv.set" => {
                let key = args["key"].as_str().ok_or("kv.set needs a string key")?;
                (self.sink)(Event::Kv {
                    op: "set",
                    key: key.to_string(),
                });
                self.kv.set(
                    &format!("{}/{key}", self.manifest.name),
                    args["value"].clone(),
                );
                Ok(Json::Null)
            }
            "log" => {
                let level = args["level"].as_str().unwrap_or("info").to_string();
                let msg = self.redact(args["msg"].as_str().unwrap_or(""));
                (self.sink)(Event::Log { level, msg });
                Ok(Json::Null)
            }
            _ => Err(format!("no host function {name}")),
        }
    }
}

/// Whether one of `list`'s `METHOD /path` entries names this request,
/// where a path that ends in `*` covers what it begins.
fn covers(list: &[String], method: &str, url: &Url) -> bool {
    list.iter().any(|o| {
        let (m, path) = o.split_once(' ').unwrap_or(("GET", o));
        m == method
            && match path.strip_suffix('*') {
                Some(start) => url.path().starts_with(start),
                None => url.path() == path,
            }
    })
}

/// Whether a GraphQL request only reads: `text` is its body (one request
/// or a batch) or a document.  None when it isn't GraphQL, or holds no
/// document to judge by, as one the server keeps by hash doesn't.
fn graphql_reads(text: &str) -> Option<bool> {
    let doc = |d: &str| {
        let (mut depth, mut reads, mut found) = (0usize, true, false);
        // Strings and comments can hold braces and the word itself.
        let mut clean = String::new();
        let mut chars = d.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '#' => while chars.next_if(|&n| n != '\n').is_some() {},
                '"' => {
                    while let Some(n) = chars.next() {
                        match n {
                            '\\' => drop(chars.next()),
                            '"' => break,
                            _ => {}
                        }
                    }
                    clean.push(' ');
                }
                _ => clean.push(c),
            }
        }
        for word in clean
            .replace('{', " { ")
            .replace('}', " } ")
            .replace('(', " ( ")
            .split_whitespace()
        {
            match word {
                "{" => {
                    found |= depth == 0;
                    depth += 1;
                }
                "}" => depth = depth.saturating_sub(1),
                "mutation" | "subscription" if depth == 0 => reads = false,
                _ => {}
            }
        }
        found.then_some(reads)
    };
    let one = |v: &Json| v.get("query").and_then(Json::as_str).and_then(doc);
    match serde_json::from_str::<Json>(text) {
        Ok(Json::Array(batch)) if !batch.is_empty() => {
            let each: Option<Vec<bool>> = batch.iter().map(one).collect();
            each.map(|e| e.iter().all(|r| *r))
        }
        Ok(v @ Json::Object(_)) => one(&v),
        Ok(_) => None,
        Err(_) => doc(text),
    }
}

fn headers_of(v: &Json) -> Vec<(String, String)> {
    match v {
        Json::Object(m) => m
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.as_str().map_or_else(|| v.to_string(), str::to_string),
                )
            })
            .collect(),
        _ => Vec::new(),
    }
}

pub fn redact(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    // A vault can hold a flag (a cookie's `1`, an old capture's `true`);
    // blanking each would break the JSON around it and hide nothing.
    let flag = |s: &str| s.len() < 4 || matches!(s, "true" | "false" | "null");
    for s in secrets.iter().filter(|s| !flag(s)) {
        if out.contains(s.as_str()) {
            out = out.replace(s.as_str(), REDACTED);
        }
    }
    out
}
