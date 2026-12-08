//! Auth the harness runs for a script (rule 28).  An adapter's manifest
//! says how to log in, where the token comes from and how to send it; the
//! values live in a [`Vault`].  A script never sees a credential or a token,
//! and never asks for one: `Connect` logs in when it has no token, adds the
//! token to each request to the adapter's hosts, and logs in again and
//! retries when a response says the token has expired.
//!
//! Placeholders (`{{cred:password}}`) are filled only in the login request,
//! never in a script's own.
//!
//! A sign-in that takes several requests, such as OAuth's authorization
//! code flow, lists them as `steps`.  Each step can `take` values from its
//! response (a JSON path, a cookie, a header, a query parameter of the
//! redirect it answers with, or a hidden form input) for later steps to use
//! as `{{name}}`.  The harness makes `{{pkce:verifier}}`,
//! `{{pkce:challenge}}` (S256) and any `{{random:name}}` itself, carries
//! cookies from step to step, and takes the token from the last response.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::connect::{HttpRequest, HttpResponse};

/// Where an adapter's secrets live, by name: `cred:password`,
/// `secret:cookie.sid`, `token`.
pub trait Vault: Send + Sync {
    fn get(&self, adapter: &str, name: &str) -> Option<String>;
    fn set(&self, adapter: &str, name: &str, value: &str) -> Result<(), String>;
    /// Every value held for `adapter`, so each can be redacted.
    fn values(&self, adapter: &str) -> Vec<String>;
}

/// For tests.
#[derive(Default)]
pub struct MemVault(Mutex<BTreeMap<(String, String), String>>);

impl Vault for MemVault {
    fn get(&self, adapter: &str, name: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .get(&(adapter.into(), name.into()))
            .cloned()
    }
    fn set(&self, adapter: &str, name: &str, value: &str) -> Result<(), String> {
        self.0
            .lock()
            .unwrap()
            .insert((adapter.into(), name.into()), value.into());
        Ok(())
    }
    fn values(&self, adapter: &str) -> Vec<String> {
        let m = self.0.lock().unwrap();
        m.iter()
            .filter(|((a, _), _)| a == adapter)
            .map(|(_, v)| v.clone())
            .collect()
    }
}

/// A JSON file only its owner can read, for machines with no keychain.
pub struct FileVault {
    path: PathBuf,
    lock: Mutex<()>,
}

type Entries = BTreeMap<String, BTreeMap<String, String>>;

