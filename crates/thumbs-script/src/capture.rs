//! Captures: the API traffic of a browser session, sent by the teaching
//! extension one exchange at a time (`capture.put`), kept for the builder.
//!
//! Secrets leave an exchange before anything keeps it (rule 28).  A login's
//! email and password become `{{cred:email}}` and `{{cred:password}}`; auth
//! headers, cookies, tokens in bodies and queries, and anything shaped like
//! a JWT become `{{secret:NAME}}`.  A value taken once is replaced wherever
//! it shows up again in the capture.  The values themselves go to `Taken`,
//! for the keychain, and never to disk.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

/// A body longer than this is cut, since the builder reads shapes, not bulk.
pub const MAX_BODY: usize = 256 * 1024;

/// One request and its response, as the extension saw them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Exchange {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub status: u16,
    #[serde(default)]
    pub request_headers: Vec<(String, String)>,
    #[serde(default)]
    pub request_body: Option<String>,
    #[serde(default)]
    pub response_headers: Vec<(String, String)>,
    #[serde(default)]
    pub response_body: Option<String>,
    #[serde(default)]
    pub mime: String,
}

impl Exchange {
    /// A script the page loaded, which the extension names and doesn't send.
    pub fn is_script(&self) -> bool {
        self.method == "GET" && self.mime.contains("javascript") && self.response_body.is_none()
    }
}

/// What `capture.put` carries.
#[derive(Clone, Debug, Deserialize)]
pub struct Put {
    pub capture: String,
    pub exchange: Exchange,
}

/// Secrets taken out of a capture: what's between the braces of each
/// placeholder (`secret:cookie.sid`, `cred:password`), and its value.
pub type Taken = Vec<(String, String)>;

/// Key names that hold a secret, matched as a substring of the lowercased name.
const SECRET_KEYS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "jwt",
    "apikey",
    "api_key",
    "api-key",
    "session",
    "cookie",
    "csrf",
    "xsrf",
    "credential",
    "signature",
    "otp",
    "refresh",
];

/// Key names that hold the account name in a login.
const ACCOUNT_KEYS: &[&str] = &["email", "username", "user", "login", "userid", "user_id"];

/// Names that say where a request goes, never what proves who sent it.
const ROUTING_KEYS: &[&str] = &[
    "host",
    "origin",
    "referer",
    "authority",
    "author",
    "authors",
];

fn secret_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    // HTTP/2's pseudo-headers (`:authority`, `:path`) name the request itself.
    if k.starts_with(':') || ROUTING_KEYS.contains(&k.as_str()) {
        return false;
    }
    SECRET_KEYS.iter().any(|s| k.contains(s))
        || auth_word(&k)
        || k == "pass"
        || k == "pwd"
        || k == "key"
}

/// Whether `v`, under a key `secret_key` picked, could be a secret.  A flag, a
/// small number or a word about a token isn't one, and taking it would blank
/// that text out of every answer the adapter gets.
fn secret_value(k: &str, v: &str) -> bool {
    let k = k.to_ascii_lowercase();
    if k.starts_with("access-control-")
        || k == "www-authenticate"
        || [
            "_type",
            "type",
            "_class",
            "expires",
            "expires_in",
            "expires_at",
            "expiresin",
        ]
        .iter()
        .any(|e| k.ends_with(e))
    {
        return false;
    }
    if k == "key" {
        return v.len() >= 16 && !v.contains(char::is_whitespace);
    }
    let short = password_key(&k) || k.contains("otp");
    !matches!(v, "" | "true" | "false" | "null") && (short || v.len() >= 6)
}

/// "auth" as a word of the name (`auth`, `x-auth-token`, `authorization`,
/// `authToken`), not inside another word, so an `author` stays readable.
fn auth_word(k: &str) -> bool {
    k.contains("authoriz")
        || k.contains("authentic")
        || k.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| w == "auth" || w.starts_with("authtoken") || w.ends_with("auth"))
}

