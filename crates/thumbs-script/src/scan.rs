//! `site_scan`: finds a web app's API in its own code.  A site with no
//! published API still tells its browser where the API is: the page loads
//! JavaScript bundles, and the bundles hold the API's hosts, the paths they
//! call, the sign-in request and any GraphQL operations, as string literals.
//! This reads the page and its scripts and lists those, so the researcher
//! writes a manifest from them instead of guessing.  Nothing here knows any
//! one site.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;

use crate::connect::{HttpRequest, Net};
use crate::learn::{Learn, spec};

/// Scripts read per scan, and the most of each.
const SCRIPTS: usize = 30;
const SCRIPT_MAX: usize = 12 * 1024 * 1024;
/// Lines shown per list.
const SHOWN: usize = 80;

/// Hosts that serve analytics, ads, fonts or error reports: never the app's API.
const THIRD_PARTY: &[&str] = &[
    "google-analytics.com",
    "googletagmanager.com",
    "doubleclick.net",
    "googleapis.com",
    "gstatic.com",
    "google.com",
    "facebook.com",
    "facebook.net",
    "sentry.io",
    "segment.io",
    "segment.com",
    "mixpanel.com",
    "amplitude.com",
    "hotjar.com",
    "intercom.io",
    "intercomcdn.com",
    "fullstory.com",
    "datadoghq.com",
    "newrelic.com",
    "nr-data.net",
    "cloudflareinsights.com",
    "w3.org",
    "schema.org",
    "github.com",
    "reactjs.org",
    "react.dev",
    "mozilla.org",
    "jsdelivr.net",
    "unpkg.com",
    "cdnjs.cloudflare.com",
    "fonts.net",
    "typekit.net",
    "apple.com",
    "microsoft.com",
    "youtube.com",
    "twitter.com",
    "linkedin.com",
    "instagram.com",
    "posthog.com",
    "customer.io",
    "yandex.com",
    "json-schema.org",
    "datadoghq-browser-agent.com",
    "datad0g-browser-agent.com",
    "browser-intake-datadoghq.com",
];

const STATIC: &[&str] = &[
    ".js", ".mjs", ".css", ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".ico", ".woff",
    ".woff2", ".ttf", ".map", ".html", ".mp4", ".json5",
];

/// Words that mark a path or key as the sign-in.
const AUTH: &[&str] = &[
    "login",
    "signin",
    "sign_in",
    "sign-in",
    "auth",
    "token",
    "session",
    "oauth",
    "sso",
    "password",
    "authenticate",
];

#[derive(Default)]
struct Found {
    hosts: BTreeMap<String, usize>,
    urls: BTreeMap<String, usize>,
    paths: BTreeMap<String, usize>,
    graphql: BTreeSet<String>,
    config: BTreeSet<String>,
    oauth: BTreeSet<String>,
    /// The code around each sign-in candidate's first use, by candidate.
    around: BTreeMap<String, String>,
}

/// Sign-in candidates shown with the code around them, and how much.
const AROUND: usize = 14;
const BEFORE: usize = 120;
const AFTER: usize = 320;

