//! Loading an adapter from its directory:
//!
//! ```text
//! <dir>/adapter.lua   returns the manifest as a table
//! <dir>/tools/*.lua   saved tools: scripts that read `args`
//! ```
//!
//! The manifest names the hosts, the base url, the operations (one HTTP call
//! or program run each, tier 1) and what each saved tool takes (tier 2).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value as Json, json};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::auth::{Auth, Recipe, Vault};
use crate::connect::{Command, Connect, Manifest, Net, Opt};
use crate::packed;
use crate::{Budget, HostFns};

/// A manifest is data: it gets no host functions.
struct NoHost;

#[async_trait]
impl HostFns for NoHost {
    async fn call(&self, name: &str, _args: Json) -> Result<Json, String> {
        Err(format!("{name} is not available while loading a manifest"))
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Spec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(deserialize_with = "list")]
    pub hosts: Vec<String>,
    /// The only requests its scripts may make, as `METHOD /path`; any, when
    /// it's left out.
    #[serde(default, deserialize_with = "list")]
    pub only: Vec<String>,
    /// Requests that only read though they aren't GETs, in `only`'s form.
    /// Any other, but a GraphQL query, is a write the node confirms.
    #[serde(default, deserialize_with = "list")]
    pub reads: Vec<String>,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub operations: BTreeMap<String, Operation>,
    #[serde(default)]
    pub tools: BTreeMap<String, ToolMeta>,
    /// How the harness logs in for the adapter's scripts.
    #[serde(default)]
    pub auth: Option<Recipe>,
    /// Default wall-time budget in seconds for this adapter's operations and tools.
    #[serde(default)]
    pub timeout_s: Option<u64>,
}

/// One HTTP call or one program run.  For a call, `{name}` in the path takes
/// the input of that name, and each name in `query` goes in the query string
/// when given.  A run is `command`, the program and the words that start it,
/// with `options` as its input, each passed as `--flag=value`.
#[derive(Clone, Debug, Default, Deserialize, serde::Serialize)]
pub struct Operation {
    #[serde(default = "get")]
    pub method: String,
    #[serde(default)]
    pub path: String,
    /// Where `path` starts, when it isn't the manifest's `base_url`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base: String,
    /// A GraphQL document to post there, its input the document's variables:
    /// exactly as given, since a server may take only those it knows.
    /// `#persisted HASH` is one the server has the text of.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub graphql: String,
    /// Its variables, by GraphQL type.
    #[serde(
        default,
        deserialize_with = "map",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub vars: BTreeMap<String, String>,
    #[serde(default)]
    pub description: String,
    #[serde(default, deserialize_with = "list")]
    pub query: Vec<String>,
    #[serde(default, deserialize_with = "map")]
    pub headers: BTreeMap<String, String>,
    /// For scripts to call as `ops.name`, and not a tool of its own.
    #[serde(default)]
    pub hidden: bool,
    #[serde(
        default,
        deserialize_with = "list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub command: Vec<String>,
    #[serde(
        default,
        deserialize_with = "shared",
        serialize_with = "unshared",
        skip_serializing_if = "no_options"
    )]
    pub options: Arc<BTreeMap<String, Opt>>,
    /// Words a person might use to ask for it, for search alone.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub keywords: String,
    /// For command operations: running it changes state and needs write confirmation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub write: bool,
    /// Wall-time budget in seconds, overriding the default 30s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<u64>,
    /// Fixed words placed after `--`, before any `rest` option, to pin a remote binary.
    #[serde(
        default,
        deserialize_with = "list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub rest_prefix: Vec<String>,
}

fn shared<'de, D, T>(d: D) -> Result<Arc<BTreeMap<String, T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    map(d).map(Arc::new)
}

fn unshared<S: serde::Serializer>(m: &Arc<BTreeMap<String, Opt>>, s: S) -> Result<S::Ok, S::Error> {
    serde::Serialize::serialize(m.as_ref(), s)
}

fn no_options(m: &Arc<BTreeMap<String, Opt>>) -> bool {
    m.is_empty()
}

impl Operation {
    /// What it does, in one line: `GET /teams/{team}/events ?from&to` or
    /// `git log --format=%H`.
    pub fn how(&self) -> String {
        if !self.command.is_empty() {
            return self.command.join(" ");
        }
        let q = if self.query.is_empty() {
            String::new()
        } else {
            format!(" ?{}", self.query.join("&"))
        };
        format!("{} {}{q}", self.method, self.path)
    }
}