impl FileVault {
    pub fn new(path: impl Into<PathBuf>) -> FileVault {
        FileVault {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    fn read(&self) -> Entries {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn write(&self, all: &Entries) -> Result<(), String> {
        let err = |e: std::io::Error| format!("{}: {e}", self.path.display());
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(err)?;
        }
        let tmp = self.path.with_extension("tmp");
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let text = serde_json::to_string_pretty(all).map_err(|e| e.to_string())?;
        std::io::Write::write_all(&mut opts.open(&tmp).map_err(err)?, text.as_bytes())
            .map_err(err)?;
        std::fs::rename(&tmp, &self.path).map_err(err)
    }
}

impl Vault for FileVault {
    fn get(&self, adapter: &str, name: &str) -> Option<String> {
        let _g = self.lock.lock().unwrap();
        self.read().get(adapter)?.get(name).cloned()
    }
    fn set(&self, adapter: &str, name: &str, value: &str) -> Result<(), String> {
        let _g = self.lock.lock().unwrap();
        let mut all = self.read();
        all.entry(adapter.into())
            .or_default()
            .insert(name.into(), value.into());
        self.write(&all)
    }
    fn values(&self, adapter: &str) -> Vec<String> {
        let _g = self.lock.lock().unwrap();
        self.read()
            .get(adapter)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }
}

/// The macOS keychain: one generic password per (adapter, name), under the
/// service `thumbs:<adapter>`, and an entry listing the names, since the
/// keychain can't list a service's accounts without prompting.
#[cfg(target_os = "macos")]
pub struct KeychainVault;

/// How long a keychain read may wait, on a dialog the user answers.
#[cfg(target_os = "macos")]
const KEYCHAIN_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Keychain reads still waiting, by service and account, so a second read of
/// the same item joins the first instead of raising a second dialog.
#[cfg(target_os = "macos")]
type Slot = std::sync::Arc<(std::sync::Mutex<Option<Option<String>>>, std::sync::Condvar)>;

#[cfg(target_os = "macos")]
static WAITING: std::sync::Mutex<Vec<((String, String), Slot)>> = std::sync::Mutex::new(Vec::new());

#[cfg(target_os = "macos")]
impl KeychainVault {
    const NAMES: &'static str = "_names";

    fn names(adapter: &str) -> Vec<String> {
        Self::read(&format!("thumbs:{adapter}"), Self::NAMES)
            .and_then(|b| serde_json::from_str(&b).ok())
            .unwrap_or_default()
    }

    /// A read can wait on a dialog asking the user to allow it, or never
    /// answer where the keychain is out of reach: don't hang the harness.
    /// While one read waits on a dialog, others give up after a moment
    /// rather than a minute each.
    fn read(service: &str, account: &str) -> Option<String> {
        let key = (service.to_string(), account.to_string());
        let (slot, stuck) = {
            let mut w = WAITING.lock().unwrap_or_else(|e| e.into_inner());
            let stuck = !w.is_empty();
            match w.iter().find(|(k, _)| *k == key) {
                Some((_, s)) => (s.clone(), stuck),
                None => {
                    let slot: Slot = Default::default();
                    w.push((key.clone(), slot.clone()));
                    let (s, k) = (slot.clone(), key.clone());
                    std::thread::spawn(move || {
                        let got = security_framework::passwords::get_generic_password(&k.0, &k.1)
                            .ok()
                            .and_then(|b| String::from_utf8(b).ok());
                        WAITING
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .retain(|(kk, _)| *kk != k);
                        let (m, c) = &*s;
                        *m.lock().unwrap_or_else(|e| e.into_inner()) = Some(got);
                        c.notify_all();
                    });
                    (slot, stuck)
                }
            }
        };
        let wait = if stuck {
            KEYCHAIN_BLOCKED
        } else {
            KEYCHAIN_WAIT
        };
        let (m, c) = &*slot;
        let got = c
            .wait_timeout_while(m.lock().unwrap_or_else(|e| e.into_inner()), wait, |v| {
                v.is_none()
            })
            .unwrap_or_else(|e| e.into_inner())
            .0
            .clone();
        match got {
            Some(v) => v,
            None => {
                eprintln!(
                    "thumbs: the keychain didn't answer for {service} {account} in {}s; \
                     allow thumbs in the keychain dialog, or check the keychain is unlocked",
                    wait.as_secs()
                );
                None
            }
        }
    }
}

/// How long a read waits while another is already stuck on a dialog.
#[cfg(target_os = "macos")]
const KEYCHAIN_BLOCKED: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(target_os = "macos")]
impl Vault for KeychainVault {
    fn get(&self, adapter: &str, name: &str) -> Option<String> {
        Self::read(&format!("thumbs:{adapter}"), name)
    }
    fn set(&self, adapter: &str, name: &str, value: &str) -> Result<(), String> {
        let service = format!("thumbs:{adapter}");
        security_framework::passwords::set_generic_password(&service, name, value.as_bytes())
            .map_err(|e| format!("keychain: {e}"))?;
        let mut names = Self::names(adapter);
        if !names.iter().any(|n| n == name) {
            names.push(name.into());
            let list = serde_json::to_vec(&names).map_err(|e| e.to_string())?;
            security_framework::passwords::set_generic_password(&service, Self::NAMES, &list)
                .map_err(|e| format!("keychain: {e}"))?;
        }
        Ok(())
    }
    fn values(&self, adapter: &str) -> Vec<String> {
        // The names thumbs kept, and the ones a person adds by hand with
        // `security add-generic-password`, which no list records.
        let mut names = Self::names(adapter);
        for n in COMMON {
            if !names.iter().any(|k| k == n) {
                names.push(n.to_string());
            }
        }
        names.iter().filter_map(|n| self.get(adapter, n)).collect()
    }
}

/// Names a person may store by hand for a connection: hidden from traces
/// even when no list of names records them.
pub const COMMON: &[&str] = &[
    "cred:email",
    "cred:username",
    "cred:user",
    "cred:login",
    "cred:password",
    "token",
];

/// The keychain on macOS, else `~/.thumbs/vault.json`; `THUMBS_VAULT`
/// names a file to use instead.
pub fn default_vault(home: &std::path::Path) -> Arc<dyn Vault> {
    // A file instead, for a test or a node that can't reach the keychain.
    if let Some(path) = std::env::var_os("THUMBS_VAULT").filter(|p| !p.is_empty()) {
        return Arc::new(FileVault::new(PathBuf::from(path)));
    }
    #[cfg(target_os = "macos")]
    {
        let _ = home;
        Arc::new(KeychainVault)
    }
    #[cfg(not(target_os = "macos"))]
    Arc::new(FileVault::new(home.join(".thumbs/vault.json")))
}

/// How to log in, from the manifest's `auth` table.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Recipe {
    /// A login the harness replays with the account's secrets.  None when
    /// the token comes some other way, such as `device`.
    #[serde(default)]
    pub login: Option<Login>,
    /// A sign-in of several requests, run in order in place of `login`.
    #[serde(default, deserialize_with = "crate::adapter::list")]
    pub steps: Vec<Login>,
    /// Where the token is in the login's response (the last step's).
    #[serde(default)]
    pub token: Source,
    /// OAuth's device flow: the user approves a code on the site, in their
    /// own browser, and the harness keeps the token (RFC 8628).
    #[serde(default)]
    pub device: Option<Device>,
    /// How each request carries it; by default the way it came: a cookie
    /// as that cookie, anything else as `Authorization: Bearer`.
    #[serde(default)]
    pub send: Option<Carry>,
    /// Where the user makes a token by hand, for a site with neither a
    /// login nor a device flow: `sign_in` opens it and asks for the token.
    #[serde(default)]
    pub page: Option<String>,
    /// Statuses that mean the token has expired.
    #[serde(default = "renew", deserialize_with = "crate::adapter::list")]
    pub renew: Vec<u16>,
}

