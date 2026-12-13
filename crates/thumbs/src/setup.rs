//! Wires the crates into a node: the model clients behind core's factory
//! hook, the tools a preset asks for, MCP servers from the config and the
//! `tools.put` hook.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use thumbs_core::sources::{prompt_tool, text_schema};
use thumbs_core::{ModelConfig, ModelFactory, Node, NodeOptions, Tool};
use thumbs_model::ModelSettings;
use thumbs_proto::ToolSource;
use thumbs_script::adapter::Adapter;
use thumbs_script::packed;

use crate::accounts::{self, Accounts};
use crate::config::{Preset, Settings};

/// Core's model config to the model crate's settings.  They share field
/// names, and fields core doesn't know ride along in `extra`, so a JSON
/// round trip carries everything.
pub fn model_settings(cfg: &ModelConfig) -> anyhow::Result<ModelSettings> {
    serde_json::from_value(serde_json::to_value(cfg)?).context("bad [model] config")
}

/// Models as configured, or the connected account's where none was.
fn model_factory(accounts: Arc<Accounts>) -> ModelFactory {
    Arc::new(move |cfg: &ModelConfig| {
        let model = thumbs_model::from_settings(&model_settings(cfg)?)?;
        Ok(if accounts::marked(cfg) {
            let pick = cfg
                .extra
                .get("pick")
                .and_then(|v| v.as_str())
                .map(String::from);
            accounts.model(model, pick)
        } else {
            model
        })
    })
}

/// Builds a node with every tool registered.  `main` is opened after the
/// tools, when asked for, so its tool list has them (rule 11).
pub async fn node(s: &Settings, cwd: PathBuf, main: bool) -> anyhow::Result<Arc<Node>> {
    let accounts = Accounts::new(
        s.home.join(".thumbs"),
        vault(s),
        accounts::marked(&s.session.model),
    )?;
    accounts.configure(s.providers.clone(), s.pick.clone());
    let factory = model_factory(accounts.clone());
    let (mut all, about) = tools_and_about(s).await;
    let mut defaults = s.session.clone();
    if let Some(by) = defaults.tools.chests.clone() {
        let by = thumbs_tools::chest::ChestsBy::parse(&by)
            .with_context(|| format!("tools.chests is {by:?}; it takes source or domain"))?;
        let specs: Vec<_> = all.iter().map(|t| t.spec()).collect();
        let chests = thumbs_tools::chest::chests(&specs, by, None);
        // The first tier starts with the chests; tier two gets the tools.
        defaults.tools.start =
            thumbs_core::ToolStart::List(chests.iter().map(|t| t.spec().name).collect());
        all.extend(chests);
    }
    let node = Node::try_new(NodeOptions {
        trace_dir: s.trace_dir.clone(),
        defaults,
        cwd,
        model_factory: factory.clone(),
        main_session: false,
    })?;
    for (name, text) in &about {
        node.describe_system(name, text);
    }
    node.track_usage(s.home.join(".thumbs/usage.json"));
    let asked = accounts.clone();
    node.set_account_hook(Arc::new(move |ask, client| asked.ask(ask, client)));
    let traces = s.trace_dir.clone();
    node.set_history_hook(Arc::new(move || history(&traces)));
    if let Some(net) = net(s) {
        let icons = crate::icons::Icons::new(net, s.home.join(".thumbs").join("icons"));
        node.set_icon_hook(Arc::new(move |host, client| icons.ask(host, client)));
    }
    let register = |t: Arc<dyn Tool>| {
        if s.disabled_tools.is_empty() || !s.disabled_tools.contains(&t.spec().name) {
            node.register(t);
        }
    };
    for t in all {
        register(t);
    }
    let adapters = adapters(s).await;
    let spend = adapters.clone();
    accounts.on_keys(Box::new(move |provider, ends| {
        if let Some(a) = spend.get(provider) {
            let key = format!("{provider}/key_ends");
            a.connect.kv.set(&key, ends.into());
        }
    }));
    for a in adapters.all() {
        node.describe_system(&a.spec.name, &a.spec.description);
    }
    if s.preset != Some(Preset::Pi) {
        for t in thumbs_script::tool::tools(adapters.clone()) {
            register(t);
        }
        let scripts = s.home.join(".thumbs/scripts");
        for t in thumbs_script::code::load(&scripts) {
            register(t);
        }
        for t in thumbs_script::code::tools(Some(scripts)) {
            register(t);
        }
        if let Some(net) = net(s) {
            let learn = thumbs_script::learn::Learn {
                adapters: adapters.clone(),
                dir: s.adapters[0].clone(),
                captures: captures(s),
                vault: vault(s),
                net,
                sign_in: s.sign_in.clone(),
                research: s.research.clone(),
                ask: thumbs_script::research::dialog(),
            };
            for t in thumbs_script::learn::tools(Arc::new(learn)) {
                register(t);
            }
        }
    }
    let model = s.session.model.clone();
    let scripts = s.home.join(".thumbs/scripts");
    node.set_put_hook(Arc::new(move |mut spec, source| {
        let tool: Arc<dyn Tool> = match source {
            ToolSource::Command { command } => {
                if spec.source.is_empty() {
                    spec.source = "script".into();
                }
                Arc::new(thumbs_tools::CommandTool::new(spec, command))
            }
            ToolSource::Prompt { prompt } => {
                if spec.source.is_empty() {
                    spec.source = "prompt".into();
                }
                if spec.input_schema.is_null() {
                    spec.input_schema = text_schema();
                }
                prompt_tool(spec, prompt, factory(&model)?)
            }
            ToolSource::Script { adapter, source } => {
                thumbs_script::tool::saved(&adapters, spec, &adapter, source)
                    .map_err(|e| anyhow::anyhow!(e))?
            }
            ToolSource::Code { source } => {
                let file = scripts.join(format!("{}.lua", spec.name));
                thumbs_script::code::saved(spec, source, Some(file))
            }
        };
        Ok(tool)
    }));
    if main {
        node.open_main()?;
    }
    Ok(node)
}