fn password_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    k.contains("password") || k.contains("passwd") || k == "pass" || k == "pwd"
}

fn account_key(k: &str) -> bool {
    ACCOUNT_KEYS.contains(&k.to_ascii_lowercase().as_str())
}

/// A JWT: three base64url parts, the first a JSON header.
fn jwt_like(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    let b64 = |p: &str| {
        !p.is_empty()
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    parts.len() == 3 && s.starts_with("eyJ") && parts.iter().all(|p| b64(p)) && s.len() >= 32
}

fn placeholder(name: &str) -> String {
    format!("{{{{{name}}}}}")
}

/// Takes the secrets out of exchanges, remembering every value it took so a
/// later exchange that repeats one is cleaned too.
#[derive(Default)]
pub struct Cleaner {
    known: Vec<(String, String)>,
}

impl Cleaner {
    /// Cleans `ex` in place and returns the secrets it took.
    pub fn clean(&mut self, ex: &mut Exchange) -> Taken {
        let mut taken = Taken::new();
        let login = ex
            .request_body
            .as_deref()
            .is_some_and(|b| body_has(b, password_key));
        if let Some(b) = ex.request_body.take() {
            ex.request_body = Some(self.body(&b, login, &mut taken));
        }
        if let Some(b) = ex.response_body.take() {
            ex.response_body = Some(if ex.mime.contains("html") {
                self.html(&b)
            } else {
                self.body(&b, false, &mut taken)
            });
        }
        ex.url = self.url(&ex.url, &mut taken);
        for (k, v) in ex
            .request_headers
            .iter_mut()
            .chain(ex.response_headers.iter_mut())
        {
            *v = self.header(k, v, &mut taken);
        }
        // A value seen before keeps the name of where it first came from, so
        // the builder sees the login's token is what goes in the header.
        let mut renames = Vec::new();
        taken.retain(|(name, v)| match self.known.iter().find(|(_, k)| k == v) {
            Some((first, _)) if first != name => {
                renames.push((placeholder(name), placeholder(first)));
                false
            }
            Some(_) => false,
            None => true,
        });
        let rename = |s: &mut String| {
            for (from, to) in &renames {
                if s.contains(from.as_str()) {
                    *s = s.replace(from.as_str(), to);
                }
            }
        };
        rename(&mut ex.url);
        for s in [&mut ex.request_body, &mut ex.response_body]
            .into_iter()
            .flatten()
        {
            rename(s);
        }
        for (_, v) in ex
            .request_headers
            .iter_mut()
            .chain(ex.response_headers.iter_mut())
        {
            rename(v);
        }
        // Anything taken from one place goes everywhere else it appears.
        self.known
            .extend(taken.iter().filter(|(_, v)| v.len() >= 6).cloned());
        self.known.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
        self.known.dedup_by(|a, b| a.1 == b.1);
        let sweep = |s: &mut String, known: &[(String, String)]| {
            for (name, v) in known {
                if s.contains(v.as_str()) {
                    *s = s.replace(v.as_str(), &placeholder(name));
                }
            }
        };
        sweep(&mut ex.url, &self.known);
        for s in [&mut ex.request_body, &mut ex.response_body]
            .into_iter()
            .flatten()
        {
            sweep(s, &self.known);
        }
        for (_, v) in ex
            .request_headers
            .iter_mut()
            .chain(ex.response_headers.iter_mut())
        {
            sweep(v, &self.known);
        }
        for s in [&mut ex.request_body, &mut ex.response_body]
            .into_iter()
            .flatten()
        {
            if s.len() > MAX_BODY {
                let mut end = MAX_BODY;
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                s.truncate(end);
                s.push_str("...[cut]");
            }
        }
        taken
    }

    fn header(&self, k: &str, v: &str, taken: &mut Taken) -> String {
        let lower = k.to_ascii_lowercase();
        match lower.as_str() {
            "cookie" => v
                .split(';')
                .map(|c| {
                    let c = c.trim();
                    match c.split_once('=') {
                        Some((n, val)) => {
                            let name = format!("secret:cookie.{n}");
                            taken.push((name.clone(), val.to_string()));
                            format!("{n}={}", placeholder(&name))
                        }
                        None => c.to_string(),
                    }
                })
                .collect::<Vec<_>>()
                .join("; "),
            "set-cookie" => {
                let (first, attrs) = v.split_once(';').unwrap_or((v, ""));
                let Some((n, val)) = first.split_once('=') else {
                    return v.to_string();
                };
                let name = format!("secret:cookie.{}", n.trim());
                taken.push((name.clone(), val.to_string()));
                let attrs = if attrs.is_empty() {
                    String::new()
                } else {
                    format!(";{attrs}")
                };
                format!("{}={}{attrs}", n.trim(), placeholder(&name))
            }
            _ if secret_key(&lower) && secret_value(&lower, v) => {
                // Keep the scheme, so the builder learns "Bearer".
                let (scheme, val) = match v.split_once(' ') {
                    Some((s, rest)) if lower.ends_with("authorization") => (format!("{s} "), rest),
                    _ => (String::new(), v),
                };
                let name = format!("secret:header.{lower}");
                taken.push((name.clone(), val.to_string()));
                format!("{scheme}{}", placeholder(&name))
            }
            _ if jwt_like(v) => {
                let name = format!("secret:header.{lower}");
                taken.push((name.clone(), v.to_string()));
                placeholder(&name)
            }
            _ => v.to_string(),
        }
    }

    fn url(&self, url: &str, taken: &mut Taken) -> String {
        let Some((base, query)) = url.split_once('?') else {
            return url.to_string();
        };
        let (query, frag) = query
            .split_once('#')
            .map_or((query, None), |(q, f)| (q, Some(f)));
        let q = query
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some((k, v)) if (secret_key(k) && secret_value(k, v)) || jwt_like(v) => {
                    let name = format!("secret:query.{k}");
                    taken.push((name.clone(), v.to_string()));
                    format!("{k}={}", placeholder(&name))
                }
                _ => pair.to_string(),
            })
            .collect::<Vec<_>>()
            .join("&");
        match frag {
            Some(f) => format!("{base}?{q}#{f}"),
            None => format!("{base}?{q}"),
        }
    }

    /// A page as the builder needs it: its markup and any JSON data it
    /// carries, without code, styles or the values of hidden fields.  Those
    /// change with each page, so nothing here goes to the vault.
    fn html(&self, b: &str) -> String {
        // Only ASCII changes case, so offsets in one hold in the other.
        let lower = b.to_ascii_lowercase();
        let mut out = String::new();
        let mut at = 0;
        while let Some(i) = lower[at..].find('<') {
            let tag = at + i;
            out.push_str(&b[at..tag]);
            let rest = &lower[tag..];
            let upto = |s: &str| rest.find(s).map_or(b.len(), |n| tag + n + s.len());
            if rest.starts_with("<!--") {
                at = upto("-->");
                continue;
            }
            let end = tag_end(b, tag);
            let name: String = rest[1..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            match name.as_str() {
                "script" if lower[tag..end].contains("json") => {
                    let close = upto("</script>");
                    let inner = b[end..close].len().saturating_sub("</script>".len());
                    if let Ok(mut v) = serde_json::from_str::<Json>(&b[end..end + inner]) {
                        walk(&mut v, "page", false, &mut Taken::new());
                        out.push_str(&format!("<script type=\"application/json\">{v}</script>"));
                    }
                    at = close;
                }
                "script" | "style" | "svg" | "noscript" => at = upto(&format!("</{name}>")),
                "meta" | "link" => at = end,
                _ => {
                    out.push_str(&self.tag(&b[tag..end], &name));
                    at = end;
                }
            }
        }
        out.push_str(&b[at..]);
        let mut lines: Vec<&str> = out.lines().map(str::trim).collect();
        lines.retain(|l| !l.is_empty());
        lines.join("\n")
    }

    /// One tag, with what could be a secret taken out of its attributes.
    fn tag(&self, tag: &str, name: &str) -> String {
        let lower = tag.to_ascii_lowercase();
        let hidden = name == "input" && (lower.contains("hidden") || lower.contains("password"));
        let mut out = String::new();
        let mut rest = tag;
        while let Some(eq) = rest.find('=') {
            let key = rest[..eq].trim_end();
            let key = &key[key
                .rfind([' ', '\t', '\n', '\r', '"', '\'', '/', '<'])
                .map_or(0, |n| n + 1)..];
            let key = key.to_ascii_lowercase();
            let value = rest[eq + 1..].trim_start();
            let start = rest.len() - value.len();
            let (open, len) = match value.chars().next() {
                Some(q @ ('"' | '\'')) => (1, value[1..].find(q).unwrap_or(value.len() - 1)),
                _ => (
                    0,
                    value
                        .find([' ', '\t', '\n', '\r', '>'])
                        .unwrap_or(value.len()),
                ),
            };
            let v = &value[open..open + len];
            out.push_str(&rest[..start + open]);
            let secret = (key == "value" && hidden) || (key != "name" && secret_key(&key));
            if secret || jwt_like(v) {
                out.push_str("{{hidden}}");
            } else if matches!(key.as_str(), "href" | "src" | "action") {
                out.push_str(&self.url(v, &mut Taken::new()));
            } else {
                out.push_str(v);
            }
            rest = &rest[start + open + len..];
        }
        out.push_str(rest);
        out
    }

    /// A JSON or form body, else left for the sweep.
    fn body(&self, b: &str, login: bool, taken: &mut Taken) -> String {
        if let Ok(mut v) = serde_json::from_str::<Json>(b) {
            walk(&mut v, "body", login, taken);
            return v.to_string();
        }
        if b.contains('=') && !b.contains(['{', '<', ' ', '\n']) {
            return b
                .split('&')
                .map(|pair| match pair.split_once('=') {
                    Some((k, v)) => match classify(k, v, &format!("body.{k}"), login) {
                        Some(name) => {
                            taken.push((name.clone(), url_decode(v)));
                            format!("{k}={}", placeholder(&name))
                        }
                        None if jwt_like(v) => {
                            let name = format!("secret:body.{k}");
                            taken.push((name.clone(), v.to_string()));
                            format!("{k}={}", placeholder(&name))
                        }
                        None => pair.to_string(),
                    },
                    None => pair.to_string(),
                })
                .collect::<Vec<_>>()
                .join("&");
        }
        b.to_string()
    }
}

