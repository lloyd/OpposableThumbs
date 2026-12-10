//! The host functions an adapter's scripts call, behind its manifest (rule
//! 28).  Requests go only to the manifest's hosts, redirects included.
//! Responses lose their cookies and auth echoes, and every known secret value
//! is redacted before a script, a trace or a fixture sees it.

use std::collections::HashMap;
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

/// One network round trip, with no redirects followed: `Connect` follows
/// them itself, so it can check each hop.
#[async_trait]
pub trait Net: Send + Sync {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String>;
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
        let ok = self.only.is_empty()
            || self.only.iter().any(|o| {
                let (m, path) = o.split_once(' ').unwrap_or(("GET", o));
                m == method
                    && match path.strip_suffix('*') {
                        Some(start) => url.path().starts_with(start),
                        None => url.path() == path,
                    }
            });
        if ok {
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

#[async_trait]
impl HostFns for Connect {
    async fn call(&self, name: &str, args: Json) -> Result<Json, String> {
        match name {
            "http.send" => self.http(args).await,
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