impl Recipe {
    /// Whether the harness signs in by replaying requests: a `login` or `steps`.
    pub fn replays(&self) -> bool {
        self.login.is_some() || !self.steps.is_empty()
    }
}

fn renew() -> Vec<u16> {
    vec![401]
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Device {
    pub code_url: String,
    pub token_url: String,
    pub client_id: String,
    #[serde(default)]
    pub scope: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Login {
    #[serde(default = "post")]
    pub method: String,
    pub url: String,
    #[serde(default, deserialize_with = "crate::adapter::map")]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<String>,
    /// Values this step's response gives later steps, by name.
    #[serde(default, deserialize_with = "crate::adapter::map")]
    pub take: BTreeMap<String, Source>,
}

fn post() -> String {
    "POST".into()
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Source {
    /// A dotted path into a JSON body, such as `auth.access_token`.
    #[serde(default)]
    pub json: Option<String>,
    #[serde(default)]
    pub cookie: Option<String>,
    #[serde(default)]
    pub header: Option<String>,
    /// A parameter in the query or fragment of the redirect's Location.
    #[serde(default)]
    pub query: Option<String>,
    /// The value of the HTML input with this name, such as a CSRF field.
    #[serde(default)]
    pub input: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Carry {
    #[serde(default)]
    pub header: Option<String>,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub cookie: Option<String>,
}

/// One adapter's auth: its recipe, its vault and the token in use.
pub struct Auth {
    pub adapter: String,
    pub recipe: Recipe,
    pub vault: Arc<dyn Vault>,
    token: Mutex<Option<String>>,
    /// One login at a time, so parallel branches that all see a 401 log in once.
    pub(crate) gate: tokio::sync::Mutex<()>,
}

impl Auth {
    pub fn new(adapter: &str, recipe: Recipe, vault: Arc<dyn Vault>) -> Auth {
        Auth {
            adapter: adapter.into(),
            recipe,
            vault,
            token: Mutex::new(None),
            gate: tokio::sync::Mutex::new(()),
        }
    }

    /// The token in use, from memory or the vault.
    pub fn token(&self) -> Option<String> {
        let mut t = self.token.lock().unwrap();
        if t.is_none() {
            *t = self.vault.get(&self.adapter, "token");
        }
        t.clone()
    }

    pub fn keep(&self, token: String) -> Result<(), String> {
        self.vault.set(&self.adapter, "token", &token)?;
        *self.token.lock().unwrap() = Some(token);
        Ok(())
    }

    /// Adds the token to `req`, replacing whatever the script put there.
    pub fn apply(&self, req: &mut HttpRequest, token: &str) {
        let send = self
            .recipe
            .send
            .clone()
            .unwrap_or_else(|| match &self.recipe.token.cookie {
                Some(c) => Carry {
                    cookie: Some(c.clone()),
                    ..Carry::default()
                },
                None => Carry {
                    header: Some("Authorization".into()),
                    prefix: "Bearer ".into(),
                    cookie: None,
                },
            });
        if let Some(h) = &send.header {
            req.headers.retain(|(k, _)| !k.eq_ignore_ascii_case(h));
            req.headers
                .push((h.clone(), format!("{}{token}", send.prefix)));
        }
        if let Some(c) = &send.cookie {
            let pair = format!("{c}={token}");
            match req
                .headers
                .iter_mut()
                .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
            {
                Some((_, v)) => *v = format!("{v}; {pair}"),
                None => req.headers.push(("Cookie".into(), pair)),
            }
        }
    }

    /// The requests a sign-in takes: its `steps`, or its one `login`.
    pub fn steps(&self) -> Result<Vec<Login>, String> {
        if !self.recipe.steps.is_empty() {
            return Ok(self.recipe.steps.clone());
        }
        match &self.recipe.login {
            Some(l) => Ok(vec![l.clone()]),
            None => Err(format!(
                "{} is not signed in: call sign_in with connection {}",
                self.adapter, self.adapter
            )),
        }
    }

    /// A fresh sign-in: the values the harness makes for it.
    pub fn start(&self) -> Result<Run, String> {
        let mut run = Run::default();
        let verifier = b64url(&random(32)?);
        let challenge = {
            use sha2::Digest;
            b64url(&sha2::Sha256::digest(verifier.as_bytes()))
        };
        run.vars.insert("pkce:verifier".into(), verifier);
        run.vars.insert("pkce:challenge".into(), challenge);
        for step in self.steps()? {
            let texts = [Some(&step.url), step.body.as_ref()]
                .into_iter()
                .flatten()
                .chain(step.headers.values());
            for t in texts {
                for name in placeholders(t) {
                    if name.starts_with("random:") && !run.vars.contains_key(name) {
                        run.vars.insert(name.to_string(), b64url(&random(16)?));
                    }
                }
            }
        }
        Ok(run)
    }

    /// The one login request, its placeholders filled from the vault.
    pub fn login_request(&self) -> Result<HttpRequest, String> {
        let steps = self.steps()?;
        self.request(&steps[0], &self.start()?)
    }

    /// A step's request, its placeholders filled from what earlier steps
    /// took, what the harness made, and the vault, and the cookies the
    /// sign-in has been given so far added.
    pub fn request(&self, l: &Login, run: &Run) -> Result<HttpRequest, String> {
        let json = l
            .body
            .as_deref()
            .is_some_and(|b| b.trim_start().starts_with('{'));
        let form = l
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.contains("urlencoded"));
        let fill = |text: &str, how: Fill| -> Result<String, String> {
            let mut out = String::new();
            let mut rest = text;
            while let Some(i) = rest.find("{{") {
                let Some(j) = rest[i..].find("}}") else { break };
                let name = rest[i + 2..i + j].trim();
                let value = run
                    .vars
                    .get(name)
                    .cloned()
                    .or_else(|| self.vault.get(&self.adapter, name))
                    .ok_or_else(|| {
                        if name.starts_with("cred:") || name.starts_with("secret:") {
                            format!(
                                "no {name} for {} in the vault: teach it the site again",
                                self.adapter
                            )
                        } else {
                            format!(
                                "no {name} for {}: no earlier step takes it, and the vault has none",
                                self.adapter
                            )
                        }
                    })?;
                out.push_str(&rest[..i]);
                out.push_str(&match how {
                    Fill::Raw => value,
                    Fill::Json => {
                        // The quoted string, without its own two quotes.
                        let q = serde_json::to_string(&value).map_err(|e| e.to_string())?;
                        q[1..q.len() - 1].to_string()
                    }
                    Fill::Form => encode(&value),
                });
                rest = &rest[i + j + 2..];
            }
            out.push_str(rest);
            Ok(out)
        };
        let body_how = if json {
            Fill::Json
        } else if form {
            Fill::Form
        } else {
            Fill::Raw
        };
        let url = fill(&l.url, Fill::Form)?;
        let mut headers: Vec<(String, String)> = l
            .headers
            .iter()
            .map(|(k, v)| Ok((k.clone(), fill(v, Fill::Raw)?)))
            .collect::<Result<_, String>>()?;
        let jar = run.cookies_for(&url);
        if !jar.is_empty() {
            match headers
                .iter_mut()
                .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
            {
                Some((_, v)) => *v = format!("{v}; {jar}"),
                None => headers.push(("Cookie".into(), jar)),
            }
        }
        Ok(HttpRequest {
            method: l.method.to_ascii_uppercase(),
            url,
            headers,
            body: l.body.as_deref().map(|b| fill(b, body_how)).transpose()?,
        })
    }

    /// Keeps what a step's response gives: its cookies, and each value
    /// the step takes.  Errs naming the first value it could not find.
    pub fn take(
        &self,
        l: &Login,
        url: &str,
        resp: &HttpResponse,
        run: &mut Run,
    ) -> Result<(), String> {
        run.keep_cookies(url, resp);
        for (name, from) in &l.take {
            let v = read(from, resp).ok_or_else(|| {
                format!(
                    "the response to {} {} has no {name} where the manifest says ({}); it answered {}{}",
                    l.method.to_ascii_uppercase(),
                    l.url.split('?').next().unwrap_or(""),
                    describe(from),
                    resp.status,
                    shape(resp)
                )
            })?;
            run.vars.insert(name.clone(), v);
        }
        Ok(())
    }

    /// The token in a login's response.
    pub fn token_from(&self, resp: &HttpResponse) -> Option<String> {
        read(&self.recipe.token, resp)
    }
}

/// What one sign-in has made and been given so far.  Its values are as
/// secret as the token: they are never shown or kept.
#[derive(Default)]
pub struct Run {
    pub vars: BTreeMap<String, String>,
    /// (domain, name, value)
    jar: Vec<(String, String, String)>,
}

impl Run {
    /// Every value, so errors can hide them.
    pub fn values(&self) -> Vec<String> {
        self.vars
            .values()
            .cloned()
            .chain(self.jar.iter().map(|(_, _, v)| v.clone()))
            .collect()
    }

    fn keep_cookies(&mut self, url: &str, resp: &HttpResponse) {
        let host = host_of(url);
        for (_, v) in resp
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
        {
            let mut parts = v.split(';');
            let Some((n, val)) = parts.next().and_then(|p| p.split_once('=')) else {
                continue;
            };
            let domain = parts
                .filter_map(|a| a.split_once('='))
                .find(|(k, _)| k.trim().eq_ignore_ascii_case("domain"))
                .map(|(_, d)| d.trim().trim_start_matches('.').to_ascii_lowercase())
                .unwrap_or_else(|| host.clone());
            let (n, val) = (n.trim().to_string(), val.trim().to_string());
            self.jar.retain(|(d, k, _)| !(d == &domain && k == &n));
            if !val.is_empty() {
                self.jar.push((domain, n, val));
            }
        }
    }

    fn cookies_for(&self, url: &str) -> String {
        let host = host_of(url);
        self.jar
            .iter()
            .filter(|(d, _, _)| host == *d || host.ends_with(&format!(".{d}")))
            .map(|(_, n, v)| format!("{n}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

fn host_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default()
}

/// The names of the `{{placeholders}}` in `text`.
fn placeholders(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("{{") {
        let Some(j) = rest[i..].find("}}") else { break };
        out.push(rest[i + 2..i + j].trim());
        rest = &rest[i + j + 2..];
    }
    out
}

/// What a response holds, without its values: its JSON's top-level keys,
/// any short status or error it gives, and where it redirects.
pub fn shape(resp: &HttpResponse) -> String {
    let mut out = String::new();
    if let Some((_, loc)) = resp
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("location"))
    {
        out.push_str(&format!(
            ", redirecting to {}",
            loc.split(['?', '#']).next().unwrap_or("")
        ));
    }
    if let Ok(Json::Object(m)) = serde_json::from_str::<Json>(&resp.body) {
        let keys: Vec<&str> = m.keys().map(String::as_str).take(20).collect();
        out.push_str(&format!(" with keys {}", keys.join(", ")));
        for k in [
            "status",
            "error",
            "error_description",
            "errorSummary",
            "message",
        ] {
            if let Some(Json::String(v)) = m.get(k)
                && v.len() <= 80
            {
                out.push_str(&format!("; {k}: {v}"));
            }
        }
    }
    out
}

fn describe(from: &Source) -> String {
    [
        from.json.as_ref().map(|v| format!("json {v}")),
        from.cookie.as_ref().map(|v| format!("cookie {v}")),
        from.header.as_ref().map(|v| format!("header {v}")),
        from.query.as_ref().map(|v| format!("query {v}")),
        from.input.as_ref().map(|v| format!("input {v}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(", ")
}

/// The value `from` names in `resp`.
pub fn read(from: &Source, resp: &HttpResponse) -> Option<String> {
    let header = |name: &str| {
        resp.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    if let Some(c) = &from.cookie {
        return resp
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .find_map(|(_, v)| {
                let (n, val) = v.split(';').next()?.split_once('=')?;
                (n.trim() == c).then(|| val.trim().to_string())
            });
    }
    if let Some(h) = &from.header {
        return header(h);
    }
    if let Some(q) = &from.query {
        let loc = header("location")?;
        let u = reqwest::Url::parse("https://base.invalid/")
            .ok()?
            .join(&loc)
            .ok()?;
        let in_query = u
            .query_pairs()
            .find(|(k, _)| k == q)
            .map(|(_, v)| v.into_owned());
        return in_query.or_else(|| {
            let frag = u.fragment()?;
            url_pairs(frag).find(|(k, _)| k == q).map(|(_, v)| v)
        });
    }
    if let Some(name) = &from.input {
        return input(&resp.body, name);
    }
    let path = from.json.as_deref()?;
    let mut v: Json = serde_json::from_str(&resp.body).ok()?;
    for part in path.split('.') {
        v = match &v {
            Json::Array(a) => a.get(part.parse::<usize>().ok()?)?.clone(),
            _ => v.get(part)?.clone(),
        };
    }
    match v {
        Json::String(s) => Some(s),
        Json::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn url_pairs(s: &str) -> impl Iterator<Item = (String, String)> + '_ {
    reqwest::Url::parse(&format!("https://base.invalid/?{s}"))
        .map(|u| {
            u.query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .into_iter()
}

/// The value of the `<input>` named `name` in an HTML page.
fn input(html: &str, name: &str) -> Option<String> {
    let mut rest = html;
    while let Some(i) = rest.find("<input") {
        let tag_end = rest[i..].find('>').map(|j| i + j)?;
        let tag = &rest[i..tag_end];
        if attr(tag, "name").as_deref() == Some(name) {
            return Some(unescape(&attr(tag, "value").unwrap_or_default()));
        }
        rest = &rest[tag_end..];
    }
    None
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(&format!("{name}=")) {
        let at = from + i;
        from = at + name.len() + 1;
        let before = lower[..at].chars().last();
        if !before.is_some_and(char::is_whitespace) {
            continue;
        }
        let rest = &tag[from..];
        let quote = rest.chars().next()?;
        return Some(if quote == '"' || quote == '\'' {
            rest[1..].split(quote).next()?.to_string()
        } else {
            rest.split(|c: char| c.is_whitespace() || c == '/')
                .next()?
                .to_string()
        });
    }
    None
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&#x2F;", "/")
        .replace("&#x3D;", "=")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn random(n: usize) -> Result<Vec<u8>, String> {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).map_err(|e| format!("no randomness for the sign-in: {e}"))?;
    Ok(b)
}

/// Base64url without padding, as PKCE wants.
pub(crate) fn b64url(bytes: &[u8]) -> String {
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

#[derive(Clone, Copy)]
enum Fill {
    Raw,
    Json,
    Form,
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