/// The code around `lit`, a slice of `code`, on one line.
fn excerpt(code: &str, lit: &str) -> String {
    let at = lit.as_ptr() as usize - code.as_ptr() as usize;
    let mut start = at.saturating_sub(BEFORE);
    while !code.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (at + lit.len() + AFTER).min(code.len());
    while !code.is_char_boundary(end) {
        end += 1;
    }
    code[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Keys of an OAuth or OpenID client's config, as a sign-in library takes them.
const OAUTH: &[&str] = &[
    "issuer",
    "clientid",
    "client_id",
    "redirecturi",
    "redirect_uri",
    "scopes",
    "audience",
    "authorizationendpoint",
    "authorization_endpoint",
    "tokenendpoint",
    "token_endpoint",
];

/// Whether `v` looks like what an OAuth client's `key` holds, not a
/// library's message or a placeholder.
fn oauth_value(key: &str, v: &str) -> bool {
    let token = |w: &str| {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.:/".contains(c))
    };
    match key {
        "scopes" => {
            let words: Vec<&str> = v.split(' ').collect();
            words.iter().all(|w| token(w) && !w.starts_with('/'))
                && words
                    .iter()
                    .any(|w| *w == "openid" || w.contains(':') || w.contains('.'))
        }
        "clientid" | "client_id" | "audience" => {
            token(v)
                && v.len() >= 4
                && !v.contains("://")
                && v.chars().any(|c| c.is_ascii_digit())
                && v.chars().any(|c| c.is_ascii_alphabetic())
        }
        _ => (v.starts_with("https://") || v.starts_with("http://")) && !v.contains(['{', ' ']),
    }
}

/// The value after `key` at `from` in `code`: a string, an array of
/// strings, or a constant that names one.  None for anything computed.
fn value_at(code: &str, from: usize) -> Option<String> {
    let rest = code[from..].trim_start_matches(['"', '\'']).trim_start();
    let rest = rest
        .strip_prefix(':')
        .or_else(|| rest.strip_prefix('='))?
        .trim_start();
    let first = rest.chars().next()?;
    if first == '"' || first == '\'' || first == '`' {
        let v = literals(rest).next()?;
        return (!v.is_empty() && v.len() <= 200 && !v.contains("${")).then(|| v.to_string());
    }
    if first == '[' {
        let inner = &rest[1..rest.find(']')?.min(400)];
        let all: Vec<&str> = literals(inner).collect();
        return (!all.is_empty()).then(|| all.join(" "));
    }
    let ident: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
        .collect();
    if ident.is_empty() || rest[ident.len()..].starts_with(['.', '(', '[']) {
        return None;
    }
    // A constant: `const CY="https://..."` somewhere in the same code.
    for pat in [
        format!("{ident}=\""),
        format!("{ident} = \""),
        format!("{ident}='"),
    ] {
        let mut at = 0;
        while let Some(i) = code[at..].find(&pat) {
            let start = at + i;
            at = start + pat.len();
            let before = code[..start].chars().last().unwrap_or(' ');
            if before.is_alphanumeric() || before == '_' || before == '$' || before == '.' {
                continue;
            }
            let v = literals(&code[start + pat.len() - 1..]).next()?;
            return (!v.is_empty() && v.len() <= 200).then(|| v.to_string());
        }
    }
    None
}

fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#', '"', '\''])
        .next()
        .unwrap_or(rest)
}

fn third_party(host: &str) -> bool {
    let h = host.split(':').next().unwrap_or(host);
    THIRD_PARTY
        .iter()
        .any(|t| h == *t || h.ends_with(&format!(".{t}")))
}

fn is_static(path: &str) -> bool {
    let p = path
        .split(['?', '#'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    STATIC.iter().any(|e| p.ends_with(e))
}

fn authish(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    AUTH.iter().any(|w| l.contains(w))
}

/// `${x}` and `:x` segments read as `{x}`, as a manifest writes them.
fn template(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        match rest[i..].find('}') {
            Some(j) => {
                let inner = &rest[i + 2..i + j];
                // `${a.b}` is {b}; `${n?"?x=1":""}` is {n}; `${enc(t.id)}` is {id}.
                let inner = match (inner.find('('), inner.rfind(')')) {
                    (Some(a), Some(b)) if a < b && a > 0 => &inner[a + 1..b],
                    _ => inner,
                };
                let head = inner
                    .split(['?', ':', '|', '&', '(', '"', '\'', '+', ' '])
                    .next()
                    .unwrap_or(inner);
                let name: String = head
                    .rsplit('.')
                    .next()
                    .unwrap_or(head)
                    .chars()
                    .filter(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                out.push('{');
                out.push_str(if name.is_empty() { "x" } else { &name });
                out.push('}');
                rest = &rest[i + j + 1..];
            }
            None => {
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

fn path_like(s: &str) -> bool {
    s.len() > 2
        && s.len() <= 160
        && s.starts_with('/')
        && !s.starts_with("//")
        && s[1..].contains(|c: char| c.is_ascii_alphabetic())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_-.{}$?=&:%".contains(c))
        && !is_static(s)
}

/// Every string literal in `code`: "..", '..' or `..`, on one line.
fn literals(code: &str) -> impl Iterator<Item = &str> {
    let bytes = code.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < bytes.len() {
            let q = bytes[i];
            i += 1;
            if q != b'"' && q != b'\'' && q != b'`' {
                continue;
            }
            let start = i;
            while i < bytes.len() && bytes[i] != q && bytes[i] != b'\n' && i - start < 400 {
                if bytes[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            if i < bytes.len() && bytes[i] == q {
                let s = &code[start..i];
                i += 1;
                return Some(s);
            }
        }
        None
    })
}

/// Keeps the code around a sign-in candidate's first use.
fn note(found: &mut Found, code: &str, lit: &str, key: &str) {
    if authish(key) && !found.around.contains_key(key) && found.around.len() < 200 {
        found.around.insert(key.to_string(), excerpt(code, lit));
    }
}

/// What `code` says about the API it calls.
fn read(code: &str, found: &mut Found) {
    for lit in literals(code) {
        let lit = lit.trim();
        if lit.starts_with("https://") || lit.starts_with("http://") || lit.starts_with("wss://") {
            let host = host_of(lit).to_string();
            if host.is_empty() || third_party(&host) || !host.contains('.') {
                continue;
            }
            let path = &lit[lit.find(&host).map_or(0, |i| i + host.len())..];
            if !is_static(path) {
                *found.hosts.entry(host).or_default() += 1;
                if path.len() > 1 {
                    let t = template(lit);
                    note(found, code, lit, &t);
                    *found.urls.entry(t).or_default() += 1;
                }
            }
        } else if path_like(lit) {
            let t = template(lit);
            note(found, code, lit, &t);
            *found.paths.entry(t).or_default() += 1;
        } else if lit.starts_with("${") {
            // `${base}/teams/${id}`: the path after the base it's joined to.
            let t = template(lit);
            if let Some(i) = t.find("}/") {
                let rest = &t[i + 1..];
                if path_like(rest) {
                    note(found, code, lit, rest);
                    *found.paths.entry(rest.to_string()).or_default() += 1;
                }
            }
        }
        let t = lit.trim_start_matches(['{', ' ']);
        for kw in ["query ", "mutation "] {
            if let Some(rest) = t.strip_prefix(kw) {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    found.graphql.insert(format!("{}{name}", kw));
                }
            }
        }
    }
    // Config the bundle carries: apiUrl: "...", API_BASE = "...", baseURL ...
    let lower = code.to_ascii_lowercase();
    for key in OAUTH {
        let mut from = 0;
        while let Some(i) = lower[from..].find(key) {
            let at = from + i;
            from = at + key.len();
            let before = lower[..at].chars().last().unwrap_or(' ');
            if before.is_alphanumeric() || before == '_' || before == '.' {
                continue;
            }
            if let Some(v) = value_at(code, from).filter(|v| oauth_value(key, v)) {
                found.oauth.insert(format!("{}: {v}", &code[at..from]));
            }
            if found.oauth.len() > 40 {
                break;
            }
        }
    }
    for key in [
        "apiurl",
        "api_url",
        "apibase",
        "api_base",
        "baseurl",
        "base_url",
        "apihost",
        "api_host",
        "graphqlurl",
        "graphql_url",
        "authurl",
        "auth_url",
    ] {
        let mut from = 0;
        while let Some(i) = lower[from..].find(key) {
            let at = from + i;
            from = at + key.len();
            let tail: String = code[from..].chars().take(160).collect();
            let value = literals(&tail).next().unwrap_or("");
            if value.starts_with("http") || value.starts_with('/') {
                found
                    .config
                    .insert(format!("{}: {value}", &code[at..at + key.len()]));
            }
            if found.config.len() > 40 {
                break;
            }
        }
    }
}

/// The scripts a page loads: `<script src>`, module preloads, absolute.
pub(crate) fn scripts(page: &str, base: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = page.to_ascii_lowercase();
    for tag in ["<script", "<link"] {
        let mut from = 0;
        while let Some(i) = lower[from..].find(tag) {
            let at = from + i;
            let end = lower[at..].find('>').map_or(lower.len(), |j| at + j);
            from = end;
            let el = &page[at..end];
            let lel = &lower[at..end];
            if tag == "<link" && !(lel.contains("modulepreload") || lel.contains("as=\"script\"")) {
                continue;
            }
            let attr = if tag == "<script" { "src=" } else { "href=" };
            let Some(k) = lel.find(attr) else { continue };
            let v = &el[k + attr.len()..];
            let q = v.chars().next().unwrap_or(' ');
            let src = if q == '"' || q == '\'' {
                v[1..].split(q).next().unwrap_or("")
            } else {
                v.split([' ', '>']).next().unwrap_or("")
            };
            // Attributes may be written with entities.
            let src = src
                .replace("&#47;", "/")
                .replace("&#x2F;", "/")
                .replace("&#x2f;", "/")
                .replace("&amp;", "&");
            let Some(url) = resolve(&src, base, base) else {
                continue;
            };
            if !third_party(host_of(&url)) && !out.contains(&url) {
                out.push(url);
            }
        }
    }
    out
}

fn top(map: &BTreeMap<String, usize>, keep: impl Fn(&str) -> bool) -> Vec<String> {
    let mut v: Vec<(&String, &usize)> = map.iter().filter(|(k, _)| keep(k)).collect();
    v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    v.into_iter()
        .take(SHOWN)
        .map(|(k, n)| {
            if *n > 1 {
                format!("{k}  ×{n}")
            } else {
                k.clone()
            }
        })
        .collect()
}

/// The report the model reads.
fn report(pages: &[String], found: &Found) -> String {
    let mut out = format!("Read {} file(s):\n", pages.len());
    for p in pages {
        out.push_str(&format!("  {p}\n"));
    }
    let section = |out: &mut String, title: &str, lines: Vec<String>| {
        if !lines.is_empty() {
            out.push_str(&format!("\n{title}:\n"));
            for l in lines {
                out.push_str(&format!("  {l}\n"));
            }
        }
    };
    section(
        &mut out,
        "Hosts the code calls",
        top(&found.hosts, |_| true),
    );
    section(
        &mut out,
        "OAuth client config (for a sign-in of several steps)",
        found.oauth.iter().cloned().collect(),
    );
    section(&mut out, "Config", found.config.iter().cloned().collect());
    section(
        &mut out,
        "Sign-in candidates",
        top(&found.urls, authish)
            .into_iter()
            .chain(top(&found.paths, authish))
            .collect(),
    );
    // Requests first: code that fetches, posts or sets headers, then the
    // paths a token flow uses; a link to some other site's login, last.
    let score = |k: &str| {
        let code = found.around[k].to_ascii_lowercase();
        let calls = [
            "fetch(",
            "method",
            ".post(",
            ".get(",
            "headers",
            "authorization",
            "body",
        ]
        .iter()
        .filter(|w| code.contains(*w))
        .count();
        let flow = [
            "token",
            "authn",
            "authorize",
            "exchange",
            "session",
            "login",
        ]
        .iter()
        .any(|w| k.to_ascii_lowercase().contains(w));
        let link = code.contains("link:") || code.contains("href");
        calls as i32 * 2 + flow as i32 * 3 - link as i32 * 4
    };
    let mut candidates: Vec<String> = found.around.keys().cloned().collect();
    candidates.sort_by_key(|k| std::cmp::Reverse(score(k)));
    candidates.truncate(AROUND);
    if !candidates.is_empty() {
        out.push_str("\nHow the code calls the sign-in (method, headers, body):\n");
        for k in candidates {
            out.push_str(&format!("  {k}\n    … {} …\n", found.around[&k]));
        }
    }
    section(&mut out, "Full URLs", top(&found.urls, |k| !authish(k)));
    section(&mut out, "Paths", top(&found.paths, |k| !authish(k)));
    section(
        &mut out,
        "GraphQL operations",
        found.graphql.iter().take(SHOWN).cloned().collect(),
    );
    // A sign-in app of its own holds the OAuth client config this one lacks.
    if found.oauth.is_empty() {
        let elsewhere: Vec<String> = found
            .config
            .iter()
            .filter(|c| authish(c.split(':').next().unwrap_or("")))
            .filter_map(|c| c.split_once(": ").map(|(_, v)| v.to_string()))
            .filter(|v| v.starts_with("http"))
            .collect();
        if !elsewhere.is_empty() {
            out.push_str(&format!(
                "\nNo OAuth client config here, and signing in looks like its own app: \
                 site_scan {} for its client id, issuer, redirect URI and sign-in calls. \
                 Don't take a client id from another service's config.\n",
                elsewhere.join(" or ")
            ));
        }
    }
    if found.hosts.is_empty() && found.paths.is_empty() {
        out.push_str(
            "\nNo API calls found in these files. The page may load its code from a script \
             this didn't follow: pass more script URLs in `scripts`, or scan the app's \
             own page (after sign-in) instead of the marketing site.\n",
        );
    }
    out
}

pub struct SiteScan(pub Arc<Learn>);

#[async_trait]
impl Tool for SiteScan {
    fn spec(&self) -> ToolSpec {
        spec(
            "site_scan",
            "Find a web app's private API in its own JavaScript: reads the page at url and \
             the scripts it loads (plus any in scripts), and lists the hosts the code calls, \
             its config, sign-in candidates, endpoint paths and GraphQL operations. Use it \
             on the app's page (the one the sign-in leads to, e.g. app.example.com), not \
             the marketing home page, before asking the user for a browser recording.",
            json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "The web app's page, https"},
                    "scripts": {"type": "array", "items": {"type": "string"},
                                "description": "More script URLs to read, such as chunks the first scan names"}
                },
                "required": ["url"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let url = input["url"].as_str().unwrap_or("").trim().to_string();
        if !crate::research::fetchable(&url) {
            return ToolResult::err("site_scan reads https URLs only");
        }
        let more: Vec<String> = input["scripts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str())
            .filter(|s| crate::research::fetchable(s))
            .map(String::from)
            .collect();
        crate::map::status(&cx, &format!("Reading {}'s web app", host_of(&url)));
        match scan(self.0.web(), &url, more).await {
            Ok((text, n)) => {
                crate::map::status(
                    &cx,
                    &format!(
                        "Found {n} endpoint{} in {}'s code",
                        if n == 1 { "" } else { "s" },
                        host_of(&url)
                    ),
                );
                ToolResult::ok(text)
            }
            Err(e) => ToolResult::err(e),
        }
    }
}

pub(crate) async fn get(
    net: Arc<dyn Net>,
    u: String,
) -> (String, Result<crate::connect::HttpResponse, String>) {
    let req = HttpRequest {
        method: "GET".into(),
        url: u.clone(),
        headers: vec![
            (
                "User-Agent".into(),
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/131.0 Safari/537.36"
                    .into(),
            ),
            (
                "Accept".into(),
                "text/html,application/javascript,*/*".into(),
            ),
        ],
        body: None,
    };
    (u, net.send(&req).await)
}

/// GETs `url`, following up to five redirects; returns where it landed.
pub(crate) async fn page(net: &Arc<dyn Net>, url: &str) -> Result<(String, String), String> {
    let mut at = url.to_string();
    for _ in 0..6 {
        let (_, r) = get(net.clone(), at.clone()).await;
        let r = r.map_err(|e| format!("{at}: {e}"))?;
        if (300..400).contains(&r.status) {
            let to = r
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("location"))
                .map(|(_, v)| v.clone())
                .ok_or_else(|| format!("{at} redirected nowhere"))?;
            at = resolve(&to, &at, &at).ok_or_else(|| format!("{at} redirected to {to}"))?;
            continue;
        }
        if r.status >= 400 {
            return Err(format!("{at} answered {}", r.status));
        }
        return Ok((at, r.body));
    }
    Err(format!("{url} redirects too many times"))
}

/// `href` made absolute: against the page for `/x` and `x/y`, against the
/// script that names it for `./x`.
pub(crate) fn resolve(href: &str, page: &str, script: &str) -> Option<String> {
    let origin = |u: &str| {
        let scheme = u.split("://").next().unwrap_or("https");
        format!("{scheme}://{}", host_of(u))
    };
    let dir = |u: &str| {
        let o = origin(u);
        let path = &u[o.len()..];
        let path = path.split(['?', '#']).next().unwrap_or(path);
        match path.rfind('/') {
            Some(i) => format!("{o}{}", &path[..=i]),
            None => format!("{o}/"),
        }
    };
    let href = href.trim();
    if href.starts_with("https://") || href.starts_with("http://") {
        Some(href.to_string())
    } else if let Some(s) = href.strip_prefix("//") {
        Some(format!("https://{s}"))
    } else if href.starts_with('/') {
        Some(format!("{}{href}", origin(page)))
    } else if href.starts_with("../") {
        Some(format!("{}{href}", dir(script)))
    } else if let Some(s) = href.strip_prefix("./") {
        Some(format!("{}{s}", dir(script)))
    } else if !href.is_empty() && !href.contains(' ') {
        // A bundler's `assets/x.js` or `static/js/x.js` hangs off its base
        // path: where that first folder shows in the script's own URL.
        let first = href.split('/').next().unwrap_or("");
        let at = format!("/{first}/");
        let o = origin(script);
        let path = &script[o.len()..];
        match path.find(&at).filter(|_| href.contains('/')) {
            Some(i) => Some(format!("{o}{}/{href}", &path[..i])),
            None => Some(format!("{}{href}", dir(page))),
        }
    } else {
        None
    }
}

/// The scripts `code` loads later: bundler chunks named as `.js` literals.
pub(crate) fn chunks(code: &str, page: &str, script: &str) -> Vec<String> {
    literals(code)
        .filter(|l| {
            (l.ends_with(".js") || l.ends_with(".mjs"))
                && l.len() < 200
                && !l.contains(['$', '{', ' ', '*'])
                && l.chars().any(|c| c.is_ascii_alphabetic())
                && !l.rsplit('/').next().unwrap_or("").starts_with('.')
        })
        .filter_map(|l| resolve(l, page, script))
        .filter(|u| host_of(u) == host_of(page) || !third_party(host_of(u)))
        .collect()
}

/// Words in a chunk's name that mark it as a library, not the app's own code.
const LIBRARY: &[&str] = &[
    "vendor",
    "polyfill",
    "lib-",
    "node_modules",
    "react",
    "player",
    "datadog",
    "sentry",
    "locale",
    "intl",
    "moment",
    "lodash",
    "chart",
    "pdf",
    "editor",
    "monaco",
    "emoji",
    "posthog",
    "analytics",
    "segment",
    "amplitude",
    "mixpanel",
];

/// One part of a webpack chunk URL: `"static/js/"`, the chunk id, or a
/// map from id to name or hash (`||e` when it falls back to the id).
enum Part {
    Lit(String),
    Id,
    Map(BTreeMap<String, String>, bool),
}

/// The chunks webpack's runtime can load, from its URL function
/// (`__webpack_require__.u = e => "static/js/" + {id: name}[e] + "." + {id: hash}[e] + ".js"`),
/// as (name, URL), named chunks first.  The public path (`.p = "..."`)
/// roots them; without one they hang off the script's base like any chunk.
#[cfg(test)]
fn webpack_chunks(code: &str, page: &str, script: &str) -> Vec<(String, String)> {
    chunk_map(code, page, script)
        .into_iter()
        .map(|(_, n, u)| (n, u))
        .collect()
}

/// [`webpack_chunks`] with each chunk's id: (id, name, URL).
pub(crate) fn chunk_map(code: &str, page: &str, script: &str) -> Vec<(String, String, String)> {
    let public = ["\".p=\"", ".p=\"", ".p='"]
        .iter()
        .filter_map(|pat| code.find(pat).map(|i| i + pat.len()))
        .find_map(|i| {
            let q = code.as_bytes()[i - 1] as char;
            code[i..].split(q).next().map(str::to_string)
        })
        .filter(|p| p.starts_with("http") || p.starts_with('/'));
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = code[from..].find(".u=") {
        let at = from + i + 3;
        from = at;
        let rest = &code[at..];
        let (var, body) = if let Some(r) = rest.strip_prefix("function(") {
            let Some((v, b)) = r.split_once("){return") else {
                continue;
            };
            (v.trim().to_string(), b)
        } else {
            let v: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
                .collect();
            match rest[v.len()..].strip_prefix("=>") {
                Some(b) if !v.is_empty() => (v, b),
                _ => continue,
            }
        };
        let window = &body[..body.len().min(1 << 20)];
        let Some(end) = [".js\"", ".js'"]
            .iter()
            .filter_map(|e| window.find(e))
            .min()
            .map(|e| e + 4)
        else {
            continue;
        };
        let parts: Vec<Part> = split_plus(&window[..end])
            .into_iter()
            .filter_map(|p| part(p, &var))
            .collect();
        if !parts.iter().any(|p| matches!(p, Part::Map(..))) {
            continue;
        }
        let ids: BTreeSet<&String> = parts
            .iter()
            .filter_map(|p| match p {
                Part::Map(m, _) => Some(m.keys()),
                _ => None,
            })
            .flatten()
            .collect();
        for id in ids {
            let mut file = String::new();
            let mut name = None;
            let ok = parts.iter().all(|p| match p {
                Part::Lit(s) => {
                    file.push_str(s);
                    true
                }
                Part::Id => {
                    file.push_str(id);
                    true
                }
                Part::Map(m, fallback) => match m.get(id) {
                    Some(v) => {
                        if !v.chars().all(|c| c.is_ascii_hexdigit()) {
                            name = Some(v.clone());
                        }
                        file.push_str(v);
                        true
                    }
                    None if *fallback => {
                        file.push_str(id);
                        true
                    }
                    None => false,
                },
            });
            if !ok {
                continue;
            }
            let url = match &public {
                Some(p) if p.starts_with("http") => Some(format!(
                    "{}/{}",
                    p.trim_end_matches('/'),
                    file.trim_start_matches('/')
                )),
                Some(p) => resolve(
                    &format!(
                        "{}/{}",
                        p.trim_end_matches('/'),
                        file.trim_start_matches('/')
                    ),
                    script,
                    script,
                ),
                None => resolve(&file, page, script),
            };
            if let Some(url) = url {
                out.push((id.clone(), name.unwrap_or_else(|| id.clone()), url));
            }
        }
    }
    // The app's own named chunks first, then numbered ones, libraries last.
    let rank = |n: &str| {
        let l = n.to_ascii_lowercase();
        if LIBRARY.iter().any(|w| l.contains(w)) {
            2
        } else if n.chars().all(|c| c.is_ascii_digit()) {
            1
        } else {
            0
        }
    };
    out.sort_by_key(|(_, n, _)| rank(n));
    out.dedup_by(|a, b| a.2 == b.2);
    out
}

/// The modules a Module Federation manifest (`mf-manifest.json`) exposes,
/// as (name, URL): each exposed module's scripts under its public path,
/// sync ones first.  Its shared libraries are left out.
pub(crate) fn federated(body: &str, url: &str) -> Option<Vec<(String, String)>> {
    let m: Json = serde_json::from_str(body).ok()?;
    let exposes = m.get("exposes")?.as_array()?;
    let public = m["metaData"]["publicPath"]
        .as_str()
        .filter(|p| p.starts_with("http"))
        .map(str::to_string)
        .unwrap_or_else(|| url[..url.rfind('/').map_or(url.len(), |i| i + 1)].to_string());
    let mut out = Vec::new();
    for kind in ["sync", "async"] {
        for e in exposes {
            let name = e["name"].as_str().unwrap_or("module");
            for f in e["assets"]["js"][kind].as_array().into_iter().flatten() {
                let Some(f) = f.as_str() else { continue };
                let u = format!(
                    "{}/{}",
                    public.trim_end_matches('/'),
                    f.trim_start_matches('/')
                );
                let lib = f.rsplit('/').next().unwrap_or(f).to_ascii_lowercase();
                if LIBRARY.iter().any(|w| lib.contains(w)) {
                    continue;
                }
                if !out.iter().any(|(_, k)| *k == u) {
                    out.push((format!("{name} ({kind})"), u));
                }
            }
        }
    }
    Some(out)
}

/// `a+"b"+(c)` split at its top-level `+`s.
fn split_plus(expr: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut quote, mut start) = (0i32, None, 0);
    let b = expr.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match quote {
            Some(q) => {
                if c == b'\\' {
                    i += 1;
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                b'"' | b'\'' | b'`' => quote = Some(c),
                b'(' | b'{' | b'[' => depth += 1,
                b')' | b'}' | b']' => depth -= 1,
                b'+' if depth == 0 => {
                    out.push(&expr[start..i]);
                    start = i + 1;
                }
                _ => {}
            },
        }
        i += 1;
    }
    out.push(&expr[start..]);
    out
}

fn part(p: &str, var: &str) -> Option<Part> {
    let mut p = p.trim();
    while p.starts_with('(') && p.ends_with(')') && split_plus(&p[1..p.len() - 1]).len() == 1 {
        p = p[1..p.len() - 1].trim();
    }
    if p == var {
        return Some(Part::Id);
    }
    let q = p.chars().next()?;
    if (q == '"' || q == '\'') && p.ends_with(q) && p.len() >= 2 {
        return Some(Part::Lit(p[1..p.len() - 1].to_string()));
    }
    // `{1:"a",2:"b"}[e]`, `({..})[e]` or `{..}[e]||e`
    let fallback = p.ends_with(&format!("||{var}"));
    let close = p.rfind('}')?;
    let inner = p[..close]
        .trim_start_matches('(')
        .trim_start()
        .strip_prefix('{')?;
    let mut map = BTreeMap::new();
    for pair in split_commas(inner) {
        let Some((k, v)) = pair.split_once(':') else {
            continue;
        };
        let k = k.trim().trim_matches(['"', '\'']);
        let v = v.trim();
        let vq = v.chars().next().unwrap_or(' ');
        if (vq == '"' || vq == '\'') && v.ends_with(vq) && v.len() >= 2 {
            map.insert(k.to_string(), v[1..v.len() - 1].to_string());
        }
    }
    (!map.is_empty()).then_some(Part::Map(map, fallback))
}

fn split_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut quote, mut start) = (None, 0);
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == ',' => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            None => {}
        }
    }
    out.push(&s[start..]);
    out
}

/// The chunk ids `code` loads on demand: webpack's `x.e("12")` or `x.e(12)`.
pub(crate) fn chunk_refs(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = code[from..].find(".e(") {
        let at = from + i + 3;
        from = at;
        let quoted = code[at..].starts_with(['"', '\'']);
        let rest = code[at..].trim_start_matches(['"', '\'']);
        let id: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        let after = rest[id.len()..].chars().next();
        let literal = quoted || id.chars().all(|c| c.is_ascii_digit());
        if !id.is_empty()
            && literal
            && matches!(after, Some('"' | '\'' | ')'))
            && !out.contains(&id)
        {
            out.push(id);
        }
    }
    out
}

/// Reads the page at `url`, the scripts it loads, the chunks those load,
/// and `more`; returns the report and how many endpoints it found.
pub async fn scan(
    net: Arc<dyn Net>,
    url: &str,
    more: Vec<String>,
) -> Result<(String, usize), String> {
    let (at, body) = page(&net, url).await?;
    let mut found = Found::default();
    read(&body, &mut found);
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = scripts(&body, &at);
    queue.extend(more.iter().cloned());
    // Chunks webpack can load, by name, read after everything else found.
    let mut named: Vec<(String, String)> = Vec::new();
    // Every chunk id the runtimes name, to follow a chunk's own `.e(id)`.
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    // The scripts asked for, and the chunks they load: read before the rest.
    let mut wanted: BTreeSet<String> = more.iter().cloned().collect();
    let mut deps: Vec<(String, String)> = Vec::new();
    // What each chunk is called in the report.
    let mut label: BTreeMap<String, String> = BTreeMap::new();
    let mut read_files = if at == url {
        vec![url.to_string()]
    } else {
        vec![format!("{url} -> {at}")]
    };
    // Breadth first, a round of fetches at a time, until the cap.
    while seen.len() < SCRIPTS {
        if queue.is_empty() {
            let room = SCRIPTS - seen.len();
            let next: Vec<String> = deps
                .iter()
                .chain(named.iter())
                .map(|(_, u)| u.clone())
                .filter(|u| !seen.contains(u))
                .fold(Vec::new(), |mut v, u| {
                    if !v.contains(&u) {
                        v.push(u);
                    }
                    v
                })
                .into_iter()
                .take(room.min(10))
                .collect();
            if next.is_empty() {
                break;
            }
            queue = next;
        }
        let round: Vec<String> = queue
            .drain(..)
            .filter(|u| seen.insert(u.clone()))
            .take(SCRIPTS)
            .collect();
        let handles: Vec<_> = round
            .into_iter()
            .map(|u| tokio::spawn(get(net.clone(), u)))
            .collect();
        for h in handles {
            let Ok((u, r)) = h.await else { continue };
            match r {
                Ok(r) if r.status < 400 && r.body.trim_start().starts_with('{') => {
                    match federated(&r.body, &u) {
                        Some(mods) => {
                            read_files.push(format!(
                                "{u}  (a micro-frontend manifest: {} scripts)",
                                mods.len()
                            ));
                            // Its exposed modules go next, ahead of other chunks.
                            let mut ahead: Vec<(String, String)> = mods
                                .into_iter()
                                .filter(|(_, c)| !named.iter().any(|(_, k)| k == c))
                                .collect();
                            ahead.append(&mut named);
                            named = ahead;
                        }
                        None => read_files.push(format!("{u}  (skipped: JSON, not a script)")),
                    }
                }
                Ok(r) if r.status < 400 && r.body.trim_start().starts_with('<') => {
                    read_files.push(format!("{u}  (skipped: a page, not a script)"));
                }
                Ok(r) if r.status < 400 && r.body.len() <= SCRIPT_MAX => {
                    read(&r.body, &mut found);
                    for (id, n, c) in chunk_map(&r.body, &at, &u) {
                        ids.entry(id).or_insert_with(|| c.clone());
                        label.entry(c.clone()).or_insert_with(|| n.clone());
                        if !named.iter().any(|(_, k)| *k == c) {
                            named.push((n, c));
                        }
                    }
                    // The chunks this one loads: next if it was asked for,
                    // else after the rest, under its name.
                    let parent = label
                        .get(&u)
                        .cloned()
                        .unwrap_or_else(|| u.rsplit('/').next().unwrap_or(&u).to_string());
                    for id in chunk_refs(&r.body) {
                        let Some(c) = ids.get(&id).cloned() else {
                            continue;
                        };
                        if seen.contains(&c) {
                            continue;
                        }
                        let name = format!("{parent} → {id}");
                        label.entry(c.clone()).or_insert_with(|| name.clone());
                        if wanted.contains(&u) {
                            wanted.insert(c.clone());
                            deps.push((name, c));
                        } else if !named.iter().any(|(_, k)| *k == c) {
                            named.push((name, c));
                        }
                    }
                    queue.extend(
                        chunks(&r.body, &at, &u)
                            .into_iter()
                            .filter(|c| !seen.contains(c)),
                    );
                    match label.get(&u) {
                        Some(l) if !u.contains(l.as_str()) => {
                            read_files.push(format!("{u}  ({} KB, {l})", r.body.len() / 1024))
                        }
                        _ => read_files.push(format!("{u}  ({} KB)", r.body.len() / 1024)),
                    }
                }
                Ok(r) => read_files.push(format!(
                    "{u}  (skipped: {}, {} KB)",
                    r.status,
                    r.body.len() / 1024
                )),
                Err(e) => read_files.push(format!("{u}  (failed: {e})")),
            }
        }
    }
    if !queue.is_empty() {
        read_files.push(format!(
            "({} more scripts not read; pass them in scripts to read them)",
            queue.len()
        ));
    }
    let n = found.paths.len() + found.urls.len();
    let mut text = report(&read_files, &found);
    let site = |h: &str| {
        let labels: Vec<&str> = h.split('.').collect();
        labels[labels.len().saturating_sub(2)..].join(".")
    };
    let mfes: Vec<&String> = found
        .urls
        .keys()
        .filter(|u| u.ends_with("mf-manifest.json") && site(host_of(u)) == site(host_of(&at)))
        .filter(|u| !seen.contains(*u))
        .collect();
    if !mfes.is_empty() {
        text.push_str(
            "\nMicro-frontends of this app (pass a manifest in scripts to read its modules):\n",
        );
        for u in mfes.iter().take(SHOWN) {
            text.push_str(&format!("  {u}\n"));
        }
    }
    let unread: Vec<&(String, String)> = deps
        .iter()
        .chain(named.iter())
        .filter(|(_, u)| !seen.contains(u))
        .collect();
    if !unread.is_empty() {
        text.push_str(&format!(
            "\nChunks of the app not read ({}); scan again with the ones your goal needs in scripts:\n",
            unread.len()
        ));
        for (name, u) in unread.iter().take(SHOWN) {
            text.push_str(&format!("  {name}: {u}\n"));
        }
    }
    Ok((text, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<html><head>
<script src="/static/js/main.abc123.js"></script>
<link rel="modulepreload" href="https://cdn.example-app.net/chunk-9.js">
<script src="https://www.googletagmanager.com/gtag/js"></script>
</head></html>"#;

    const BUNDLE: &str = r#"
const config = {apiUrl: "https://api.example-app.net/v2", env: "prod"};
fetch(`${config.apiUrl}/teams/${teamId}/events?from=${from}`);
axios.post("/auth/login", {email, password});
const r = await http.get('/api/v1/me');
const logo = "/static/media/logo.svg";
const q = `query UpcomingEvents($team: ID!) { events(team: $team) { id } }`;
track("https://www.google-analytics.com/collect");
const CB="https://app.example-app.net/login/callback";
const auth = new Auth({scopes:["openid","email"],issuer:"https://id.example-app.net/oauth2/default",clientId:"abc123XYZ",redirectUri:CB,storageKey:"x"});
function f(t){return {clientId:t.clientId}}
"#;

    #[test]
    fn a_bundle_gives_up_its_hosts_paths_sign_in_and_graphql() {
        let mut f = Found::default();
        read(BUNDLE, &mut f);
        assert!(f.hosts.contains_key("api.example-app.net"), "{:?}", f.hosts);
        assert!(!f.hosts.keys().any(|h| h.contains("google")));
        assert!(f.paths.contains_key("/auth/login"));
        assert!(f.paths.contains_key("/api/v1/me"));
        assert!(!f.paths.contains_key("/static/media/logo.svg"));
        assert!(
            f.paths.contains_key("/teams/{teamId}/events?from={from}"),
            "{:?}",
            f.paths
        );
        assert!(f.graphql.contains("query UpcomingEvents"));
        assert!(
            f.config
                .iter()
                .any(|c| c.contains("https://api.example-app.net/v2"))
        );
        for want in [
            "issuer: https://id.example-app.net/oauth2/default",
            "clientId: abc123XYZ",
            "redirectUri: https://app.example-app.net/login/callback",
            "scopes: openid email",
        ] {
            assert!(f.oauth.contains(want), "{want} not in {:?}", f.oauth);
        }
        assert_eq!(f.oauth.len(), 4, "{:?}", f.oauth);
        assert_eq!(template("/x${n?\"?r=1\":\"\"}"), "/x{n}");
        assert_eq!(template("/t/${encodeURIComponent(t.id)}/m"), "/t/{id}/m");
        let r = report(&["x".into()], &f);
        let sign_in = r.find("Sign-in candidates").unwrap();
        assert!(r[sign_in..].contains("/auth/login"), "{r}");
        let how = r.find("How the code calls").unwrap();
        assert!(
            r[how..].contains("axios.post(\"/auth/login\", {email, password});"),
            "{r}"
        );
    }

    #[test]
    fn chunks_resolve_against_the_page_or_their_script() {
        let page = "https://auth.example-app.net/sign-in";
        let script = "https://auth.example-app.net/sign-in/assets/index-A1.js";
        let webpack = "https://www.example-app.net/static/js/main.1.js";
        assert_eq!(
            resolve(
                "static/js/7.2.chunk.js",
                "https://www.example-app.net/home/x",
                webpack
            )
            .unwrap(),
            "https://www.example-app.net/static/js/7.2.chunk.js"
        );
        let code = r#"import("./App-B2.js"); const m = ["assets/index-C3.js"]; "data:${x}.js""#;
        assert_eq!(
            chunks(code, page, script),
            [
                "https://auth.example-app.net/sign-in/assets/App-B2.js",
                "https://auth.example-app.net/sign-in/assets/index-C3.js"
            ]
        );
    }

    #[test]
    fn a_page_names_its_own_scripts_not_trackers() {
        let s = scripts(PAGE, "https://app.example-app.net/home");
        assert_eq!(
            s,
            [
                "https://app.example-app.net/static/js/main.abc123.js",
                "https://cdn.example-app.net/chunk-9.js"
            ]
        );
    }

    #[test]
    fn webpack_names_its_chunks_in_a_map() {
        let code = r#"(()=>{__webpack_require__.u=e=>"static/js/async/"+(({12:"Calendar",34:"lib-axios"})[e]||e)+"."+({12:"aa11",34:"bb22",56:"cc33"})[e]+".js"})(),__webpack_require__.p="https://www.example-app.net/";
        n.u=function(e){return"chunk-"+e+".js"}"#;
        let got = webpack_chunks(
            code,
            "https://www.example-app.net/home",
            "https://www.example-app.net/static/js/index.1.js",
        );
        assert_eq!(
            got,
            [
                (
                    "Calendar".to_string(),
                    "https://www.example-app.net/static/js/async/Calendar.aa11.js".to_string()
                ),
                (
                    "56".to_string(),
                    "https://www.example-app.net/static/js/async/56.cc33.js".to_string()
                ),
                (
                    "lib-axios".to_string(),
                    "https://www.example-app.net/static/js/async/lib-axios.bb22.js".to_string()
                ),
            ]
        );
    }

    #[test]
    fn a_federation_manifest_names_its_modules_not_its_libraries() {
        let m = r#"{"metaData": {"publicPath": "https://example-app.net/mf/chat/"},
            "shared": [{"assets": {"js": {"sync": ["static/js/react.1.js"]}}}],
            "exposes": [{"name": "app", "assets": {"js": {
                "sync": ["static/js/async/expose_app.2.js", "static/js/async/lib-react.3.js"],
                "async": ["static/js/async/41.4.js"]}}}]}"#;
        assert_eq!(
            federated(m, "https://example-app.net/mf/chat/mf-manifest.json").unwrap(),
            [
                (
                    "app (sync)".to_string(),
                    "https://example-app.net/mf/chat/static/js/async/expose_app.2.js".to_string()
                ),
                (
                    "app (async)".to_string(),
                    "https://example-app.net/mf/chat/static/js/async/41.4.js".to_string()
                ),
            ]
        );
    }

    #[test]
    fn a_chunk_names_the_chunks_it_loads() {
        let code = r#"let c=(0,d.lazy)(()=>Promise.all([t.e("7490"),t.e('475'),t.e(12)]).then(t.bind(t,80747)));x.e(y)"#;
        assert_eq!(chunk_refs(code), ["7490", "475", "12"]);
    }

    #[test]
    fn with_no_oauth_config_the_report_points_at_the_sign_in_app() {
        let mut f = Found::default();
        read(
            r#"const c={AUTH_URL:"https://id.example-app.net/sign-in",API_BASE:"https://api.example-app.net"};"#,
            &mut f,
        );
        let r = report(&["x".into()], &f);
        assert!(
            r.contains("site_scan https://id.example-app.net/sign-in"),
            "{r}"
        );
    }
}
