//! Loading an adapter from its directory:
//!
//! ```text
//! <dir>/adapter.lua   returns the manifest as a table
//! <dir>/tools/*.lua   saved tools: scripts that read `args`
//! ```
//!
//! The manifest names the hosts, the base url, the operations (one HTTP call
//! each, tier 1) and what each saved tool takes (tier 2).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value as Json, json};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::auth::{Auth, Recipe, Vault};
use crate::connect::{Connect, Manifest, Net};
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
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub operations: BTreeMap<String, Operation>,
    #[serde(default)]
    pub tools: BTreeMap<String, ToolMeta>,
    /// How the harness logs in for the adapter's scripts.
    #[serde(default)]
    pub auth: Option<Recipe>,
}

/// One HTTP call.  `{name}` in the path takes the input of that name, and
/// each name in `query` goes in the query string when given.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Operation {
    #[serde(default = "get")]
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, deserialize_with = "list")]
    pub query: Vec<String>,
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

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ToolMeta {
    #[serde(default)]
    pub description: String,
    /// A JSON schema for the tool's input.
    #[serde(default)]
    pub input: Json,
}

/// A loaded adapter: its spec, its saved tools' sources and its host functions.
pub struct Adapter {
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
        let manifest = std::fs::read_to_string(dir.join("adapter.lua"))
            .map_err(|e| format!("{}: {e}", dir.join("adapter.lua").display()))?;
        let value = crate::run(
            &manifest,
            Json::Null,
            Arc::new(NoHost),
            Budget::default(),
            CancellationToken::new(),
        )
        .await
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .value;
        let spec: Spec = serde_json::from_value(value)
            .map_err(|e| format!("{}: bad manifest: {e}", dir.display()))?;
        if spec.name.is_empty()
            || !spec
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(format!(
                "{}: an adapter's name is letters, digits and _",
                dir.display()
            ));
        }
        let mut sources = BTreeMap::new();
        for name in spec.tools.keys() {
            let path = dir.join("tools").join(format!("{name}.lua"));
            let src =
                std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            sources.insert(name.clone(), src);
        }
        let mut connect = Connect::new(
            Manifest {
                name: spec.name.clone(),
                hosts: spec.hosts.clone(),
            },
            net,
        );
        if let Some(recipe) = &spec.auth {
            connect.auth = Some(Arc::new(Auth::new(&spec.name, recipe.clone(), vault)));
        }
        Ok(Adapter {
            spec,
            sources,
            connect,
        })
    }

    /// The Lua that makes operation `op`'s call.
    pub fn operation_source(&self, op: &Operation) -> String {
        let query = op
            .query
            .iter()
            .map(|q| lua_str(q))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            r#"local args = args or {{}}
local function enc(s)
  return (string.gsub(tostring(s), "[^%w%-%._~]", function(c) return string.format("%%%02X", string.byte(c)) end))
end
local path = string.gsub({path}, "{{([%w_]+)}}", function(k) return enc(args[k]) end)
local q = ""
for _, k in ipairs({{{query}}}) do
  if args[k] ~= nil then q = q .. (q == "" and "?" or "&") .. k .. "=" .. enc(args[k]) end
end
local req = {{method = {method}, url = {base} .. path .. q}}
if args.body ~= nil then
  req.body = json.encode(args.body)
  req.headers = {{["Content-Type"] = "application/json"}}
end
local r = http.send(req)
local ok, data = pcall(json.decode, r.body)
return {{status = r.status, body = ok and data or r.body}}
"#,
            path = lua_str(&op.path),
            method = lua_str(&op.method),
            base = lua_str(&self.spec.base_url),
        )
    }

    /// The input schema for operation `op`: its path and query names.
    pub fn operation_schema(&self, op: &Operation) -> Json {
        let mut props = serde_json::Map::new();
        let mut required = Vec::new();
        let mut rest = op.path.as_str();
        while let Some(i) = rest.find('{') {
            let Some(j) = rest[i..].find('}') else { break };
            let name = &rest[i + 1..i + j];
            props.insert(name.to_string(), json!({"type": "string"}));
            required.push(json!(name));
            rest = &rest[i + j + 1..];
        }
        for q in &op.query {
            props.insert(q.clone(), json!({"type": "string"}));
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

/// A Lua string literal for `s`.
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