/// Where adapters' secrets live: a file only the user can read.  One per process, so writes don't race.
pub fn vault(s: &Settings) -> Arc<dyn thumbs_script::auth::Vault> {
    static VAULT: std::sync::OnceLock<Arc<dyn thumbs_script::auth::Vault>> =
        std::sync::OnceLock::new();
    VAULT
        .get_or_init(|| thumbs_script::auth::default_vault(&s.home))
        .clone()
}

/// The teaching extension's captures, one store per process.
pub fn captures(s: &Settings) -> Arc<thumbs_script::capture::Store> {
    static STORE: std::sync::OnceLock<Arc<thumbs_script::capture::Store>> =
        std::sync::OnceLock::new();
    STORE
        .get_or_init(|| Arc::new(thumbs_script::capture::Store::new(&s.captures)))
        .clone()
}

/// Every adapter under the configured dirs, and the connectors that ship with thumbs, none for Pi's baseline.  One that won't load is
/// reported and skipped, like a bad MCP server.  A name seen twice keeps
/// the first.
pub async fn adapters(s: &Settings) -> thumbs_script::tool::Adapters {
    let mut out = std::collections::BTreeMap::new();
    if s.preset == Some(Preset::Pi) {
        return thumbs_script::tool::Adapters::default();
    }
    let Some(net) = net(s) else {
        return thumbs_script::tool::Adapters::default();
    };
    let mut dirs = Vec::new();
    for dir in &s.adapters {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut here: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                p.join("adapter.lua").is_file() || packed::find(name).is_some()
            })
            .collect();
        here.sort();
        dirs.extend(here);
    }
    // Each load runs a manifest on a thread of its own, so a node with
    // thousands loads them a few at a time, in order.
    let at_once = std::thread::available_parallelism().map_or(4, |n| n.get());
    use futures_util::StreamExt;
    let sign_in = &s.sign_in;
    let mut loads = futures_util::stream::iter(dirs.iter().map(|d| {
        let (net, vault) = (net.clone(), vault(s));
        async move { Adapter::load_with(d, net, vault, sign_in).await }
    }))
    .buffered(at_once);
    while let Some(r) = loads.next().await {
        match r {
            // The harness's own, which no script may run on.
            Ok(a) if a.spec.name == packed::WEB => {}
            Ok(a) => {
                out.entry(a.spec.name.clone()).or_insert(a);
            }
            Err(e) => eprintln!("thumbs: skipping adapter {e}"),
        }
    }
    for p in packed::ALL {
        if out.contains_key(p.name) {
            continue;
        }
        match Adapter::packed(p.name, net.clone(), vault(s), &s.sign_in).await {
            Ok(a) => {
                out.insert(p.name.to_string(), a);
            }
            Err(e) => eprintln!("thumbs: skipping connector {e}"),
        }
    }
    thumbs_script::tool::Adapters::new(out.into_values())
}

