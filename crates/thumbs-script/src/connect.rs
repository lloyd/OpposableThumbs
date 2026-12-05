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
        }
    }

    fn redact(&self, text: &str) -> String {
        redact(text, &self.secrets)
    }

    fn allowed(&self, url: &str) -> Result<Url, String> {
        let u = Url::parse(url).map_err(|e| format!("bad url {url}: {e}"))?;
        if u.scheme() != "https" {
            return Err(format!("only https is allowed, not {}", u.scheme()));
        }
        let host = u.host_str().unwrap_or("");
        if !self.manifest.hosts.iter().any(|h| h == host) {
            return Err(format!(
                "host {host} is not in the {} adapter's manifest",
                self.manifest.name
            ));
        }
        Ok(u)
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
        for _ in 0..=MAX_REDIRECTS {
            let url = match self.allowed(&req.url) {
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
            let started = Instant::now();
            let resp = self
                .net
                .send(&req)
                .await
                .map_err(|e| format!("http.send: {}", self.redact(&e)))?;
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
            if let (300..=399, Some(loc)) = (resp.status, location) {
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
        Err(format!("http.send: more than {MAX_REDIRECTS} redirects"))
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
    for s in secrets.iter().filter(|s| !s.is_empty()) {
        if out.contains(s.as_str()) {
            out = out.replace(s.as_str(), REDACTED);
        }
    }
    out
}
