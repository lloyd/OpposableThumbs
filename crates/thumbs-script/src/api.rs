//! `api_map`: every call a site's API takes, from the code of its own web
//! app.  The code names the calls behind every screen, so this needs no
//! sign-in, nobody clicking through the site, and no model reading bundles.
//! Recordings of the site add what they saw and say which host is which.
//! The operations go in `operations.json` beside the adapter's manifest,
//! which a manifest written later keeps.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_map::{Op, Protocol, find::shape, graphql};
use thumbs_proto::ToolSpec;

use crate::adapter::{Adapter, Operation, lua_str};
use crate::capture::Exchange;
use crate::connect::{HttpRequest, Net};
use crate::learn::{Learn, spec, word};
use crate::map::{register, status};
use crate::openapi::ident;
use crate::research::fetchable;

pub const FILE: &str = "operations.json";

/// The pages of one app to read, and the reads tried to see if they work.
const PAGES: usize = 4;
const TRIES: usize = 25;
/// Bases to try for a site's API, and the reads each is tried with.
const BASES: usize = 8;
const SAMPLE: usize = 6;

/// Words of a call that isn't a read, whatever its method.
const ACTS: &[&str] = &[
    "logout",
    "log_out",
    "signout",
    "sign_out",
    "delete",
    "remove",
    "unsubscribe",
    "cancel",
    "confirm",
    "add",
    "dismiss",
    "complete",
    "invite",
    "join",
    "leave",
    "mark",
    "set_",
    "send",
    "accept",
    "reject",
    "revoke",
    "reset",
    "verify",
    "start",
    "stop",
    "create",
    "update",
    "oauth",
    "authorize",
    "login",
    "callback",
    "export",
    "download",
    "logoff",
    "approve",
    "auth",
    "token",
    "session",
    "magic",
    "save",
    "publish",
    "upsert",
    "insert",
    "vote",
    "import",
    "edit",
    "change",
    "switch",
    "upload",
    "request",
    "run",
    "submit",
    "refresh",
    "pay",
    "purchase",
    "checkout",
    "trigger",
    "enable",
    "disable",
    "assign",
    "archive",
    "restore",
    "clear",
    "sync",
    "generate",
    "toggle",
    "follow",
    "share",
    "impersonate",
];

pub fn host(url: &str) -> &str {
    url.split("://")
        .nth(1)
        .unwrap_or("")
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
}

/// A host the site's people use and its users don't: staging, test, internal.
/// What the app's code names there isn't asked.
pub fn backstage(host: &str) -> bool {
    const BACK: &[&str] = &[
        "staging",
        "stage",
        "dev",
        "develop",
        "qa",
        "test",
        "testing",
        "internal",
        "local",
        "localhost",
        "svc",
        "sandbox",
        "preprod",
        "uat",
        "canary",
        "corp",
    ];
    host.split(['.', '-'])
        .any(|l| BACK.contains(&l.to_ascii_lowercase().as_str()))
}

/// The part of a host one owner has: `example.com`, `example.co.uk`.
pub fn owner(host: &str) -> String {
    let l: Vec<&str> = host.split(':').next().unwrap_or(host).split('.').collect();
    let n = match l.as_slice() {
        [.., second, last] if last.len() == 2 && second.len() <= 3 => 3,
        _ => 2,
    };
    l[l.len().saturating_sub(n)..].join(".")
}

fn path(url: &str) -> &str {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let p = rest.find('/').map_or("/", |i| &rest[i..]);
    p.split(['?', '#']).next().unwrap_or(p)
}

/// A segment that names one thing: a number, a uuid, a long code.
fn id(seg: &str) -> bool {
    let digits = seg.bytes().filter(u8::is_ascii_digit).count();
    !seg.is_empty()
        && (digits == seg.len()
            || (seg.len() >= 16
                && digits >= 3
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)))
            || seg.contains("{{"))
}

fn fits(shape: &str, path: &str) -> bool {
    let (a, b): (Vec<&str>, Vec<&str>) = (shape.split('/').collect(), path.split('/').collect());
    a.len() == b.len()
        && a.iter()
            .zip(&b)
            .all(|(a, b)| a == b || (a.contains("{}") && !b.is_empty()))
}

/// What a recording says of one GraphQL request: its name, kind and text.
fn asked(ex: &Exchange) -> Option<(String, Op)> {
    let body: Json = serde_json::from_str(ex.request_body.as_deref()?).ok()?;
    let name = crate::fake::graphql(ex.request_body.as_deref()?)?;
    let text = body["query"].as_str().unwrap_or("");
    let hash = body["extensions"]["persistedQuery"]["sha256Hash"].as_str();
    let doc = match (text.is_empty(), hash) {
        (false, _) => text.to_string(),
        (true, Some(h)) => format!("#persisted {h}"),
        _ => return None,
    };
    let kind = if text.trim_start().starts_with("mutation") {
        "mutation"
    } else {
        "query"
    };
    let op = Op {
        protocol: Protocol::GraphQl,
        method: kind.into(),
        name: name.clone(),
        vars: graphql::variables(&doc),
        doc,
        ..Op::default()
    };
    Some((name, op))
}