/// The network and programs adapters' scripts use, one per process.
pub fn net(s: &Settings) -> Option<Arc<dyn thumbs_script::connect::Net>> {
    static NET: std::sync::OnceLock<Option<Arc<dyn thumbs_script::connect::Net>>> =
        std::sync::OnceLock::new();
    NET.get_or_init(|| match thumbs_script::net::RealNet::new() {
        Ok(n) => {
            let n = n.programs(s.programs.clone()).writes(s.writes);
            Some(Arc::new(n) as Arc<dyn thumbs_script::connect::Net>)
        }
        Err(e) => {
            eprintln!("thumbs: no network for adapters: {e}");
            None
        }
    })
    .clone()
}

/// The tools a preset registers.  Pi's baseline gets Pi's four and nothing
/// else, so E1 compares harnesses and not toolsets.  The rest get every
/// built-in, the trace tools and each configured MCP server's tools; a server
/// that won't start is reported and skipped, so one bad entry doesn't stop
/// the node.
pub async fn tools(s: &Settings) -> Vec<Arc<dyn Tool>> {
    tools_and_about(s).await.0
}

/// `tools`, with what each MCP server says it holds, by server name.
pub async fn tools_and_about(s: &Settings) -> (Vec<Arc<dyn Tool>>, Vec<(String, String)>) {
    let builtins = &s.session.builtins;
    let mut about = Vec::new();
    if s.preset == Some(Preset::Pi) {
        return (thumbs_tools::pi_tools_with(builtins), about);
    }
    let mut tools = thumbs_tools::all_with(builtins);
    tools.extend(thumbs_trace::tools());
    let servers = s.mcp.iter().map(|cfg| async move {
        let r = thumbs_mcp::connect(cfg).await;
        (cfg.name.clone(), r)
    });
    for (name, r) in futures_util::future::join_all(servers).await {
        match r {
            Ok(server) => {
                if let Some(text) = server.instructions() {
                    about.push((name, text.to_string()));
                }
                tools.extend(server.tools())
            }
            Err(e) => eprintln!("thumbs: MCP server {name} is skipped: {e:#}"),
        }
    }
    (tools, about)
}

/// The newest sessions in the trace dir, for `/resume`, as the node lists
/// open ones.  Subagents stay out.
fn history(dir: &std::path::Path) -> Vec<thumbs_proto::SessionInfo> {
    thumbs_trace::list(dir)
        .into_iter()
        .filter(|s| s.parent.is_none() && s.turns > 0)
        .take(50)
        .map(|s| thumbs_proto::SessionInfo {
            id: s.session,
            cwd: s.cwd,
            model: s.model,
            state: thumbs_proto::SessionState::Idle,
            parent: None,
            name: None,
            created_at: s.started,
            last_seq: 0,
            work: Box::new(thumbs_proto::Work {
                asked: Some(s.title).filter(|t| !t.is_empty()),
                ..Default::default()
            }),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use thumbs_core::SessionConfig;

    #[test]
    fn model_settings_carry_fields_core_does_not_know() {
        let over = json!({"model": {
            "kind": "anthropic-bearer",
            "api_key_cmd": "printf not-a-key",
            "proxy": "http://127.0.0.1:3128",
            "max_tokens": 512
        }});
        let cfg = SessionConfig::default().merged(Some(&over)).unwrap().model;
        let s = model_settings(&cfg).unwrap();
        assert_eq!(s.kind, "anthropic-bearer");
        assert_eq!(s.model, cfg.model);
        assert_eq!(s.base_url, cfg.base_url);
        assert_eq!(s.max_tokens, Some(512));
        assert_eq!(s.api_key_cmd.as_deref(), Some("printf not-a-key"));
        assert_eq!(s.proxy.as_deref(), Some("http://127.0.0.1:3128"));
    }
}
