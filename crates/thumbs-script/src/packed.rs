//! The connectors that ship in the binary (rule 34): GitHub, Anthropic,
//! OpenAI, Gemini and Artificial Analysis, which a node always has, and `web`, which the harness itself
//! reads public pages through.  A packed connector's hosts, sign-in and
//! tools are fixed: what a user or an agent saves under the same name can
//! add operations and tools, and can't change where its token goes.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use tokio_util::sync::CancellationToken;

use crate::Budget;
use crate::adapter::Adapter;
use crate::auth::{MemVault, Vault};
use crate::connect::{Connect, HttpRequest, HttpResponse, Manifest, Net};

pub struct Packed {
    pub name: &'static str,
    pub manifest: &'static str,
    pub tools: &'static [(&'static str, &'static str)],
}

/// One file of the tree's `adapters/`.
macro_rules! lua {
    ($path:literal) => {
        include_str!(concat!("../../../adapters/", $path))
    };
}

pub const ALL: &[Packed] = &[
    Packed {
        name: "github",
        manifest: lua!("github/adapter.lua"),
        tools: &[
            ("find_repos", lua!("github/tools/find_repos.lua")),
            ("find_files", lua!("github/tools/find_files.lua")),
            ("find_in_files", lua!("github/tools/find_in_files.lua")),
            ("read_file", lua!("github/tools/read_file.lua")),
            ("search_code", lua!("github/tools/search_code.lua")),
            ("get", lua!("github/tools/get.lua")),
        ],
    },
    Packed {
        name: "anthropic",
        manifest: lua!("anthropic/adapter.lua"),
        tools: &[("spend", lua!("anthropic/tools/spend.lua"))],
    },
    Packed {
        name: "openai",
        manifest: lua!("openai/adapter.lua"),
        tools: &[("spend", lua!("openai/tools/spend.lua"))],
    },
    Packed {
        name: "artificialanalysis",
        manifest: lua!("artificialanalysis/adapter.lua"),
        tools: &[("ratings", lua!("artificialanalysis/tools/ratings.lua"))],
    },
    Packed {
        name: "gemini",
        manifest: lua!("gemini/adapter.lua"),
        tools: &[],
    },
];

/// The harness's own connector, which is never an adapter a script runs on.
pub const WEB: &str = "web";
const WEB_GET: &str = lua!("web/tools/get.lua");

pub fn find(name: &str) -> Option<&'static Packed> {
    ALL.iter().find(|p| p.name == name)
}

/// Whether `name` is thumbs' own, so nothing else may be written under it.
pub fn reserved(name: &str) -> bool {
    name == WEB || find(name).is_some()
}

/// The connection a researcher was started for, when `session` is one or is
/// under one.  Read from the id, which is set before the session can act.
fn researching(session: &str) -> Option<&str> {
    let name = session
        .split('.')
        .find_map(|s| s.strip_prefix("research_"))?;
    // A second session of the same name gets `-2`, which no connection has.
    Some(name.split('-').next().unwrap_or(name))
}

/// Whether `session` must stay signed out of `connection`.  Looking for
/// another site's API is no reason to act as the user: only a session that
/// works on what they asked for may.
pub fn signed_out(session: &str, connection: &str) -> bool {
    find(connection).is_some() && researching(session).is_some_and(|n| n != connection)
}

/// The models `key` can use, as `provider`'s connector lists them: the
/// status and the body.  `base` stands in for the service in a test.
pub async fn models(
    provider: &str,
    key: &str,
    base: Option<&str>,
    net: Arc<dyn Net>,
) -> Result<(u16, Json), String> {
    let vault = MemVault::default();
    vault.set(provider, "token", key)?;
    let args = json!({"limit": 100});
    run(provider, "models", args, Arc::new(vault), base, net).await
}