/// The hosts and folders relative paths turn out to be under, by how often
/// the recordings show it.
fn bases(ops: &[Op], seen: &[&Exchange]) -> Vec<String> {
    let shapes: Vec<String> = ops
        .iter()
        .filter(|o| o.protocol != Protocol::GraphQl && !o.base.starts_with("http"))
        .map(|o| shape(&o.path))
        .filter(|s| s.len() > 4)
        .collect();
    let mut votes: BTreeMap<String, usize> = BTreeMap::new();
    for ex in seen {
        let full = path(&ex.url);
        let at: Vec<usize> = full.match_indices('/').map(|m| m.0).take(4).collect();
        for i in at {
            if shapes.iter().any(|s| fits(s, &full[i..])) {
                let origin = ex.url.split('/').take(3).collect::<Vec<_>>().join("/");
                *votes.entry(format!("{origin}{}", &full[..i])).or_default() += 1;
                break;
            }
        }
    }
    let mut out: Vec<(String, usize)> = votes.into_iter().collect();
    out.sort_by_key(|v| std::cmp::Reverse(v.1));
    out.into_iter().map(|v| v.0).collect()
}

/// Where the code says GraphQL goes: a whole URL on the site, or a path.
pub fn endpoint(files: &[(String, String)], site: &str) -> Option<String> {
    let mut whole: BTreeMap<String, usize> = BTreeMap::new();
    let mut bare: BTreeMap<String, usize> = BTreeMap::new();
    for (_, code) in files {
        for (i, _) in code.match_indices("graphql") {
            let start = code[..i].rfind(['"', '\'', '`']).map_or(i, |s| s + 1);
            let end = code[i..].find(['"', '\'', '`', '?']).map_or(i, |e| i + e);
            let Some(s) = code
                .get(start..end)
                .filter(|s| s.len() < 120 && !s.contains([' ', '$', '{', '\n']))
            else {
                continue;
            };
            if s.starts_with("https://") && owner(host(s)) == site {
                *whole.entry(s.into()).or_default() += 1;
            } else if s.starts_with('/') && !s.ends_with(".js") && !s.ends_with(".json") {
                *bare.entry(s.into()).or_default() += 1;
            }
        }
    }
    let best = |m: BTreeMap<String, usize>| m.into_iter().max_by_key(|x| x.1).map(|x| x.0);
    best(whole).or_else(|| best(bare))
}

