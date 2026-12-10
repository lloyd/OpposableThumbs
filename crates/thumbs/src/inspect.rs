//! The commands that look rather than run: `thumbs trace`, `thumbs tools`
//! and `thumbs mcp probe`.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::{Args, Subcommand};
use thumbs_trace::TraceQuery;

use crate::config::{self, ConfigFlags, ModelFlags};
use crate::setup;

#[derive(Subcommand, Debug)]
pub enum TraceCmd {
    /// Sessions, newest first
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// A session as a tree, or one step and its neighbors with --at
    Show {
        /// The session [default: the newest]
        session: Option<String>,
        #[arg(long)]
        at: Option<u64>,
        /// Events shown on each side of --at
        #[arg(long, default_value_t = 3)]
        around: usize,
    },
    /// The chain of causes from a step back to the message that started it
    Why { session: String, seq: u64 },
    /// The tool-call sequence, one line each
    Calls {
        /// The session [default: the newest]
        session: Option<String>,
    },
    /// Patterns across every trace in a directory
    Stats {
        /// The directory [default: the trace dir]
        dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Events matching text, kind, tool or session
    Search(SearchArgs),
    /// Writes a session's page, or the index of all of them, as HTML
    Html {
        /// The session [default: the index of every session]
        session: Option<String>,
        /// The file to write [default: <trace dir>/<session or index>.html]
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Args, Debug)]
pub struct SearchArgs {
    /// Text to find; empty matches whatever the filters let through
    #[arg(default_value = "")]
    text: String,
    #[arg(long)]
    regex: bool,
    #[arg(long)]
    case_sensitive: bool,
    /// Event kinds such as tool.called (repeatable)
    #[arg(long = "kind")]
    kinds: Vec<String>,
    #[arg(long)]
    tool: Option<String>,
    #[arg(long)]
    session: Option<String>,
    #[arg(long)]
    since: Option<String>,
    #[arg(long)]
    until: Option<String>,
    /// Also look inside request, response and tool payloads
    #[arg(long)]
    payloads: bool,
    #[arg(long, default_value_t = 50)]
    limit: usize,
}

fn trace_dir(cf: &ConfigFlags) -> anyhow::Result<PathBuf> {
    Ok(config::load(cf, &ModelFlags::default())?.trace_dir)
}

fn session_or_newest(dir: &Path, session: Option<String>) -> anyhow::Result<String> {
    match session {
        Some(s) => Ok(s),
        None => match thumbs_trace::list(dir).into_iter().next() {
            Some(s) => Ok(s.session),
            None => bail!("no traces in {}", dir.display()),
        },
    }
}

pub fn trace(cf: &ConfigFlags, cmd: TraceCmd) -> anyhow::Result<()> {
    let dir = trace_dir(cf)?;
    let out = match cmd {
        TraceCmd::Ls { json } => {
            let list = thumbs_trace::list(&dir);
            if json {
                serde_json::to_string_pretty(&list)?
            } else {
                thumbs_trace::render_list(&list)
            }
        }
        TraceCmd::Show {
            session,
            at,
            around,
        } => {
            let t = thumbs_trace::load(&dir, &session_or_newest(&dir, session)?)?;
            match at {
                Some(at) => thumbs_trace::render_at(&t, at, around)?,
                None => thumbs_trace::render_tree(&t),
            }
        }
        TraceCmd::Why { session, seq } => {
            let t = thumbs_trace::load(&dir, &session)?;
            thumbs_trace::render_why(&thumbs_trace::why(&t, seq)?)
        }
        TraceCmd::Calls { session } => {
            let t = thumbs_trace::load(&dir, &session_or_newest(&dir, session)?)?;
            thumbs_trace::render_calls(&thumbs_trace::calls(&t))
        }
        TraceCmd::Stats { dir: d, json } => {
            let d = d.map(|p| config::expand(&p)).unwrap_or(dir);
            let traces = thumbs_trace::load_all(&d);
            if traces.is_empty() {
                bail!("no traces in {}", d.display());
            }
            let s = thumbs_trace::stats(&traces);
            if json {
                serde_json::to_string_pretty(&s)?
            } else {
                thumbs_trace::render_stats(&s)
            }
        }
        TraceCmd::Search(a) => {
            let q = TraceQuery {
                text: a.text,
                regex: a.regex,
                case_sensitive: a.case_sensitive,
                kinds: a.kinds,
                tool: a.tool,
                session: a.session,
                since: a.since,
                until: a.until,
                in_payloads: a.payloads,
                limit: a.limit,
            };
            thumbs_trace::render_hits(&thumbs_trace::search(&dir, &q)?)
        }
        TraceCmd::Html { session, out } => {
            let (html, name) = match &session {
                Some(s) => (thumbs_trace::render_session_html(&dir, s)?, s.as_str()),
                None => (thumbs_trace::render_index_html(&dir)?, "index"),
            };
            let path = out
                .map(|p| config::expand(&p))
                .unwrap_or_else(|| dir.join(format!("{name}.html")));
            std::fs::write(&path, html).with_context(|| format!("writing {}", path.display()))?;
            path.display().to_string()
        }
    };
    println!("{}", out.trim_end());
    Ok(())
}

#[derive(Args, Debug)]
pub struct ToolsArgs {
    #[command(flatten)]
    pub model: ModelFlags,
    #[arg(long)]
    pub json: bool,
}

/// Every tool a node with this config registers.
pub async fn tools(cf: &ConfigFlags, a: ToolsArgs) -> anyhow::Result<()> {
    let settings = config::load(cf, &a.model)?;
    let mut tools = setup::tools(&settings).await;
    if settings.preset != Some(config::Preset::Pi) {
        tools.extend(thumbs_script::tool::tools(setup::adapters(&settings).await));
    }
    let specs: Vec<_> = tools
        .iter()
        .map(|t| t.spec())
        .filter(|s| !settings.disabled_tools.contains(&s.name))
        .collect();
    if a.json {
        println!("{}", serde_json::to_string_pretty(&specs)?);
        return Ok(());
    }
    let width = specs.iter().map(|s| s.name.len()).max().unwrap_or(0);
    for s in &specs {
        let first = s.description.lines().next().unwrap_or("");
        println!("{:width$}  {:12}  {}", s.name, s.source, clip(first, 100));
    }
    Ok(())
}

pub(crate) fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_string(),
    }
}

#[derive(Subcommand, Debug)]
pub enum McpCmd {
    /// Connects to a configured server and lists its tools
    Probe { name: String },
}

pub async fn mcp(cf: &ConfigFlags, cmd: McpCmd) -> anyhow::Result<()> {
    let McpCmd::Probe { name } = cmd;
    let settings = config::load(cf, &ModelFlags::default())?;
    let Some(cfg) = settings.mcp.iter().find(|m| m.name == name) else {
        let have: Vec<&str> = settings.mcp.iter().map(|m| m.name.as_str()).collect();
        bail!(
            "no [[mcp]] server named {name:?}; the config has: {}",
            if have.is_empty() {
                "none".to_string()
            } else {
                have.join(", ")
            }
        );
    };
    let server = thumbs_mcp::connect(cfg).await?;
    println!(
        "{name}: protocol {}, server {}",
        server.protocol_version(),
        server.server_info()
    );
    for t in server.tools() {
        let s = t.spec();
        println!(
            "  {}  {}",
            s.name,
            s.description.lines().next().unwrap_or("")
        );
    }
    Ok(())
}