/// Runs operation `op` of packed connector `name`, signed with what `vault`
/// holds for it: the status and the body.  `base` stands in for the
/// service in a test.
pub async fn run(
    name: &str,
    op: &str,
    args: Json,
    vault: Arc<dyn Vault>,
    base: Option<&str>,
    net: Arc<dyn Net>,
) -> Result<(u16, Json), String> {
    let mut a = Adapter::packed(name, net, vault, &BTreeMap::new()).await?;
    if let Some(base) = base {
        let host = base.split("://").nth(1).unwrap_or(base).to_string();
        a.connect.manifest.hosts = vec![host];
        a.spec.base_url = base.to_string();
    }
    call(&a, op, args).await
}

/// Whether the site takes `token`, asked the way the manifest's `check` says.
pub async fn check(a: &Adapter, token: &str) -> Result<(), String> {
    let Some(auth) = &a.connect.auth else {
        return Ok(());
    };
    let name = &a.spec.name;
    let what = auth.recipe.asks.as_deref().unwrap_or("token");
    if let Some(starts) = &auth.recipe.starts
        && !token.starts_with(starts.as_str())
    {
        return Err(format!(
            "that isn't a {name} {what}, which starts with {starts}. It wasn't sent or kept"
        ));
    }
    let Some(op) = &auth.recipe.check else {
        return Ok(());
    };
    let vault = MemVault::default();
    vault.set(name, "token", token)?;
    let trial = a.with_vault(Arc::new(vault));
    match call(&trial, op, json!({"limit": 1})).await? {
        (401 | 403, _) => Err(format!("{name} didn't accept that {what}. It wasn't kept")),
        (status, _) if status >= 400 => Err(format!(
            "{name} answered {status} when the {what} was tried. It wasn't kept"
        )),
        _ => Ok(()),
    }
}

/// Runs one operation of `a`, giving its status and body.
async fn call(a: &Adapter, name: &str, args: Json) -> Result<(u16, Json), String> {
    let op = a
        .spec
        .operations
        .get(name)
        .ok_or_else(|| format!("{} has no operation {name}", a.spec.name))?;
    let mut v = crate::run(
        &a.operation_source(name, op),
        args,
        Arc::new(a.connect.clone()),
        Budget::default(),
        CancellationToken::new(),
    )
    .await
    .map_err(|e| e.to_string())?
    .value;
    let status = v["status"].as_u64().unwrap_or(0) as u16;
    Ok((status, v["body"].take()))
}

/// The public web, through its connector: GETs, with no redirects followed
/// and nothing of the user's sent.
pub struct Web(pub Arc<dyn Net>);

#[async_trait]
impl Net for Web {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        if req.method != "GET" {
            return Err("the web connector only reads".into());
        }
        let mut c = Connect::new(
            Manifest {
                name: WEB.into(),
                hosts: vec![],
                commands: Default::default(),
                reads: Vec::new(),
            },
            self.0.clone(),
        );
        c.any_host = true;
        c.only = vec!["GET *".into()];
        let headers: BTreeMap<&String, &String> = req.headers.iter().map(|(k, v)| (k, v)).collect();
        // An API description runs to tens of megabytes, all of it one string.
        let budget = Budget {
            fuel: 10_000_000_000,
            wall: Duration::from_secs(60),
            memory: 512 << 20,
            requests: 1,
        };
        let mut v = crate::run(
            WEB_GET,
            json!({"url": req.url, "headers": headers}),
            Arc::new(c),
            budget,
            CancellationToken::new(),
        )
        .await
        .map_err(|e| e.to_string())?
        .value;
        Ok(HttpResponse {
            status: v["status"].as_u64().unwrap_or(0) as u16,
            headers: v["headers"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
                .collect(),
            body: match v["body"].take() {
                Json::String(s) => s,
                _ => String::new(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_researcher_stays_signed_out_of_all_but_its_own_connection() {
        assert!(signed_out("main.research_teamworks", "github"));
        assert!(signed_out("main.research_teamworks-2.builder_x", "github"));
        assert!(!signed_out("main.research_github", "github"));
        assert!(!signed_out("main.research_github-2", "github"));
        assert!(!signed_out("main", "github"));
        assert!(!signed_out("main.research_teamworks", "teamworks"));
    }
}
