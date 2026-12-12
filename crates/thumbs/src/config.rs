//! The config file and the flags over it.  An experiment is a config file
//! (rule 16), so everything a session can change is settable here, and a
//! `[profiles.NAME]` table swaps any of it with one flag.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use clap::{Args, ValueEnum};
use serde::Deserialize;
use thumbs_core::{SessionConfig, StartMode, ToolStart};
use thumbs_mcp::McpServerConfig;
use toml::{Table, Value};

/// Which tools a node registers and a session starts with.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    /// Pi's four, read, write, edit and bash, and nothing else: the E1
    /// baseline the benches run.
    Pi,
    /// Every registered tool in the tool list from the first turn.
    All,
    /// Only tool_search and tool_call, with everything else found by search.
    Search,
}

/// Where the config comes from and where traces go.
#[derive(Args, Clone, Debug, Default)]
pub struct ConfigFlags {
    /// The config file [default: ~/.thumbs/config.toml]
    #[arg(long, global = true, env = "THUMBS_CONFIG")]
    pub config: Option<PathBuf>,
    /// A [profiles.NAME] table from the config to layer over the rest
    #[arg(long, global = true)]
    pub profile: Option<String>,
    /// Where traces and blobs go [default: ~/.thumbs/traces]
    #[arg(long, global = true)]
    pub trace_dir: Option<PathBuf>,
}

/// Overrides for the model and tools, over the config file.
#[derive(Args, Clone, Debug, Default)]
pub struct ModelFlags {
    /// Model client: openai, anthropic or anthropic-bearer
    #[arg(long)]
    pub kind: Option<String>,
    /// The model endpoint, such as http://127.0.0.1:8080/v1
    #[arg(long)]
    pub base_url: Option<String>,
    /// The model name the endpoint expects
    #[arg(long)]
    pub model: Option<String>,
    /// The env var holding the API key (never the key itself)
    #[arg(long)]
    pub api_key_env: Option<String>,
    /// Most tokens one model reply may use [default: the client's]
    #[arg(long)]
    pub max_tokens: Option<u32>,
    /// Tool preset
    #[arg(long, value_enum)]
    pub tools: Option<Preset>,
}