/// Bases to try for paths the code gives no host, likeliest first: folders the
/// page is in, API roots the code names, and the site's other hosts.
pub fn candidates(files: &[(String, String)], page: &str) -> Vec<String> {
    let origin = page.split('/').take(3).collect::<Vec<_>>().join("/");
    let site = owner(host(page));
    let root = |s: &str| {
        matches!(s, "" | "api" | "rest" | "web" | "public" | "private")
            || s.strip_prefix('v')
                .is_some_and(|n| n.len() < 3 && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let mut votes: BTreeMap<String, usize> = BTreeMap::new();
    for (_, code) in files {
        for start in ["/api", "/rest", "/v1", "/v2", "/v3", "/v4", "https://"] {
            for (i, _) in code.match_indices(start) {
                let Some(q) = code[..i]
                    .chars()
                    .next_back()
                    .filter(|c| "\"'`".contains(*c))
                else {
                    continue;
                };
                let Some(lit) = code[i..].find(q).and_then(|e| code.get(i..i + e)) else {
                    continue;
                };
                let lit = lit.trim_end_matches('/');
                let clean = lit.len() < 60
                    && lit
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b":/.-_".contains(&b));
                if !clean {
                    continue;
                }
                let full = if !lit.starts_with("https://") {
                    format!("{origin}{lit}")
                } else if owner(host(lit)) == site {
                    lit.to_string()
                } else {
                    continue;
                };
                if path(&full).split('/').all(root) {
                    *votes.entry(full).or_default() += 1;
                }
            }
        }
    }
    let mut named: Vec<(String, usize)> = votes.into_iter().collect();
    named.sort_by_key(|v| std::cmp::Reverse(v.1));
    let mut out = vec![origin.clone()];
    let mut up = page
        .split(['?', '#'])
        .next()
        .unwrap_or(page)
        .trim_end_matches('/');
    while up.len() > origin.len() {
        out.push(up.to_string());
        up = &up[..up.rfind('/').unwrap_or(0)];
    }
    // The usual one is tried even when the code builds it out of sight.
    out.push(format!("{origin}/api"));
    out.extend(named.into_iter().map(|v| v.0));
    let mut seen = BTreeSet::new();
    out.retain(|b| seen.insert(b.clone()));
    out.truncate(BASES);
    out
}

/// The base under which a few reads are answered by an API rather than by the
/// app's page: JSON, if only to say who are you.
pub async fn find_base(net: &dyn Net, k: &Known, files: &[(String, String)]) -> Option<String> {
    let all = operations(k, 0);
    let origin = k.page.split('/').take(3).collect::<Vec<_>>().join("/");
    let reads: Vec<&Operation> = all
        .iter()
        .filter(|(n, o)| {
            harmless(n, o) && o.graphql.is_empty() && o.base == origin && !o.path.ends_with(".json")
        })
        .map(|(_, o)| o)
        .collect();
    let step = (reads.len() / SAMPLE).max(1);
    let reads: Vec<&Operation> = reads.into_iter().step_by(step).take(SAMPLE).collect();
    let mut best = (0, None);
    for base in candidates(files, &k.page) {
        let under = path(&format!("{base}/")).trim_end_matches('/').to_string();
        let mut score = 0;
        for o in &reads {
            // It has this base in it already.
            if !under.is_empty() && o.path.starts_with(&under) {
                continue;
            }
            let req = HttpRequest {
                method: "GET".into(),
                url: format!("{base}{}", o.path),
                headers: vec![("Accept".into(), "application/json".into())],
                body: None,
            };
            let Ok(r) = net.send(&req).await else { break };
            let json = r.body.trim_start().starts_with(['{', '[']);
            score += match r.status {
                429 => return best.1,
                200..=299 if json => 3,
                401 | 403 => 1 + json as usize,
                // Even "no such thing" is the API's to say, where the app's
                // page answers everything else.
                _ if json => 1,
                _ => 0,
            };
        }
        if score > best.0 {
            best = (score, Some(base));
        }
    }
    // An API of POSTs answers none of those.  What the code calls its root
    // still beats the page's own address, which only gave pages.
    best.1.or_else(|| {
        let named = candidates(files, &k.page);
        named
            .into_iter()
            .find(|b| !reads.is_empty() && !k.page.starts_with(b.as_str()))
    })
}

/// Everything known of one site, before it's operations.
#[derive(Default)]
pub struct Known {
    pub ops: Vec<Op>,
    pub seen: Vec<Exchange>,
    /// The page the app was read from.
    pub page: String,
    /// Where GraphQL goes and relative paths start, if the code or the
    /// caller says.
    pub graphql: Option<String>,
    pub base: Option<String>,
    /// Apollo's client, which adds `__typename` to what it sends.
    pub apollo: bool,
}

/// The site's calls as an adapter's operations.
pub fn operations(k: &Known, prefix: usize) -> BTreeMap<String, Operation> {
    let site = owner(host(&k.page));
    let origin: String = k.page.split('/').take(3).collect::<Vec<_>>().join("/");
    let seen: Vec<&Exchange> = k
        .seen
        .iter()
        .filter(|e| owner(host(&e.url)) == site)
        .collect();
    let mut ops: Vec<Op> = k.ops.clone();
    // A recording's own text wins: it's what the server took.
    let mut at: BTreeMap<String, String> = BTreeMap::new();
    let mut sent = BTreeSet::new();
    for ex in &seen {
        let Some((name, op)) = asked(ex) else {
            continue;
        };
        at.insert(name.clone(), ex.url.split('?').next().unwrap_or("").into());
        // One the cleaner took a word out of isn't what the server took.
        if op.doc.contains("{{") {
            continue;
        }
        sent.insert(name.clone());
        match ops
            .iter_mut()
            .find(|o| o.protocol == Protocol::GraphQl && o.name == name)
        {
            Some(o) => *o = op,
            None => ops.push(op),
        }
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for u in at.values() {
        *counts.entry(u).or_default() += 1;
    }
    let absolute = |u: &str| {
        if u.starts_with('/') {
            format!("{origin}{u}")
        } else {
            u.to_string()
        }
    };
    let gql = counts
        .into_iter()
        .max_by_key(|c| c.1)
        .map(|c| c.0.to_string())
        .or_else(|| k.graphql.as_deref().map(absolute))
        .unwrap_or_else(|| format!("{origin}/graphql"));
    let guess = bases(&ops, &seen);
    let base = k
        .base
        .clone()
        .or_else(|| guess.first().cloned())
        .unwrap_or(origin.clone());
    let mut out: BTreeMap<String, Operation> = BTreeMap::new();
    let mut put = |raw: &str, op: Operation| {
        let mut name = ident(raw, 60usize.saturating_sub(prefix));
        let mut n = 1;
        while out.contains_key(&name) {
            n += 1;
            name = format!("{}_{n}", ident(raw, 57usize.saturating_sub(prefix)));
        }
        out.insert(name, op);
    };
    let mut known: BTreeSet<(String, String)> = BTreeSet::new();
    for o in &ops {
        if o.protocol == Protocol::GraphQl {
            if !o.missing.is_empty() || o.method == "subscription" {
                continue;
            }
            let was = sent.contains(&o.name);
            let doc = if was {
                o.doc.clone()
            } else {
                graphql::print(&o.doc, k.apollo)
            };
            let changes = o.method == "mutation";
            put(
                &spaced(&o.name),
                Operation {
                    method: "POST".into(),
                    path: String::new(),
                    base: at.get(&o.name).cloned().unwrap_or_else(|| gql.clone()),
                    description: format!(
                        "{} {}.{}",
                        if changes {
                            "Changes data: GraphQL mutation"
                        } else {
                            "Reads: GraphQL query"
                        },
                        spaced(&o.name).replace('_', " "),
                        fields(&doc),
                    ),
                    vars: o.vars.iter().cloned().collect(),
                    graphql: doc,
                    ..Operation::default()
                },
            );
            continue;
        }
        let whole = o.base.starts_with("http");
        if whole && (owner(host(&o.base)) != site || o.base.contains('{')) {
            continue;
        }
        let b = if whole { o.base.clone() } else { base.clone() };
        if o.path.contains("graphql")
            || o.path.starts_with("/{") && o.path.matches('/').count() == 1
        {
            continue;
        }
        // A path that starts the way the base ends has it already.
        let p = o.path.clone();
        let under = path(&format!("{b}/")).trim_end_matches('/').to_string();
        let first = |x: &str| x.split('/').nth(1).unwrap_or("").to_string();
        let b = if under.len() > 1 && first(&under) == first(&p) {
            b[..b.len() - under.len()].to_string()
        } else {
            b
        };
        known.insert((
            o.method.clone(),
            shape(&format!(
                "{}{p}",
                path(&format!("{b}/")).trim_end_matches('/')
            )),
        ));
        let mut said = format!(
            "{}{} {}",
            if o.method == "GET" {
                ""
            } else {
                "Changes data: "
            },
            o.method,
            o.path
        );
        if !o.body.is_empty() {
            said.push_str(&format!(". Body: {}", o.body.join(", ")));
        }
        let query = match o.protocol {
            Protocol::Trpc if o.method == "GET" => vec!["input".to_string()],
            _ => o.query.clone(),
        };
        put(
            &format!("{}_{}", o.method, o.path),
            Operation {
                method: o.method.clone(),
                path: p,
                base: b,
                description: said,
                query,
                ..Operation::default()
            },
        );
    }
    for ex in &seen {
        let p = path(&ex.url);
        if asked(ex).is_some()
            || ex.status >= 400
            || p.contains("graphql")
            || ex.mime.contains("html")
            || p.len() < 3
        {
            continue;
        }
        if known.iter().any(|(m, s)| *m == ex.method && fits(s, p)) {
            continue;
        }
        let mut n = 0;
        let mut prev = "";
        let path: Vec<String> = p
            .split('/')
            .map(|s| {
                let was = std::mem::replace(&mut prev, s);
                if !id(s) {
                    return s.to_string();
                }
                n += 1;
                let of = ident(was, 20);
                if of.is_empty() || id(was) {
                    format!("{{id{n}}}")
                } else {
                    format!("{{{of}_id}}")
                }
            })
            .collect();
        let path = path.join("/");
        known.insert((ex.method.clone(), shape(&path)));
        let query: Vec<String> = ex
            .url
            .split_once('?')
            .map_or("", |q| q.1)
            .split('&')
            .filter_map(|q| q.split('=').next())
            .filter(|q| !q.is_empty() && q.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
            .map(String::from)
            .collect();
        put(
            &format!("{}_{path}", ex.method),
            Operation {
                method: ex.method.clone(),
                base: ex.url.split('/').take(3).collect::<Vec<_>>().join("/"),
                description: format!("{} {path}, seen in a recording", ex.method),
                path,
                query,
                ..Operation::default()
            },
        );
    }
    out
}

/// `getUserTeams` as `get_user_teams`.
fn spaced(name: &str) -> String {
    let mut out = String::new();
    let mut low = false;
    for c in name.chars() {
        if c.is_ascii_uppercase() && low {
            out.push('_');
        }
        low = c.is_ascii_lowercase() || c.is_ascii_digit();
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// The first few fields a query asks for, which say what it's about.
fn fields(doc: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for l in doc.lines().skip(1) {
        let w = l.trim().split(['(', ' ', ':']).next().unwrap_or("");
        if w.len() > 2 && !w.starts_with(['.', '_', '$', '}']) && !out.contains(&w) {
            out.push(w);
        }
        if out.len() == 12 {
            break;
        }
    }
    if out.is_empty() {
        String::new()
    } else {
        format!(" Fields: {}", out.join(", "))
    }
}

/// Whether running it can only read, and needs nothing to run.
pub fn harmless(name: &str, op: &Operation) -> bool {
    let reads = match op.graphql.is_empty() {
        true => op.method == "GET" && !op.path.contains('{'),
        false => op.description.starts_with("Reads") && !op.vars.values().any(|t| t.ends_with('!')),
    };
    let text = format!("{name} {}", op.path).to_ascii_lowercase();
    reads && !ACTS.iter().any(|a| text.contains(a))
}

pub struct ApiMap(pub Arc<Learn>);

#[async_trait]
impl Tool for ApiMap {
    fn spec(&self) -> ToolSpec {
        spec(
            "api_map",
            "Map a site's whole private API from its web app's own code: reads every script the \
             app can load and finds every REST and GraphQL call in them, with the exact query \
             text, in under a minute. Needs no sign-in and no recording, and uses any recordings \
             of the site there are. Every call becomes an operation of the connection, found \
             with adapter_ops and called as ops.<operation>{...}. Map again after a recording or \
             on another page of the app and it adds to what's there. With ask, it asks the \
             site's GraphQL server for its schema, signed in if the connection can. With check, \
             it tries some reads that need no input and says which work; it never runs a call \
             that changes anything.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The connection's name, one per site"},
                    "url": {"type": "string", "description": "The web app's page, where signing in leads, such as https://app.example.com"},
                    "base_url": {"type": "string", "description": "Where its API's paths start, if you know"},
                    "graphql_url": {"type": "string", "description": "Where its GraphQL goes, if you know"},
                    "ask": {"type": "boolean"},
                    "check": {"type": "boolean"}
                },
                "required": ["name", "url"]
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

impl ApiMap {
    /// The site's recordings: the connection's own, and those named for it.
    fn captures(&self, name: &str) -> BTreeSet<String> {
        let Ok(dir) = std::fs::read_dir(self.0.captures.dir()) else {
            return BTreeSet::new();
        };
        dir.flatten()
            .filter_map(|e| {
                let file = e.file_name().to_string_lossy().into_owned();
                let c = file
                    .strip_suffix(".jsonl")
                    .or_else(|| file.strip_suffix(".scripts"))?;
                (c == name || c.starts_with(&format!("{name}_"))).then(|| c.to_string())
            })
            .collect()
    }

    fn recordings(&self, name: &str) -> Vec<Exchange> {
        self.captures(name)
            .iter()
            .flat_map(|c| self.0.captures.read(c).unwrap_or_default())
            .collect()
    }

    async fn map(&self, cx: &ToolCx, input: Json) -> Result<String, String> {
        let name = input["name"].as_str().unwrap_or("").trim();
        let url = input["url"].as_str().unwrap_or("").trim();
        if !word(name) || !fetchable(url) {
            return Err("api_map needs a name (letters, digits and _) and an https url".into());
        }
        if crate::packed::reserved(name) {
            return Err(format!(
                "{name} is a connector that ships with thumbs: pick another name"
            ));
        }
        let given = |k: &str| {
            input[k]
                .as_str()
                .map(|s| s.trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty())
        };
        let site = owner(host(url));
        let mut k = Known {
            seen: self.recordings(name),
            base: given("base_url"),
            ..Known::default()
        };
        // A recording says which pages of the site called its API.
        let mut pages = vec![url.to_string()];
        for ex in &k.seen {
            for (h, v) in &ex.request_headers {
                if h.eq_ignore_ascii_case("origin")
                    && fetchable(v)
                    && owner(host(v)) == site
                    && !pages.iter().any(|p| host(p) == host(v))
                    && pages.len() < PAGES
                {
                    pages.push(format!("{v}/"));
                }
            }
        }
        // And which scripts the signed-in app loads, which anyone can read but
        // only a signed-in page names.
        let scripts: BTreeSet<String> = self
            .captures(name)
            .iter()
            .flat_map(|c| self.0.captures.scripts(c))
            .filter(|u| fetchable(u) && !u.contains("{{"))
            .collect();
        let scripts: Vec<String> = scripts.into_iter().collect();
        status(cx, &format!("Reading {site}'s web app"));
        let mut files: Vec<(String, String)> = Vec::new();
        let mut had = BTreeSet::new();
        let mut missed = 0;
        let mut failed = Vec::new();
        let mut htmls = Vec::new();
        for p in &pages {
            let crawled = tokio::select! {
                _ = cx.cancel.cancelled() => return Err("cancelled".into()),
                c = crate::crawl::crawl(self.0.web(), p, if had.is_empty() { &scripts } else { &[] }) => c,
            };
            match crawled {
                Ok(c) => {
                    if k.page.is_empty() {
                        k.page = c.url.clone();
                    }
                    missed += c.missed.len();
                    htmls.push((format!("{}#page", c.url), c.page));
                    files.extend(
                        c.files
                            .into_iter()
                            .filter(|f| had.insert(f.url.clone()))
                            .map(|f| (f.url, f.body)),
                    );
                }
                Err(e) => failed.push(format!("{p}: {e}")),
            }
        }
        // A page can send a visitor elsewhere to sign in; the site is the one asked for.
        if owner(host(&k.page)) != site {
            k.page = url.to_string();
        }
        if files.is_empty() && k.seen.is_empty() {
            return Err(format!("nothing to read: {}", failed.join("; ")));
        }
        let bytes: usize = files.iter().map(|f| f.1.len()).sum();
        status(cx, &format!("Finding the calls in {} scripts", files.len()));
        k.graphql = given("graphql_url").or_else(|| endpoint(&files, &site));
        k.apollo = files.iter().any(|f| f.1.contains("addTypename"));
        let scripts = files.len();
        files.extend(htmls);
        let (ops, files) =
            tokio::task::spawn_blocking(move || (thumbs_map::read(&files[..scripts]), files))
                .await
                .map_err(|e| format!("reading the app's code: {e}"))?;
        k.ops = ops;
        if k.base.is_none() && k.seen.is_empty() {
            status(cx, "Finding where its API answers");
            k.base = find_base(self.0.web().as_ref(), &k, &files).await;
        }
        let dir = self.0.dir.join(name);
        let err = |e: std::io::Error| format!("{}: {e}", dir.display());
        let mut found = operations(&k, name.len());
        usual(&k.seen, &mut found);
        let mut notes = Vec::new();
        let mut all = load(&dir)?;
        let before = all.len();
        merge(&mut all, found);
        std::fs::create_dir_all(dir.join("tools")).map_err(err)?;
        // Ours and unsigned, it's written again once a recording kept a session.
        let session = self.0.captures.session(name);
        // Where the browser sent it: nowhere else gets it.
        let carried: Vec<String> = session.as_ref().map_or(vec![], |h| {
            let hosts: BTreeSet<String> = self
                .0
                .captures
                .read(name)
                .unwrap_or_default()
                .iter()
                .filter(|e| {
                    e.request_headers
                        .iter()
                        .any(|(k, _)| k.eq_ignore_ascii_case(h))
                })
                .map(|e| host(&e.url).to_ascii_lowercase())
                .filter(|h| !h.is_empty())
                .collect();
            if hosts.is_empty() {
                vec![host(&k.page).to_ascii_lowercase()]
            } else {
                hosts.into_iter().collect()
            }
        });
        let was = std::fs::read_to_string(dir.join("adapter.lua")).ok();
        let ours = was.as_deref().is_none_or(|t| {
            t.starts_with("-- Mapped from the site's web app")
                && !(t.contains("auth =") && t.contains("only the hosts it went to"))
        });
        if was.is_none() || ours && session.is_some() {
            std::fs::write(
                dir.join("adapter.lua"),
                crate::tidy(&manifest(
                    name,
                    &k,
                    &all,
                    session.as_deref().map(|h| (h, &carried[..])),
                )),
            )
            .map_err(err)?;
        }
        save(&dir, &all)?;
        let mut a = self.0.adapters.insert(self.0.load(&dir).await?);
        if input["ask"].as_bool().unwrap_or(false) {
            match self.ask(cx, &a, &all, &k).await {
                Ok(schema) => {
                    notes.push(format!(
                        "Its GraphQL server gave its schema: {} calls.",
                        schema.len()
                    ));
                    merge(&mut all, schema);
                    save(&dir, &all)?;
                    a = self.0.adapters.insert(self.0.load(&dir).await?);
                }
                Err(e) => notes.push(format!("Its GraphQL server didn't give its schema: {e}.")),
            }
        }
        let names = register(cx, &a, None).await?;
        let hosts: BTreeSet<&str> = all
            .values()
            .map(|o| host(&o.base))
            .filter(|h| !h.is_empty())
            .collect();
        let shut: Vec<&str> = hosts
            .iter()
            .copied()
            .filter(|h| !a.spec.hosts.iter().any(|x| x == h))
            .collect();
        if !shut.is_empty() {
            notes.push(format!(
                "Some calls go to hosts the manifest doesn't list, and won't run until it does: {}.",
                shut.join(", ")
            ));
        }
        if a.connect.auth.is_none() {
            notes.push("The manifest has no sign-in yet; add auth with adapter_write, which keeps these operations.".into());
        }
        if missed > 0 {
            notes.push(format!("{missed} scripts it named couldn't be read."));
        }
        notes.extend(failed);
        if input["check"].as_bool().unwrap_or(false) {
            notes.push(self.check(cx, &a, &all).await);
        }
        let gql = all.values().filter(|o| !o.graphql.is_empty()).count();
        status(cx, &format!("Mapped {} calls of {site}'s API", all.len()));
        Ok(format!(
            "Mapped {name}: {} operations ({} REST, {gql} GraphQL; {} new) from {scripts} scripts, {} KB; {} tools. \
             Hosts: {}. Find them with adapter_ops.\n{}",
            all.len(),
            all.len() - gql,
            all.len().saturating_sub(before),
            bytes / 1024,
            names.len(),
            hosts.into_iter().collect::<Vec<_>>().join(", "),
            notes.join("\n")
        ))
    }

    async fn send(cx: &ToolCx, a: &Adapter, src: &str) -> Result<Json, String> {
        let c = a.connect_for(&cx.session);
        crate::run(
            src,
            json!({}),
            Arc::new(c),
            crate::Budget::default(),
            cx.cancel.clone(),
        )
        .await
        .map(|r| r.value)
        .map_err(|e| e.to_string())
    }

    async fn ask(
        &self,
        cx: &ToolCx,
        a: &Adapter,
        all: &BTreeMap<String, Operation>,
        k: &Known,
    ) -> Result<BTreeMap<String, Operation>, String> {
        let at = k
            .graphql
            .clone()
            .filter(|u| u.starts_with("http"))
            .or_else(|| {
                all.values()
                    .find(|o| !o.graphql.is_empty() && !o.base.contains("/admin"))
                    .map(|o| o.base.clone())
            })
            .filter(|u| !backstage(host(u)) && !u.contains("/admin"))
            .ok_or("no GraphQL here")?;
        let op = Operation {
            method: "POST".into(),
            base: at.clone(),
            graphql: graphql::ASK.into(),
            ..Operation::default()
        };
        let r = Self::send(cx, a, &a.operation_source("schema", &op)).await?;
        let data = &r["body"]["data"];
        if data["__schema"].is_null() {
            let said = r["body"].to_string();
            let said: String = said.chars().take(200).collect();
            return Err(format!("it answered {} {said}", r["status"]));
        }
        let known = Known {
            ops: graphql::from_schema(data),
            page: k.page.clone(),
            graphql: Some(at),
            ..Known::default()
        };
        Ok(operations(&known, a.spec.name.len()))
    }

    /// Tries reads that need no input, one at a time, and says what came back.
    async fn check(&self, cx: &ToolCx, a: &Adapter, all: &BTreeMap<String, Operation>) -> String {
        let mut lines = Vec::new();
        let mut ok = 0;
        let reads = all.iter().filter(|(n, o)| {
            harmless(n, o)
                && !backstage(host(&o.base))
                && a.spec.hosts.iter().any(|h| h == host(&o.base))
        });
        for (n, op) in reads.take(TRIES) {
            let line = match Self::send(cx, a, &a.operation_source(n, op)).await {
                Ok(r) => {
                    let good = r["status"].as_u64().is_some_and(|s| s < 300)
                        && r["body"]["errors"].is_null();
                    ok += good as usize;
                    let top = r["body"]
                        .as_object()
                        .map(|m| m.keys().take(6).cloned().collect::<Vec<_>>().join(", "));
                    // What went wrong says whether to sign in, ask, or leave it.
                    let why = r["body"]["errors"][0]["message"]
                        .as_str()
                        .or(r["body"]["message"].as_str())
                        .or(r["body"]["detail"].as_str())
                        .filter(|_| !good)
                        .map(|m| format!(": {}", m.chars().take(120).collect::<String>()))
                        .unwrap_or_default();
                    format!("  {n}: {} {}{why}", r["status"], top.unwrap_or_default())
                }
                Err(e) => format!("  {n}: {}", e.lines().next().unwrap_or("")),
            };
            lines.push(line);
        }
        format!(
            "{ok} of {} reads tried work:\n{}",
            lines.len(),
            lines.join("\n")
        )
    }
}

/// An adapter's mapped operations; none when it has no map.
pub fn load(dir: &std::path::Path) -> Result<BTreeMap<String, Operation>, String> {
    let at = dir.join(FILE);
    match std::fs::read_to_string(&at) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{}: {e}", at.display())),
        Err(_) => Ok(BTreeMap::new()),
    }
}

fn save(dir: &std::path::Path, ops: &BTreeMap<String, Operation>) -> Result<(), String> {
    let at = dir.join(FILE);
    let text = serde_json::to_string_pretty(ops).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!("{FILE}.new"));
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, &at))
        .map_err(|e| format!("{}: {e}", at.display()))
}

/// Adds `new` to `all`.  The same name is the same call, read again.
fn merge(all: &mut BTreeMap<String, Operation>, new: BTreeMap<String, Operation>) {
    all.extend(new);
}

/// Plain headers the browser sent with every data call to a host, such as
/// `X-Requested-With`: an app's server may answer 406 to a call without them.
/// What a recording kept secret, and what the browser adds itself, stay out.
/// Per host: data calls seen, and each header's first value with how often it came.
type Usual = BTreeMap<String, (usize, BTreeMap<String, (String, usize)>)>;

fn usual(seen: &[Exchange], ops: &mut BTreeMap<String, Operation>) {
    const OWN: &[&str] = &[
        "cookie",
        "authorization",
        "referer",
        "origin",
        "user-agent",
        "content-type",
        "content-length",
        "accept-encoding",
        "accept-language",
        "priority",
        "host",
        "connection",
        "cache-control",
        "pragma",
        "if-none-match",
        "if-modified-since",
    ];
    let mut by: Usual = BTreeMap::new();
    for e in seen {
        let page = e
            .request_headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("accept") && v.starts_with("text/html"));
        if page {
            continue;
        }
        let at = by.entry(host(&e.url).to_ascii_lowercase()).or_default();
        at.0 += 1;
        for (k, v) in &e.request_headers {
            let k = k.to_ascii_lowercase();
            if k.starts_with(':')
                || k.starts_with("sec-")
                || OWN.contains(&k.as_str())
                || v.contains("{{")
            {
                continue;
            }
            let h = at.1.entry(k).or_insert_with(|| (v.clone(), 0));
            if h.0 == *v {
                h.1 += 1;
            }
        }
    }
    for op in ops.values_mut() {
        let Some((n, hs)) = by.get(&host(&op.base).to_ascii_lowercase()) else {
            continue;
        };
        for (k, (v, c)) in hs {
            if *n > 1 && c == n && !op.headers.keys().any(|h| h.eq_ignore_ascii_case(k)) {
                op.headers.insert(k.clone(), v.clone());
            }
        }
    }
}

/// `session` is the header a recording kept the user's signed-in session
/// as, and the hosts the browser sent it to; the vault holds it as the
/// adapter's token, sent whole, and only there.
fn manifest(
    name: &str,
    k: &Known,
    ops: &BTreeMap<String, Operation>,
    session: Option<(&str, &[String])>,
) -> String {
    let hosts: BTreeSet<String> = ops
        .values()
        .map(|o| host(&o.base))
        .chain([host(&k.page)])
        .filter(|h| !h.is_empty())
        .map(lua_str)
        .collect();
    let origin: String = k.page.split('/').take(3).collect::<Vec<_>>().join("/");
    format!(
        "-- Mapped from the site's web app; {FILE} has its operations.\nreturn {{\n  name = {},\n  description = {},\n  hosts = {{{}}},\n  base_url = {},\n{}}}\n",
        lua_str(name),
        lua_str(&format!("{} web app", owner(host(&k.page)))),
        hosts.into_iter().collect::<Vec<_>>().join(", "),
        lua_str(&origin),
        session.map_or(String::new(), |(h, to)| format!(
            "  -- The session goes with only the hosts it went to.\n  auth = {{send = {{header = {}, hosts = {{{}}}}}}},\n",
            lua_str(h),
            to.iter().map(|t| lua_str(t)).collect::<Vec<_>>().join(", ")
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(src: &str) -> Vec<Op> {
        thumbs_map::read(&[("https://app.example.com/a.js".into(), src.into())])
    }

    #[test]
    fn code_and_a_recording_make_one_set_of_operations() {
        let k = Known {
            ops: code(
                "const c=gql`query GetTeams($n: Int!){teams(first:$n){id name}}`;\
                 function f(id){return fetch(`/teams/${id}/events`,{method:'POST',body:JSON.stringify({title:1})})}\
                 fetch('https://tracker.other.com/v1/collect')",
            ),
            seen: vec![
                Exchange {
                    method: "POST".into(),
                    url: "https://api.example.com/v2/teams/42/events".into(),
                    status: 200,
                    ..Exchange::default()
                },
                Exchange {
                    method: "GET".into(),
                    url: "https://api.example.com/v2/rooms/9/seats?page=1".into(),
                    status: 200,
                    ..Exchange::default()
                },
            ],
            page: "https://app.example.com/".into(),
            graphql: Some("https://api.example.com/graphql".into()),
            apollo: true,
            ..Known::default()
        };
        let ops = operations(&k, 4);
        let names: Vec<&str> = ops.keys().map(String::as_str).collect();
        assert_eq!(names.len(), 3, "{names:?}");
        let teams = &ops["get_teams"];
        assert_eq!(teams.base, "https://api.example.com/graphql");
        assert_eq!(teams.vars["n"], "Int!");
        assert!(
            teams.graphql.contains("    name\n    __typename\n"),
            "{}",
            teams.graphql
        );
        let post = ops
            .values()
            .find(|o| o.method == "POST" && o.graphql.is_empty())
            .unwrap();
        assert_eq!(post.base, "https://api.example.com/v2");
        let seats = ops.values().find(|o| o.path.contains("seats")).unwrap();
        assert_eq!(seats.path, "/v2/rooms/{rooms_id}/seats");
        assert_eq!(seats.query, ["page"]);
    }

    #[test]
    fn only_reads_that_need_nothing_are_tried() {
        let get = |p: &str| Operation {
            method: "GET".into(),
            path: p.into(),
            ..Operation::default()
        };
        assert!(harmless("get_me", &get("/me")));
        assert!(!harmless("get_logout", &get("/logout")));
        assert!(!harmless("get_save", &get("/api/saveContactName")));
        assert!(!harmless(
            "get_api_auth_from_hash",
            &get("/api/auth_from_hash/395cd6")
        ));
        assert!(!harmless("get_team", &get("/teams/{id}")));
        let mutation = Operation {
            method: "POST".into(),
            graphql: "mutation A { a }".into(),
            description: "Changes data: GraphQL mutation a.".into(),
            ..Operation::default()
        };
        assert!(!harmless("a", &mutation));
    }

    struct Echo;

    #[async_trait]
    impl crate::connect::Net for Echo {
        async fn send(
            &self,
            r: &crate::connect::HttpRequest,
        ) -> Result<crate::connect::HttpResponse, String> {
            Ok(crate::connect::HttpResponse {
                status: 200,
                headers: vec![],
                body: json!({"url": r.url, "sent": r.body.as_deref().and_then(|b| serde_json::from_str::<Json>(b).ok())}).to_string(),
            })
        }
    }

    #[tokio::test]
    async fn a_mapped_query_is_sent_to_the_letter() {
        let dir = std::env::temp_dir().join(format!("thumbs-api-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let q = "query A($n: Int) {\n  a(n: $n, s: \"}\\\"\")\n}";
        let op = |graphql: &str| Operation {
            method: "POST".into(),
            base: "https://api.example.com/g".into(),
            graphql: graphql.into(),
            ..Operation::default()
        };
        let ops = BTreeMap::from([("a".into(), op(q)), ("p".into(), op("#persisted abc"))]);
        std::fs::write(
            dir.join("adapter.lua"),
            r#"return {name = "t", hosts = {"api.example.com"}, base_url = "https://api.example.com"}"#,
        )
        .unwrap();
        save(&dir, &ops).unwrap();
        let vault: Arc<dyn crate::auth::Vault> = Arc::new(crate::auth::MemVault::default());
        let a = Adapter::load(&dir, Arc::new(Echo), vault).await.unwrap();
        let src = a.with_ops("return {ops.a{n = 2}, ops.p{}}");
        let run = crate::run(
            &src,
            Json::Null,
            Arc::new(a.connect.clone()),
            crate::Budget::default(),
            Default::default(),
        );
        let got = run.await.unwrap().value;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            got[0]["body"]["sent"],
            json!({"operationName": "A", "query": q, "variables": {"n": 2}})
        );
        assert_eq!(
            got[1]["body"]["sent"],
            json!({"extensions": {"persistedQuery": {"version": 1, "sha256Hash": "abc"}}, "variables": {}})
        );
    }

    #[test]
    fn a_site_is_who_owns_the_host() {
        assert_eq!(owner("api.example.com"), "example.com");
        assert!(backstage("www.staging.example.com"));
        let ex = |u: &str, h: &[(&str, &str)]| Exchange {
            url: u.into(),
            request_headers: h
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Exchange::default()
        };
        let xhr = [
            ("X-Requested-With", "XMLHttpRequest"),
            ("x-csrf-token", "{{secret:header.x-csrf-token}}"),
        ];
        let seen = [
            ex("https://www.example.com/a", &xhr),
            ex("https://www.example.com/b", &xhr),
            ex("https://www.example.com/", &[("accept", "text/html")]),
        ];
        let mut ops = BTreeMap::from([(
            "get_c".to_string(),
            Operation {
                method: "GET".into(),
                base: "https://www.example.com".into(),
                path: "/c".into(),
                ..Operation::default()
            },
        )]);
        usual(&seen, &mut ops);
        assert_eq!(
            ops["get_c"].headers.iter().collect::<Vec<_>>(),
            [(
                &"x-requested-with".to_string(),
                &"XMLHttpRequest".to_string()
            )],
            "a secret isn't copied"
        );
        assert!(backstage("router.graphql.discovery.svc.example.com"));
        assert!(!backstage("www.example.com") && !backstage("api.devices.example.com"));
        assert_eq!(owner("a.example.co.uk"), "example.co.uk");
    }
}