/// A list, where Lua's empty table `{}` counts as an empty one.
pub(crate) fn list<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    match Json::deserialize(d)? {
        Json::Object(m) if m.is_empty() => Ok(Vec::new()),
        v => serde_json::from_value(v).map_err(serde::de::Error::custom),
    }
}

/// A map, where an empty table marked as an array counts as an empty one.
pub(crate) fn map<'de, D, T>(d: D) -> Result<BTreeMap<String, T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    match Json::deserialize(d)? {
        Json::Array(a) if a.is_empty() => Ok(BTreeMap::new()),
        v => serde_json::from_value(v).map_err(serde::de::Error::custom),
    }
}

fn get() -> String {
    "GET".into()
}

#[derive(Clone, Debug, Default, Deserialize, serde::Serialize)]
pub struct ToolMeta {
    #[serde(default)]
    pub description: String,
    /// A JSON schema for the tool's input.
    #[serde(default)]
    pub input: Json,
    /// Runs signed out, whatever the vault holds.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub public: bool,
    /// Words a person might use to ask for it, for search alone.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub keywords: String,
    /// Wall-time budget in seconds, overriding the default 30s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<u64>,
}

/// What a manifest's Lua returns, run with no host functions.
async fn evaluate(lua: &str, label: &str) -> Result<Json, String> {
    let run = crate::run(
        lua,
        Json::Null,
        Arc::new(NoHost),
        Budget::default(),
        CancellationToken::new(),
    )
    .await
    .map_err(|e| format!("{label}: {e}"))?;
    Ok(run.value)
}

async fn manifest(lua: &str, label: &str) -> Result<Spec, String> {
    let value = evaluate(lua, label).await?;
    let spec: Spec =
        serde_json::from_value(value).map_err(|e| format!("{label}: bad manifest: {e}"))?;
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    if spec.name.is_empty() || !spec.name.chars().all(word) {
        return Err(format!(
            "{label}: an adapter's name is letters, digits and _"
        ));
    }
    Ok(spec)
}

/// A loaded adapter: its spec, its saved tools' sources and its host functions.
pub struct Adapter {
    /// Where it was loaded from, where its saved tools go.
    pub dir: std::path::PathBuf,
    pub spec: Spec,
    pub sources: BTreeMap<String, String>,
    pub connect: Connect,
}

impl Adapter {
    /// Reads `dir`, evaluating `adapter.lua` with no host functions.
    pub async fn load(
        dir: &Path,
        net: Arc<dyn Net>,
        vault: Arc<dyn Vault>,
    ) -> Result<Adapter, String> {
        Adapter::load_with(dir, net, vault, &BTreeMap::new()).await
    }