/// Everything a node needs to start.
#[derive(Clone, Debug)]
pub struct Settings {
    pub session: SessionConfig,
    /// `None` registers every tool and leaves `[tools] start` as configured.
    pub preset: Option<Preset>,
    pub mcp: Vec<McpServerConfig>,
    pub trace_dir: PathBuf,
    /// Adapter dirs: each subdir of each holds one adapter (rule 27).
    pub adapters: Vec<PathBuf>,
    /// The programs adapters' commands may run, each a name or a path
    /// (rule 28).  None unless the config names them.
    pub programs: Vec<String>,
    /// What happens when a script is about to change something on a site:
    /// `[extensions] writes = "ask"`, `"allow"` or `"deny"`.  Asking, unless
    /// the config says.
    pub writes: thumbs_script::connect::Writes,
    /// Tools the node leaves out, by name, so an experiment can take one
    /// away: `disabled_tools = ["bash"]`.
    pub disabled_tools: Vec<String>,
    /// Where the teaching extension's captures go, cleaned.
    pub captures: PathBuf,
    /// Home, where the vault lives when there's no keychain.
    pub home: PathBuf,
    /// How a site mapped from its API signs in, by host, as the Lua of an
    /// adapter's `auth` table: `[sign_in."api.github.com".device]`.
    pub sign_in: BTreeMap<String, String>,
    /// The model `adapter_research` runs its researcher on, merged over the
    /// session's: `[research.model]`.
    pub research: Option<serde_json::Value>,
    /// Seconds a node a client started waits with nobody attached and no
    /// turn running before it exits: `idle_exit = 600`.  0 means never.
    pub idle_exit: Option<u64>,
    /// `[model_providers.NAME]`, and the ones the environment describes.
    pub providers: Vec<crate::providers::Provider>,
    /// The model to answer with, by name, from the providers: `model =
    /// "opus"` in the config, or `--model` when no endpoint flag is given.
    pub pick: Option<String>,
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `~/x` to a path under home.
pub fn expand(p: &Path) -> PathBuf {
    match p.to_str().and_then(|s| s.strip_prefix("~/")) {
        Some(rest) => home().join(rest),
        None if p == Path::new("~") => home(),
        None => p.to_path_buf(),
    }
}

/// Reads the config file and applies the profile and flags over it.
pub fn load(cf: &ConfigFlags, mf: &ModelFlags) -> anyhow::Result<Settings> {
    let (path, explicit) = match &cf.config {
        Some(p) => (expand(p), true),
        None => (home().join(".thumbs/config.toml"), false),
    };
    let table = match std::fs::read_to_string(&path) {
        Ok(text) => text
            .parse::<Table>()
            .with_context(|| format!("can't parse {}", path.display()))?,
        Err(e) if !explicit && e.kind() == std::io::ErrorKind::NotFound => Table::new(),
        Err(e) => return Err(anyhow!("can't read config {}: {e}", path.display())),
    };
    let mut table = table;
    if let Some((managed, over)) = managed() {
        layer(
            &mut table,
            over.with_context(|| format!("in {}", managed.display()))?,
        );
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    resolve(table, cf, mf, dir).with_context(|| format!("in config {}", path.display()))
}

/// The machine's managed config, which an organization installs, read like
/// Claude Code's managed settings: it sits over the user's, which can't
/// change what it sets.  `THUMBS_MANAGED_CONFIG` names another file.
fn managed() -> Option<(PathBuf, anyhow::Result<Table>)> {
    let path = std::env::var_os("THUMBS_MANAGED_CONFIG")
        .map(PathBuf::from)
        .or_else(|| {
            [
                "/Library/Application Support/thumbs/managed.toml",
                "/etc/thumbs/managed.toml",
            ]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.exists())
        })?;
    let text = std::fs::read_to_string(&path).ok()?;
    let table = text.parse::<Table>().map_err(anyhow::Error::from);
    Some((path, table))
}

/// `over` on top of `base`, table by table.
fn layer(base: &mut Table, over: Table) {
    for (k, v) in over {
        match (base.get_mut(&k), v) {
            (Some(Value::Table(b)), Value::Table(o)) => layer(b, o),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

/// `system_prompt_file` and `tool_text_file` read into `system_prompt` and
/// `tool_text`, so an ablation can use text kept outside the tree, such as
/// another harness's prompt.  A relative path starts at the config's dir.
fn read_files(table: &mut Table, dir: &Path) -> anyhow::Result<()> {
    let path = |key: &str, v: Value| match v {
        Value::String(s) => Ok(dir.join(expand(Path::new(&s)))),
        _ => Err(anyhow!("{key} must be a path")),
    };
    if let Some(v) = table.remove("system_prompt_file") {
        let p = path("system_prompt_file", v)?;
        let text = std::fs::read_to_string(&p)
            .with_context(|| format!("system_prompt_file {}", p.display()))?;
        table.insert("system_prompt".into(), Value::String(text));
    }
    if let Some(v) = table.remove("tool_text_file") {
        let p = path("tool_text_file", v)?;
        let text = std::fs::read_to_string(&p)
            .with_context(|| format!("tool_text_file {}", p.display()))?;
        let json: serde_json::Value = serde_json::from_str(&text)
            .with_context(|| format!("tool_text_file {} isn't JSON", p.display()))?;
        let mut tools = match table.remove("tool_text") {
            Some(Value::Table(t)) => t,
            _ => Table::new(),
        };
        let from_file =
            Table::deserialize(json).map_err(|e| anyhow!("tool_text_file {}: {e}", p.display()))?;
        for (name, text) in from_file {
            tools.entry(name).or_insert(text);
        }
        table.insert("tool_text".into(), Value::Table(tools));
    }
    Ok(())
}

pub fn resolve(
    mut table: Table,
    cf: &ConfigFlags,
    mf: &ModelFlags,
    dir: &Path,
) -> anyhow::Result<Settings> {
    let profiles = match table.remove("profiles") {
        Some(Value::Table(t)) => t,
        Some(_) => bail!("profiles must be a table of tables, like [profiles.sonnet]"),
        None => Table::new(),
    };
    // `profile = "NAME"` at the top is the one a node uses when no flag
    // names one, so the Mac app's node starts with it too.
    let default = match table.remove("profile") {
        Some(Value::String(s)) => Some(s),
        Some(_) => bail!("profile must be the name of a [profiles.NAME] table"),
        None => None,
    };
    if let Some(name) = cf.profile.as_ref().or(default.as_ref()) {
        let Some(Value::Table(p)) = profiles.get(name) else {
            let have: Vec<&str> = profiles.keys().map(String::as_str).collect();
            bail!(
                "no profile {name:?}; the config has: {}",
                if have.is_empty() {
                    "none".to_string()
                } else {
                    have.join(", ")
                }
            );
        };
        merge(&mut table, p);
    }
    read_files(&mut table, dir)?;
    let mcp = match table.remove("mcp") {
        Some(v) => {
            Vec::<McpServerConfig>::deserialize(v).map_err(|e| anyhow!("bad [[mcp]] entry: {e}"))?
        }
        None => Vec::new(),
    };
    let trace_dir = match (&cf.trace_dir, table.remove("trace_dir")) {
        (Some(p), _) => expand(p),
        (None, Some(Value::String(s))) => expand(Path::new(&s)),
        (None, Some(_)) => bail!("trace_dir must be a string"),
        (None, None) => home().join(".thumbs/traces"),
    };
    let mut adapters = vec![home().join(".thumbs/adapters")];
    match table.remove("adapters") {
        Some(Value::Array(a)) => {
            for v in a {
                let Value::String(p) = v else {
                    bail!("adapters must be a list of paths")
                };
                adapters.push(dir.join(expand(Path::new(&p))));
            }
        }
        Some(_) => bail!("adapters must be a list of paths"),
        None => {}
    }
    let programs = match table.remove("programs") {
        Some(v) => Vec::<String>::deserialize(v)
            .map_err(|_| anyhow!("programs must be a list of names or paths"))?
            .into_iter()
            .map(|p| {
                if p.contains('/') {
                    expand(Path::new(&p)).to_string_lossy().into_owned()
                } else {
                    p
                }
            })
            .collect(),
        None => Vec::new(),
    };
    let writes = match table.remove("extensions") {
        Some(Value::Table(mut t)) => match t.remove("writes") {
            Some(v) => Deserialize::deserialize(v)
                .map_err(|_| anyhow!("[extensions] writes is \"ask\", \"allow\" or \"deny\""))?,
            None => Default::default(),
        },
        Some(_) => bail!("extensions must be a table"),
        None => Default::default(),
    };
    let disabled_tools = match table.remove("disabled_tools") {
        Some(v) => Vec::<String>::deserialize(v)
            .map_err(|_| anyhow!("disabled_tools must be a list of tool names"))?,
        None => Vec::new(),
    };
    let providers = crate::providers::parse(table.remove("model_providers"))?;
    let mut pick = match table.get("model") {
        Some(Value::String(_)) => table
            .remove("model")
            .and_then(|v| v.as_str().map(String::from)),
        _ => None,
    };
    let mut mf = mf.clone();
    if !providers.is_empty() && mf.kind.is_none() && mf.base_url.is_none() {
        pick = mf.model.take().or(pick);
    }
    let mf = &mf;
    let idle_exit = match table.remove("idle_exit") {
        Some(v) => Some(
            u64::deserialize(v).map_err(|_| anyhow!("idle_exit must be a number of seconds"))?,
        ),
        None => None,
    };
    let mut sign_in = BTreeMap::new();
    match table.remove("sign_in") {
        Some(Value::Table(hosts)) => {
            for (host, how) in hosts {
                if !how.is_table() {
                    bail!("[sign_in.{host:?}] must be a table");
                }
                sign_in.insert(host, lua_of(&how));
            }
        }
        Some(_) => bail!("sign_in must be a table of hosts"),
        None => {}
    }
    let research = match table.remove("research") {
        Some(Value::Table(mut r)) => match r.remove("model") {
            Some(m @ Value::Table(_)) => Some(serde_json::to_value(m)?),
            Some(_) => bail!("[research.model] must be a table"),
            None => None,
        },
        Some(_) => bail!("research must be a table, like [research.model]"),
        None => None,
    };
    let mut preset = None;
    if let Some(Value::Table(tools)) = table.get_mut("tools")
        && tools.get("start").and_then(Value::as_str) == Some("pi")
    {
        tools.remove("start");
        preset = Some(Preset::Pi);
    }
    preset = mf.tools.or(preset);
    let known = serde_json::to_value(SessionConfig::default())?;
    for k in table.keys() {
        if known.get(k).is_none() {
            eprintln!("thumbs: ignoring unknown config key {k:?}");
        }
    }
    let named = table.contains_key("model")
        || [&mf.kind, &mf.base_url, &mf.model]
            .iter()
            .any(|f| f.is_some());
    let json = serde_json::to_value(&table)?;
    let mut session = SessionConfig::default().merged(Some(&json))?;
    let m = &mut session.model;
    for (field, flag) in [
        (&mut m.kind, &mf.kind),
        (&mut m.base_url, &mf.base_url),
        (&mut m.model, &mf.model),
    ] {
        if let Some(v) = flag {
            *field = v.clone();
        }
    }
    if !named {
        crate::accounts::mark(m);
    }
    if let Some(v) = &mf.api_key_env {
        m.api_key_env = Some(v.clone());
    }
    if let Some(v) = mf.max_tokens {
        m.max_tokens = Some(v);
    }
    match preset {
        Some(Preset::Pi | Preset::All) => session.tools.start = ToolStart::Mode(StartMode::All),
        Some(Preset::Search) => session.tools.start = ToolStart::Mode(StartMode::Search),
        None => {}
    }
    Ok(Settings {
        session,
        preset,
        mcp,
        trace_dir,
        adapters,
        programs,
        writes,
        disabled_tools,
        captures: home().join(".thumbs/captures"),
        home: home(),
        sign_in,
        research,
        idle_exit,
        providers,
        pick,
    })
}

/// A TOML value as a Lua literal, for a manifest the harness writes.
fn lua_of(v: &Value) -> String {
    match v {
        Value::String(s) => thumbs_script::adapter::lua_str(s),
        Value::Integer(n) => n.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::Datetime(d) => thumbs_script::adapter::lua_str(&d.to_string()),
        Value::Array(a) => format!(
            "{{{}}}",
            a.iter().map(lua_of).collect::<Vec<_>>().join(", ")
        ),
        Value::Table(t) => format!(
            "{{{}}}",
            t.iter()
                .map(|(k, v)| format!("[{}] = {}", thumbs_script::adapter::lua_str(k), lua_of(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Layers `over` on `base` table by table; anything else, arrays included,
/// is replaced.
fn merge(base: &mut Table, over: &Table) {
    for (k, v) in over {
        match (base.get_mut(k), v) {
            (Some(Value::Table(b)), Value::Table(o)) => merge(b, o),
            _ => {
                base.insert(k.clone(), v.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(toml: &str, profile: Option<&str>, mf: ModelFlags) -> anyhow::Result<Settings> {
        let cf = ConfigFlags {
            profile: profile.map(str::to_string),
            ..Default::default()
        };
        resolve(toml.parse().unwrap(), &cf, &mf, Path::new("/nowhere"))
    }

    const CONFIG: &str = r#"
system_prompt = "be brief in {cwd}"
max_steps = 9
trace_dir = "/tmp/t"

[model]
base_url = "http://127.0.0.1:8080/v1"
model = "local"
api_key_cmd = "echo not-a-key"

[tools]
start = "search"

[[mcp]]
name = "echo"
command = "mcp_echo"

[profiles.big.model]
kind = "anthropic-bearer"
base_url = "https://gateway.example/v1"
model = "big"
api_key_env = "BIG_KEY"

[profiles.pi.tools]
start = "pi"
"#;

    #[test]
    fn the_file_sets_everything() {
        let s = settings(CONFIG, None, ModelFlags::default()).unwrap();
        assert_eq!(
            s.session.system_prompt.as_deref(),
            Some("be brief in {cwd}")
        );
        assert_eq!(s.session.max_steps, 9);
        assert_eq!(s.trace_dir, PathBuf::from("/tmp/t"));
        assert_eq!(s.session.model.model, "local");
        assert_eq!(
            s.session.model.extra["api_key_cmd"],
            serde_json::json!("echo not-a-key")
        );
        assert_eq!(s.session.tools.start, ToolStart::Mode(StartMode::Search));
        assert_eq!(s.mcp[0].name, "echo");
        assert_eq!(s.preset, None);
    }

    #[test]
    fn programs_and_disabled_tools_are_lists() {
        let file =
            format!("programs = [\"git\", \"~/bin/club\"]\ndisabled_tools = [\"bash\"]\n{CONFIG}");
        let s = settings(&file, None, ModelFlags::default()).unwrap();
        assert_eq!(s.programs[0], "git");
        assert_eq!(s.programs[1], home().join("bin/club").to_string_lossy());
        assert_eq!(s.disabled_tools, ["bash"]);
        let none = settings(CONFIG, None, ModelFlags::default()).unwrap();
        assert!(none.programs.is_empty(), "no programs run unless named");
        let bad = format!("programs = \"git\"\n{CONFIG}");
        assert!(settings(&bad, None, ModelFlags::default()).is_err());
    }

    #[test]
    fn writes_are_asked_about_unless_the_config_says() {
        use thumbs_script::connect::Writes;
        let none = settings(CONFIG, None, ModelFlags::default()).unwrap();
        assert_eq!(none.writes, Writes::Ask);
        for (word, writes) in [("allow", Writes::Allow), ("deny", Writes::Deny)] {
            let file = format!("{CONFIG}\n[extensions]\nwrites = \"{word}\"\n");
            let s = settings(&file, None, ModelFlags::default()).unwrap();
            assert_eq!(s.writes, writes);
        }
        let bad = format!("{CONFIG}\n[extensions]\nwrites = \"sometimes\"\n");
        assert!(settings(&bad, None, ModelFlags::default()).is_err());
    }

    #[test]
    fn a_profile_swaps_the_model_and_keeps_the_rest() {
        let s = settings(CONFIG, Some("big"), ModelFlags::default()).unwrap();
        assert_eq!(s.session.model.kind, "anthropic-bearer");
        assert_eq!(s.session.model.model, "big");
        assert_eq!(s.session.model.api_key_env.as_deref(), Some("BIG_KEY"));
        assert_eq!(s.session.max_steps, 9);
        let pi = settings(CONFIG, Some("pi"), ModelFlags::default()).unwrap();
        assert_eq!(pi.preset, Some(Preset::Pi));
        assert_eq!(pi.session.tools.start, ToolStart::Mode(StartMode::All));
        let err = settings(CONFIG, Some("nope"), ModelFlags::default()).unwrap_err();
        assert!(err.to_string().contains("big, pi"), "{err}");
    }

    #[test]
    fn the_file_can_name_the_profile_a_flag_overrides() {
        let file = format!("profile = \"big\"\n{CONFIG}");
        let s = settings(&file, None, ModelFlags::default()).unwrap();
        assert_eq!(s.session.model.model, "big");
        let pi = settings(&file, Some("pi"), ModelFlags::default()).unwrap();
        assert_eq!(pi.session.model.model, "local");
        assert_eq!(pi.preset, Some(Preset::Pi));
    }

    #[test]
    fn flags_beat_the_file() {
        let mf = ModelFlags {
            model: Some("flagged".into()),
            base_url: Some("http://x/v1".into()),
            tools: Some(Preset::Pi),
            max_tokens: Some(8192),
            ..Default::default()
        };
        let s = settings(CONFIG, Some("big"), mf).unwrap();
        assert_eq!(s.session.model.max_tokens, Some(8192));
        assert_eq!(s.session.model.model, "flagged");
        assert_eq!(s.session.model.base_url, "http://x/v1");
        assert_eq!(s.session.model.kind, "anthropic-bearer");
        assert_eq!(s.preset, Some(Preset::Pi));
        assert_eq!(s.session.tools.start, ToolStart::Mode(StartMode::All));
    }

    #[test]
    fn prompt_and_tool_text_come_from_files_beside_the_config() {
        let d = std::env::temp_dir().join(format!("thumbs-config-files-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("system.txt"), "pi says hi in {cwd}").unwrap();
        let tools = r#"{"bash": {"description": "from the file", "input_schema": {"type": "object"}},
                        "read": {"description": "the file loses to the config"}}"#;
        std::fs::write(d.join("tools.json"), tools).unwrap();
        let toml = r#"
system_prompt_file = "system.txt"
tool_text_file = "tools.json"
tool_order = ["read", "bash"]
error_prefix = false
reasoning = "keep"
on_length = "end"

[tool_text.read]
description = "from the config"

[guards]
repeats = false
stuck_after = 0
stuck_after_fail = 0
streak_idle_stuck = 0
exit_code_streak = true

[builtins]
edit = "strict"
bash_output = "tail"
edit_applied = false
edit_aliases = false
edit_context = false
edit_whole = false
text = "pi"
"#;
        let path = d.join("ablation.toml");
        std::fs::write(&path, toml).unwrap();
        let cf = ConfigFlags {
            config: Some(path),
            ..Default::default()
        };
        let s = load(&cf, &ModelFlags::default()).unwrap().session;
        assert_eq!(s.system_prompt.as_deref(), Some("pi says hi in {cwd}"));
        assert_eq!(
            s.tool_text["bash"].description.as_deref(),
            Some("from the file")
        );
        assert_eq!(
            s.tool_text["bash"].input_schema,
            Some(serde_json::json!({"type": "object"}))
        );
        assert_eq!(
            s.tool_text["read"].description.as_deref(),
            Some("from the config")
        );
        assert_eq!(s.tool_order, ["read", "bash"]);
        assert!(!s.error_prefix && !s.guards.repeats);
        assert_eq!((s.guards.stuck_after, s.guards.streak_stuck), (0, 6));
        assert_eq!(s.builtins.edit, thumbs_core::EditMode::Strict);
        assert_eq!(s.builtins.bash_output, thumbs_core::BashOutput::Tail);
        assert_eq!(s.reasoning, thumbs_core::Reasoning::Keep);
        assert_eq!(s.on_length, thumbs_core::OnLength::End);
        let g = &s.guards;
        assert_eq!((g.stuck_after_fail, g.streak_idle_stuck), (0, 0));
        assert!(g.exit_code_streak);
        let b = &s.builtins;
        assert!(!b.edit_applied && !b.edit_aliases && !b.edit_context && !b.edit_whole);
        assert_eq!(b.text, thumbs_core::ToolWords::Pi);
        let missing = settings(
            "system_prompt_file = \"nope.txt\"",
            None,
            ModelFlags::default(),
        );
        assert!(format!("{:#}", missing.unwrap_err()).contains("/nowhere/nope.txt"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_empty_config_is_the_defaults() {
        let s = settings("", None, ModelFlags::default()).unwrap();
        let mut defaults = SessionConfig::default();
        crate::accounts::mark(&mut defaults.model);
        assert_eq!(s.session, defaults);
        assert!(s.trace_dir.ends_with(".thumbs/traces"));
        assert!(s.mcp.is_empty());
    }
}
