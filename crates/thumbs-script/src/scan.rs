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
                let name: String = inner
                    .rsplit(['.', ' '])
                    .next()
                    .unwrap_or(inner)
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
                    *found.urls.entry(template(lit)).or_default() += 1;
                }
            }
        } else if path_like(lit) {
            *found.paths.entry(template(lit)).or_default() += 1;
        } else if lit.starts_with("${") {
            // `${base}/teams/${id}`: the path after the base it's joined to.
            let t = template(lit);
            if let Some(i) = t.find("}/") {
                let rest = &t[i + 1..];
                if path_like(rest) {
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
fn scripts(page: &str, base: &str) -> Vec<String> {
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
            let Some(url) = resolve(src, base, base) else {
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
    section(&mut out, "Config", found.config.iter().cloned().collect());
    section(
        &mut out,
        "Sign-in candidates",
        top(&found.urls, authish)
            .into_iter()
            .chain(top(&found.paths, authish))
            .collect(),
    );
    section(&mut out, "Full URLs", top(&found.urls, |k| !authish(k)));
    section(&mut out, "Paths", top(&found.paths, |k| !authish(k)));
    section(
        &mut out,
        "GraphQL operations",
        found.graphql.iter().take(SHOWN).cloned().collect(),
    );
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
        match scan(self.0.net.clone(), &url, more).await {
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

async fn get(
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
async fn page(net: &Arc<dyn Net>, url: &str) -> Result<(String, String), String> {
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
fn resolve(href: &str, page: &str, script: &str) -> Option<String> {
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
fn chunks(code: &str, page: &str, script: &str) -> Vec<String> {
    literals(code)
        .filter(|l| {
            l.ends_with(".js")
                && l.len() < 200
                && !l.contains(['$', '{', ' ', '*'])
                && l.chars().any(|c| c.is_ascii_alphabetic())
        })
        .filter_map(|l| resolve(l, page, script))
        .filter(|u| host_of(u) == host_of(page) || !third_party(host_of(u)))
        .collect()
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
    queue.extend(more);
    let mut read_files = if at == url {
        vec![url.to_string()]
    } else {
        vec![format!("{url} -> {at}")]
    };
    // Breadth first, a round of fetches at a time, until the cap.
    while !queue.is_empty() && seen.len() < SCRIPTS {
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
                Ok(r) if r.status < 400 && r.body.len() <= SCRIPT_MAX => {
                    read(&r.body, &mut found);
                    queue.extend(
                        chunks(&r.body, &at, &u)
                            .into_iter()
                            .filter(|c| !seen.contains(c)),
                    );
                    read_files.push(format!("{u}  ({} KB)", r.body.len() / 1024));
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
    Ok((report(&read_files, &found), n))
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
        let r = report(&["x".into()], &f);
        let sign_in = r.find("Sign-in candidates").unwrap();
        assert!(r[sign_in..].contains("/auth/login"), "{r}");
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
}