/// Just past the tag that starts at `at`: a `>` outside quotes.
fn tag_end(b: &str, at: usize) -> usize {
    let mut quote = None;
    for (i, c) in b[at..].char_indices() {
        match (quote, c) {
            (None, '>') => return at + i + 1,
            (None, '"' | '\'') if b[..at + i].trim_end().ends_with('=') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            _ => {}
        }
    }
    b.len()
}

/// The placeholder for key `k` at `path` in a body, if its value is secret.
fn classify(k: &str, v: &str, path: &str, login: bool) -> Option<String> {
    if login && password_key(k) {
        Some("cred:password".into())
    } else if login && account_key(k) {
        Some("cred:email".into())
    } else if secret_key(k) && secret_value(k, v) {
        Some(format!("secret:{path}"))
    } else {
        None
    }
}

fn walk(v: &mut Json, path: &str, login: bool, taken: &mut Taken) {
    match v {
        Json::Object(m) => {
            for (k, child) in m.iter_mut() {
                let here = format!("{path}.{k}");
                let value = match &*child {
                    Json::String(s) => Some(s.clone()),
                    Json::Number(n) => Some(n.to_string()),
                    _ => None,
                };
                let name = classify(k, value.as_deref().unwrap_or(""), &here, login);
                match (name, value) {
                    (Some(name), Some(value)) => {
                        *child = Json::String(placeholder(&name));
                        taken.push((name, value));
                    }
                    _ => walk(child, &here, login, taken),
                }
            }
        }
        Json::Array(a) => {
            for (i, child) in a.iter_mut().enumerate() {
                walk(child, &format!("{path}[{i}]"), login, taken);
            }
        }
        Json::String(s) if jwt_like(s) => {
            let name = format!("secret:{path}");
            let old = std::mem::replace(s, placeholder(&name));
            taken.push((name, old));
        }
        _ => {}
    }
}

