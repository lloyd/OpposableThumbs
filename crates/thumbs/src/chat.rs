//! `thumbs` with no subcommand: the session, as `claude` runs one.  Alone it
//! opens the terminal client, `-p` (or `thumbs exec`) runs one job and
//! prints the answer, and both start the node when it isn't running.  The
//! flags are Claude Code's.

use std::io::{IsTerminal, Read};
use std::process::ExitCode;

use anyhow::{Context, bail};
use clap::{Args, ValueEnum};
use serde_json::json;
use thumbs_tui::Options;
use thumbs_tui::oneoff::{self, Format};

use crate::config::{self, ConfigFlags, ModelFlags};

#[derive(Args, Debug, Clone, Default)]
pub struct ChatArgs {
    /// Print the answer and exit, instead of the interactive session
    #[arg(short = 'p', long = "print")]
    pub print: bool,
    /// How -p prints: the answer alone, one JSON result, or every event as a JSON line
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    pub output_format: OutputFormat,
    /// Continue the newest session in this directory
    #[arg(short = 'c', long = "continue")]
    pub resume_last: bool,
    /// Resume a session by id, or pick one when none is given
    #[arg(short = 'r', long, num_args = 0..=1, default_missing_value = "")]
    pub resume: Option<String>,
    /// The session's id, which picks it back up if it ran before
    #[arg(long)]
    pub session_id: Option<String>,
    /// The model, by name: opus, gemini, provider/model or a model's id
    #[arg(long)]
    pub model: Option<String>,
    /// A node elsewhere, by its WebSocket URL [default: this machine's,
    /// started if need be]
    #[arg(long, hide = true)]
    pub url: Option<String>,
    /// What to say first.  Piped input goes before it.
    pub prompt: Vec<String>,
}

#[derive(ValueEnum, Clone, Copy, Debug, Default, PartialEq)]
pub enum OutputFormat {
    #[default]
    Text,
    Json,
    StreamJson,
}

pub async fn chat(cf: &ConfigFlags, a: ChatArgs) -> anyhow::Result<ExitCode> {
    let piped = !std::io::stdin().is_terminal();
    let mut prompt = a.prompt.join(" ");
    if piped {
        let mut input = String::new();
        std::io::stdin()
            .read_to_string(&mut input)
            .context("can't read stdin")?;
        if !input.trim().is_empty() {
            prompt = match prompt.trim().is_empty() {
                true => input,
                false => format!("{}\n\n{prompt}", input.trim_end()),
            };
        }
    }
    let cwd = std::env::current_dir()?.display().to_string();
    let session = match (&a.resume, &a.session_id) {
        (Some(id), _) if !id.is_empty() => Some(id.clone()),
        (_, Some(id)) => Some(id.clone()),
        _ if a.resume_last => Some(newest(cf, &cwd)?),
        _ => None,
    };
    let picker = a.resume.as_deref() == Some("");
    let o = Options {
        url: a.url.clone().unwrap_or_else(|| thumbs_client::LOCAL.into()),
        cwd,
        env: Some(std::env::vars().collect()),
        config: a.model.as_ref().map(|m| json!({"model": {"pick": m}})),
        session,
        prompt: Some(prompt).filter(|p| !p.trim().is_empty()),
        picker,
    };
    if a.print || piped {
        if picker {
            bail!("-p needs a session id after --resume");
        }
        let format = match a.output_format {
            OutputFormat::Text => Format::Text,
            OutputFormat::Json => Format::Json,
            OutputFormat::StreamJson => Format::StreamJson,
        };
        let done = oneoff::run(o, format, &mut std::io::stdout()).await?;
        return Ok(if done.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    thumbs_tui::interactive(o).await?;
    Ok(ExitCode::SUCCESS)
}

/// The newest session that ran in `cwd`, for `--continue`.
fn newest(cf: &ConfigFlags, cwd: &str) -> anyhow::Result<String> {
    let settings = config::load(cf, &ModelFlags::default())?;
    thumbs_trace::list(&settings.trace_dir)
        .into_iter()
        .find(|s| s.parent.is_none() && s.cwd == cwd && s.turns > 0)
        .map(|s| s.session)
        .with_context(|| format!("no session has run in {cwd} yet, so there's none to continue"))
}
