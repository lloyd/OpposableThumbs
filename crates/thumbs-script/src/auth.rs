//! Auth the harness runs for a script (rule 28).  An adapter's manifest
//! says how to log in, where the token comes from and how to send it; the
//! values live in a [`Vault`].  A script never sees a credential or a token,
//! and never asks for one: `Connect` logs in when it has no token, adds the
//! token to each request to the adapter's hosts, and logs in again and
//! retries when a response says the token has expired.
//!
//! Placeholders (`{{cred:password}}`) are filled only in the login request,
//! never in a script's own.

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

#[cfg(target_os = "macos")]
impl KeychainVault {
    const NAMES: &'static str = "_names";

    fn names(adapter: &str) -> Vec<String> {
        security_framework::passwords::get_generic_password(
            &format!("thumbs:{adapter}"),
            Self::NAMES,
        )
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
    }
}

#[cfg(target_os = "macos")]
impl Vault for KeychainVault {
    fn get(&self, adapter: &str, name: &str) -> Option<String> {
        let b =
            security_framework::passwords::get_generic_password(&format!("thumbs:{adapter}"), name)
                .ok()?;
        String::from_utf8(b).ok()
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
        Self::names(adapter)
            .iter()
            .filter_map(|n| self.get(adapter, n))
            .collect()
    }
}

/// The keychain on macOS, else `~/.thumbs/vault.json`.
pub fn default_vault(home: &std::path::Path) -> Arc<dyn Vault> {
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
    /// Where the token is in the login's response.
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

    /// The login request, its placeholders filled from the vault.
    pub fn login_request(&self) -> Result<HttpRequest, String> {
        let Some(l) = &self.recipe.login else {
            return Err(format!(
                "{} is not signed in: call sign_in with connection {}",
                self.adapter, self.adapter
            ));
        };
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
                let name = &rest[i + 2..i + j];
                let value = self.vault.get(&self.adapter, name).ok_or_else(|| {
                    format!(
                        "no {name} for {} in the vault: teach it the site again",
                        self.adapter
                    )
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
        Ok(HttpRequest {
            method: l.method.to_ascii_uppercase(),
            url: fill(&l.url, Fill::Form)?,
            headers: l
                .headers
                .iter()
                .map(|(k, v)| Ok((k.clone(), fill(v, Fill::Raw)?)))
                .collect::<Result<_, String>>()?,
            body: l.body.as_deref().map(|b| fill(b, body_how)).transpose()?,
        })
    }

    /// The token in a login's response.
    pub fn token_from(&self, resp: &HttpResponse) -> Option<String> {
        let from = &self.recipe.token;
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
            return resp
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(h))
                .map(|(_, v)| v.clone());
        }
        let path = from.json.as_deref()?;
        let mut v: Json = serde_json::from_str(&resp.body).ok()?;
        for part in path.split('.') {
            v = v.get(part)?.clone();
        }
        match v {
            Json::String(s) => Some(s),
            Json::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }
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