    /// `load`, where `sign_in` is the user's own sign-ins by host, which a
    /// packed connector uses in place of the one it came with.
    pub async fn load_with(
        dir: &Path,
        net: Arc<dyn Net>,
        vault: Arc<dyn Vault>,
        sign_in: &BTreeMap<String, String>,
    ) -> Result<Adapter, String> {
        let label = dir.display().to_string();
        let folder = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let mut spec = match std::fs::read_to_string(dir.join("adapter.lua")) {
            Ok(text) => manifest(&text, &label).await?,
            // Tools saved on a packed connector have no manifest of their own.
            Err(_) if packed::find(folder).is_some() => Spec {
                name: folder.into(),
                ..Spec::default()
            },
            Err(e) => return Err(format!("{}: {e}", dir.join("adapter.lua").display())),
        };
        // What api_map found; the manifest's own come first.
        for (name, op) in crate::api::load(dir)? {
            spec.operations.entry(name).or_insert(op);
        }
        if let Some((n, _)) = spec.operations.iter().find(|(_, op)| {
            let call = !op.path.is_empty() || !op.graphql.is_empty();
            call == !op.command.is_empty()
        }) {
            return Err(format!(
                "{}: operation {n} needs a path or a command, not both",
                dir.display()
            ));
        }
        let base = packed::find(&spec.name);
        // A tool saved on its own (tool_save) sits beside its Lua as
        // tools/<name>.json, so a mapped manifest never has to be rewritten.
        if let Ok(entries) = std::fs::read_dir(dir.join("tools")) {
            for e in entries.flatten() {
                let path = e.path();
                if path.extension().is_some_and(|x| x == "json")
                    && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                    && !spec.tools.contains_key(stem)
                {
                    let text = std::fs::read_to_string(&path)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                    let meta: ToolMeta = serde_json::from_str(&text)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                    spec.tools.insert(stem.to_string(), meta);
                }
            }
        }
        let mut sources = BTreeMap::new();
        let mut deleted = Vec::new();
        for name in spec.tools.keys() {
            let path = dir.join("tools").join(format!("{name}.lua"));
            match std::fs::read_to_string(&path) {
                Ok(src) => {
                    sources.insert(name.clone(), src);
                }
                // A tool deleted from a manifest leaves its entry and a
                // marker, and the rest of the adapter still loads.  Without
                // the marker a missing file is a mistake in the manifest.
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        && dir.join("tools").join(format!("{name}.deleted")).is_file() =>
                {
                    deleted.push(name.clone());
                }
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        for name in deleted {
            spec.tools.remove(&name);
        }
        let mut a = match base {
            None => Adapter::build(spec, sources, net, vault),
            Some(_) => {
                let mut a = Adapter::packed(&spec.name, net, vault, sign_in).await?;
                for (name, op) in spec.operations {
                    a.spec.operations.entry(name).or_insert(op);
                }
                for (name, meta) in spec.tools {
                    if !a.spec.tools.contains_key(&name) {
                        a.sources.insert(name.clone(), sources[&name].clone());
                        a.spec.tools.insert(name, meta);
                    }
                }
                a
            }
        };
        a.dir = dir.to_path_buf();
        Ok(a)
    }

    /// A connector from the binary.
    pub async fn packed(
        name: &str,
        net: Arc<dyn Net>,
        vault: Arc<dyn Vault>,
        sign_in: &BTreeMap<String, String>,
    ) -> Result<Adapter, String> {
        let p = packed::find(name).ok_or_else(|| format!("thumbs ships no {name} connector"))?;
        let mut spec = manifest(p.manifest, name).await?;
        if let Some(lua) = spec.hosts.iter().find_map(|h| sign_in.get(h)) {
            let v = evaluate(&format!("return {lua}"), name).await?;
            let recipe = serde_json::from_value(v)
                .map_err(|e| format!("{name}: bad sign_in in the config: {e}"))?;
            spec.auth = Some(recipe);
        }
        let sources = p
            .tools
            .iter()
            .map(|(n, src)| (n.to_string(), src.to_string()))
            .collect();
        Ok(Adapter::build(spec, sources, net, vault))
    }

    fn build(
        spec: Spec,
        sources: BTreeMap<String, String>,
        net: Arc<dyn Net>,
        vault: Arc<dyn Vault>,
    ) -> Adapter {
        let mut connect = Connect::new(
            Manifest {
                name: spec.name.clone(),
                hosts: spec.hosts.clone(),
                commands: spec
                    .operations
                    .iter()
                    .filter(|(_, op)| !op.command.is_empty())
                    .map(|(n, op)| {
                        let argv = op.command.clone();
                        let options = op.options.clone();
                        let write = op.write;
                        let rest_prefix = op.rest_prefix.clone();
                        (
                            n.clone(),
                            Command {
                                argv,
                                options,
                                write,
                                rest_prefix,
                            },
                        )
                    })
                    .collect(),
                reads: spec.reads.clone(),
            },
            net,
        );
        connect.only = spec.only.clone();
        if let Some(recipe) = &spec.auth {
            connect.auth = Some(Arc::new(Auth::new(&spec.name, recipe.clone(), vault)));
        }
        Adapter {
            dir: std::path::PathBuf::new(),
            spec,
            sources,
            connect,
        }
    }

    /// The same adapter signed in from another vault.
    pub fn with_vault(&self, vault: Arc<dyn Vault>) -> Adapter {
        let mut connect = self.connect.clone();
        if let Some(a) = &self.connect.auth {
            let auth = Auth::new(&self.spec.name, a.recipe.clone(), vault);
            connect.auth = Some(Arc::new(auth));
        }
        Adapter {
            dir: self.dir.clone(),
            spec: self.spec.clone(),
            sources: self.sources.clone(),
            connect,
        }
    }

    /// Whether the tool of this registry name always runs signed out.
    pub fn public(&self, tool: &str) -> bool {
        tool.strip_prefix(&format!("{}_", self.spec.name))
            .and_then(|t| self.spec.tools.get(t))
            .is_some_and(|m| m.public)
    }

    /// The host functions for a run in `session`, signed out where it must be.
    pub fn connect_for(&self, session: &str) -> Connect {
        let mut c = self.connect.clone();
        c.signed_out |= packed::signed_out(session, &self.spec.name);
        c
    }

    /// The Lua that makes operation `name`'s call, as a tool's whole source.
    pub fn operation_source(&self, name: &str, op: &Operation) -> String {
        format!("return ({})(args)\n", self.operation_fn(name, op))
    }

    /// Operation `name` as a Lua function of its input, on one line, so a
    /// script that calls it as `ops.name{...}` keeps its own line numbers.
    /// A run returns `{code, body}`, the body decoded when it is JSON, and
    /// `stderr` too when there is any: a program that worked may still say
    /// there's more, or that it ignored an option.
    pub fn operation_fn(&self, name: &str, op: &Operation) -> String {
        if !op.command.is_empty() {
            return format!(
                r#"function(args) local r = cli.run({name}, args or {{}}) local ok, data = pcall(json.decode, r.stdout) local out = {{code = r.code, body = ok and data or r.stdout}} if r.stderr ~= "" then out.stderr = r.stderr end return out end"#,
                name = lua_str(name),
            );
        }
        let base = if op.base.is_empty() {
            &self.spec.base_url
        } else {
            &op.base
        };
        if !op.graphql.is_empty() {
            return graphql_fn(&format!("{base}{}", op.path), op);
        }
        // Each query name as it's sent, and as a tool's input names it.
        let query = op
            .query
            .iter()
            .map(|q| format!("{{{}, {}}}", lua_str(q), lua_str(&arg_name(q))))
            .collect::<Vec<_>>()
            .join(", ");
        let headers = op
            .headers
            .iter()
            .map(|(k, v)| format!("[{}] = {}", lua_str(k), lua_str(v)))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            r#"function(args) args = args or {{}} local function enc(s) return (string.gsub(tostring(s), "[^%w%-%._~]", function(c) return string.format("%%%02X", string.byte(c)) end)) end local path = string.gsub({path}, "{{([%w_]+)}}", function(k) return enc(args[k]) end) local q = "" for _, p in ipairs({{{query}}}) do local k, v = p[1], args[p[2]] if v == nil then v = args[p[1]] end if v ~= nil then q = q .. (q == "" and "?" or "&") .. k .. "=" .. enc(v) end end local req = {{method = {method}, url = {base} .. path .. q, headers = {{{headers}}}}} if args.body ~= nil then req.body = json.encode(args.body) req.headers["Content-Type"] = "application/json" end local r = http.send(req) local ok, data = pcall(json.decode, r.body) return {{status = r.status, body = ok and data or r.body}} end"#,
            path = lua_str(&op.path),
            method = lua_str(&op.method),
            base = lua_str(base),
        )
    }

    /// `src` with `ops` defined for every operation it names as `ops.name`,
    /// so a tool a model writes calls the mapped API by name, on the same
    /// Lantern and the same harness-held auth.  Only the operations it
    /// names are built, so an adapter with a thousand costs nothing extra.
    pub fn with_ops(&self, src: &str) -> String {
        let mut names = Vec::new();
        let bytes = src.as_bytes();
        let mut i = 0;
        while let Some(at) = src[i..].find("ops.") {
            let at = i + at;
            i = at + 4;
            let before = at.checked_sub(1).map(|j| bytes[j]);
            if before.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.') {
                continue;
            }
            let name: String = src[i..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if self.spec.operations.contains_key(&name) && !names.contains(&name) {
                names.push(name);
            }
        }
        if names.is_empty() {
            return src.to_string();
        }
        let mut out = String::from("local ops = {}");
        for n in &names {
            out.push_str(&format!(
                " ops.{n} = {}",
                self.operation_fn(n, &self.spec.operations[n])
            ));
        }
        out.push(' ');
        out.push_str(src);
        out
    }

    /// The input schema for operation `op`: its path and query names, or
    /// its options.
    pub fn operation_schema(&self, op: &Operation) -> Json {
        let mut props = serde_json::Map::new();
        let mut required = Vec::new();
        if !op.graphql.is_empty() {
            for (name, ty) in &op.vars {
                props.insert(name.clone(), graphql_type(ty));
                if ty.ends_with('!') {
                    required.push(json!(name));
                }
            }
            return json!({"type": "object", "properties": props, "required": required});
        }
        if !op.command.is_empty() {
            for (name, o) in op.options.iter() {
                let mut p = serde_json::Map::new();
                if !o.kind.is_empty() {
                    p.insert("type".into(), json!(o.kind));
                }
                if o.kind == "array" {
                    p.insert("items".into(), json!({"type": "string"}));
                }
                if !o.description.is_empty() {
                    p.insert("description".into(), json!(o.description));
                }
                props.insert(name.clone(), Json::Object(p));
                if o.required {
                    required.push(json!(name));
                }
            }
            return json!({"type": "object", "properties": props, "required": required});
        }
        let mut rest = op.path.as_str();
        while let Some(i) = rest.find('{') {
            let Some(j) = rest[i..].find('}') else { break };
            let name = &rest[i + 1..i + j];
            props.insert(name.to_string(), json!({"type": "string"}));
            required.push(json!(name));
            rest = &rest[i + j + 1..];
        }
        for q in &op.query {
            props.insert(arg_name(q), json!({"type": "string"}));
        }
        if op.method != "GET" {
            props.insert(
                "body".into(),
                json!({"type": "object", "description": "Sent as JSON"}),
            );
        }
        json!({"type": "object", "properties": props, "required": required})
    }
}

/// Posts a GraphQL operation, its input as the variables.
fn graphql_fn(url: &str, op: &Operation) -> String {
    let head = op.graphql.split(['(', '{', '@']).next().unwrap_or("");
    let name = head.split_whitespace().nth(1).unwrap_or("");
    let ask = match op.graphql.strip_prefix("#persisted ") {
        Some(hash) => {
            json!({"extensions": {"persistedQuery": {"version": 1, "sha256Hash": hash.trim()}}})
        }
        None if name.is_empty() => json!({"query": op.graphql}),
        None => json!({"operationName": name, "query": op.graphql}),
    };
    // All but the variables, which close it: {..., "variables":
    let ask = ask.to_string();
    let ask = format!(
        "{},\"variables\":",
        ask.trim_end_matches('}').to_string() + &"}".repeat(closers(&ask))
    );
    let headers: String = op
        .headers
        .iter()
        .map(|(k, v)| format!(", [{}] = {}", lua_str(k), lua_str(v)))
        .collect();
    format!(
        r#"function(args) local vars = "{{}}" for _ in pairs(args or {{}}) do vars = json.encode(args) break end local r = http.send({{method = "POST", url = {url}, headers = {{["Content-Type"] = "application/json"{headers}}}, body = {ask} .. vars .. "}}"}}) local ok, data = pcall(json.decode, r.body) return {{status = r.status, body = ok and data or r.body}} end"#,
        url = lua_str(url),
        ask = lua_str(&ask),
    )
}

/// How many braces at the end of a JSON object aren't its own last one.
fn closers(s: &str) -> usize {
    (s.len() - s.trim_end_matches('}').len()).saturating_sub(1)
}

/// The JSON schema of a GraphQL type.  What an input or an enum holds isn't
/// in the query, so one of those takes anything.
fn graphql_type(ty: &str) -> Json {
    let t = ty.trim_end_matches('!');
    if t.starts_with('[') {
        return json!({"type": "array", "description": ty});
    }
    match t {
        "Int" => json!({"type": "integer"}),
        "Float" => json!({"type": "number"}),
        "Boolean" => json!({"type": "boolean"}),
        "String" | "ID" => json!({"type": "string"}),
        _ => json!({"description": ty}),
    }
}

/// A Lua string literal for `s`.
/// A query name as a tool's input can name it: models take only letters,
/// digits, `_`, `.` and `-`, up to 64 of them, and an API may use others
/// (Google's `$.xgafv`, a Rails-style `group_by[]`).  A script may use the
/// name as sent too.
pub fn arg_name(q: &str) -> String {
    let ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    let name: String = q
        .chars()
        .map(|c| if ok(c) { c } else { '_' })
        .take(64)
        .collect();
    if name.is_empty() { "_".into() } else { name }
}

pub fn lua_str(s: &str) -> String {
    let mut out = String::from("\"");
    for b in s.bytes() {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7e => out.push(b as char),
            _ => out.push_str(&format!("\\{b:03}")),
        }
    }
    out.push('"');
    out
}