/// Whether a JSON or form body has a key `pick` accepts, at any depth.
fn body_has(b: &str, pick: fn(&str) -> bool) -> bool {
    fn any(v: &Json, pick: fn(&str) -> bool) -> bool {
        match v {
            Json::Object(m) => m.iter().any(|(k, c)| pick(k) || any(c, pick)),
            Json::Array(a) => a.iter().any(|c| any(c, pick)),
            _ => false,
        }
    }
    match serde_json::from_str::<Json>(b) {
        Ok(v) => any(&v, pick),
        Err(_) => b
            .split('&')
            .any(|p| p.split_once('=').is_some_and(|(k, _)| pick(k))),
    }
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    Some(x) => {
                        out.push(x);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Headers every browser sends or every server answers with, which tell
/// the builder nothing about the API.
const NOISE: &[&str] = &[
    "accept-encoding",
    "accept-language",
    "connection",
    "content-length",
    "host",
    "user-agent",
    "referer",
    "date",
    "server",
    "keep-alive",
    "cache-control",
    "pragma",
    "priority",
    "upgrade-insecure-requests",
    "dnt",
    "via",
    "alt-svc",
    "vary",
    "etag",
    "last-modified",
    "expires",
    "age",
    "strict-transport-security",
    "x-content-type-options",
    "x-frame-options",
    "x-xss-protection",
    "referrer-policy",
    "content-security-policy",
    "report-to",
    "nel",
];

/// Where captures live: `<dir>/<name>.jsonl`, one cleaned exchange a line.
pub struct Store {
    dir: PathBuf,
    cleaners: Mutex<BTreeMap<String, Cleaner>>,
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Store {
        Store {
            dir: dir.into(),
            cleaners: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Cleans and appends one exchange, returning the secrets it took.
    pub fn put(&self, put: Put) -> Result<Taken, String> {
        let name = &put.capture;
        if name.is_empty()
            || name.len() > 64
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(
                "a capture's name is letters, digits and _, up to 64, since it names the adapter"
                    .into(),
            );
        }
        let mut ex = put.exchange;
        if !ex.url.starts_with("https://") && !ex.url.starts_with("http://") {
            return Err(format!("not an http url: {}", ex.url));
        }
        let noise = |k: &str| {
            let k = k.to_ascii_lowercase();
            k.starts_with("sec-") || NOISE.contains(&k.as_str())
        };
        ex.request_headers.retain(|(k, _)| !noise(k));
        ex.response_headers.retain(|(k, _)| !noise(k));
        // Held until the line is written, so two exchanges that arrive at once
        // don't share one.
        let mut cleaners = self.cleaners.lock().unwrap();
        let taken = cleaners.entry(name.clone()).or_default().clean(&mut ex);
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let kind = if ex.is_script() { "scripts" } else { "jsonl" };
        let path = self.dir.join(format!("{name}.{kind}"));
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let mut line = if ex.is_script() {
            ex.url.replace(['\n', '\r'], "")
        } else {
            serde_json::to_string(&ex).map_err(|e| e.to_string())?
        };
        line.push('\n');
        f.write_all(line.as_bytes())
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(taken)
    }

    /// Like [`Store::put`], with the secrets moved into `vault` under the
    /// capture's name, which the adapter built from it takes.  Returns how
    /// many it moved.
    pub fn put_into(&self, put: Put, vault: &dyn crate::auth::Vault) -> Result<usize, String> {
        let name = put.capture.clone();
        let taken = self.put(put)?;
        for (k, v) in &taken {
            vault.set(&name, k, v)?;
        }
        Ok(taken.len())
    }

    /// The scripts the app loaded while `name` was recorded.
    pub fn scripts(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.dir.join(format!("{name}.scripts")))
            .map(|t| t.lines().map(String::from).collect())
            .unwrap_or_default()
    }

    /// Starts `name` over: its exchanges and its session note go.
    pub fn clear(&self, name: &str) {
        let _ = std::fs::remove_file(self.dir.join(format!("{name}.jsonl")));
        let _ = std::fs::remove_file(self.dir.join(format!("{name}.session")));
        let _ = std::fs::remove_file(self.dir.join(format!("{name}.scripts")));
        self.cleaners.lock().unwrap().remove(name);
    }

    /// Which header carries the signed-in session kept for `name`: its
    /// name only, beside the capture; the value is in the vault.
    pub fn session(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join(format!("{name}.session")))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn set_session(&self, name: &str, header: &str) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let path = self.dir.join(format!("{name}.session"));
        std::fs::write(&path, header).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Every exchange in a capture, in the order they arrived.  A line that
    /// doesn't parse is skipped: one bad exchange shouldn't lose the rest.
    pub fn read(&self, name: &str) -> Result<Vec<Exchange>, String> {
        let path = self.dir.join(format!("{name}.jsonl"));
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut all = Vec::new();
        let mut bad = None;
        for l in text.lines().filter(|l| !l.trim().is_empty()) {
            match serde_json::from_str(l) {
                Ok(ex) => all.push(ex),
                Err(e) => bad = Some(e),
            }
        }
        match bad {
            Some(e) if all.is_empty() => Err(format!("{}: {e}", path.display())),
            _ => Ok(all),
        }
    }
}

#[cfg(test)]
mod page_tests {
    use super::*;

    #[test]
    fn a_page_keeps_its_words_and_loses_its_code_and_hidden_values() {
        let page = r#"<html><head><meta name="csrf" content="m3ta-s3cret"><style>.a{}</style>
            <script>var token = "c0de-s3cret";</script></head><body>
            <!-- c0mment-s3cret --><h1 title="a > b">Tomorrow, 9 am</h1>

            <form action="/cancel/42?token=url-s3cret" data-auth-token='attr-s3cret'>
            <input type="hidden" name="csrf_token" value="f1eld-s3cret"><input name=note value=hi></form>
            <script type="application/json">{"visit": 42, "accessToken": "js0n-s3cret"}</script>
            café <b>done"#;
        let mut ex = Exchange {
            url: "https://a.com/visits".into(),
            mime: "text/html".into(),
            response_body: Some(page.into()),
            ..Exchange::default()
        };
        let taken = Cleaner::default().clean(&mut ex);
        let got = ex.response_body.unwrap();
        for want in [
            "a > b",
            "Tomorrow, 9 am",
            "/cancel/42",
            "csrf_token",
            "value=hi",
            "\"visit\":42",
            "café",
        ] {
            assert!(got.contains(want), "no {want} in {got}");
        }
        assert!(!got.contains("s3cret"), "{got}");
        assert!(taken.is_empty(), "{taken:?}");
        for odd in [
            "<",
            "<input value=",
            "<a href=\"",
            "<script",
            "<!--",
            "</",
            "<a =\"x\">",
        ] {
            Cleaner::default().html(odd);
        }
    }
}
