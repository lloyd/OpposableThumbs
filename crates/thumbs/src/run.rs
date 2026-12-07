//! `thumbs run`: one headless turn on an embedded node, the reference UI
//! (rule 5) and what benches drive.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, bail};
use clap::Args;
use serde_json::json;
use thumbs_core::Node;
use thumbs_proto::{EventKind, ServerMsg};

use crate::config::{self, ConfigFlags, ModelFlags};
use crate::setup;

#[derive(Args, Debug)]
pub struct RunArgs {
    #[command(flatten)]
    pub model: ModelFlags,
    /// The working directory for the session and its tools [default: .]
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Print one JSON object with the result and its numbers
    #[arg(long)]
    pub json: bool,
    /// The session id: names the trace, and picks the session to continue
    #[arg(long)]
    pub session: Option<String>,
    /// Continue an earlier session from its trace: --session's, or the
    /// newest one in the trace dir
    #[arg(long = "continue")]
    pub resume: bool,
    /// A shell command the harness runs itself after each file change, to
    /// score the work ([verify] command, such as "pytest -q")
    #[arg(long)]
    pub verify: Option<String>,
    /// The prompt.  `-` reads it from stdin.
    #[arg(required = true, num_args = 1..)]
    pub prompt: Vec<String>,
}

pub async fn run(cf: &ConfigFlags, a: RunArgs) -> anyhow::Result<ExitCode> {
    let mut settings = config::load(cf, &a.model)?;
    if let Some(command) = &a.verify {
        settings.session.verify.command = Some(command.clone());
    }
    let prompt = prompt(&a.prompt)?;
    let cwd = match &a.cwd {
        Some(d) => config::expand(d)
            .canonicalize()
            .with_context(|| format!("--cwd {}", d.display()))?,
        None => std::env::current_dir()?,
    };
    let node = setup::node(&settings, cwd.clone(), false).await?;
    let session = if a.resume {
        let id = match a.session {
            Some(id) => id,
            None => newest(&settings.trace_dir)?,
        };
        node.resume_session(&id, a.cwd.is_some().then_some(cwd), None)?
    } else {
        node.open_session(a.session, Some(cwd), None)?
    };
    let printer = tokio::spawn(narrate(node.subscribe(&session, u64::MAX)?));
    tokio::spawn(cancel_on_interrupt(node.clone(), session.clone()));
    let turn = node.run_turn(&session, &prompt).await?;
    // The printer stops at turn.ended, so the turn's last words reach stderr
    // before the answer reaches stdout.  The bound only guards a lost event.
    if tokio::time::timeout(std::time::Duration::from_secs(2), printer)
        .await
        .is_err()
    {
        eprintln!("thumbs: the narration did not catch up");
    }
    eprintln!();
    let trace = settings.trace_dir.join(format!("{session}.jsonl"));
    if a.json {
        let out = json!({
            "session": session,
            "text": turn.text,
            "steps": turn.steps,
            "tokens_in": turn.tokens_in,
            "tokens_out": turn.tokens_out,
            "cached": turn.cached,
            "ms": turn.ms,
            "reason": turn.reason,
            "trace": trace.display().to_string(),
        });
        println!("{out}");
    } else {
        println!("{}", turn.text);
    }
    std::io::stdout().flush()?;
    Ok(if turn.reason == "error" {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn prompt(words: &[String]) -> anyhow::Result<String> {
    if words.len() == 1 && words[0] == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        return Ok(s);
    }
    Ok(words.join(" "))
}

/// The newest top-level session in the trace dir, for `--continue` alone.
fn newest(dir: &Path) -> anyhow::Result<String> {
    match thumbs_trace::list(dir)
        .into_iter()
        .find(|s| s.parent.is_none())
    {
        Some(s) => Ok(s.session),
        None => bail!(
            "--continue found no session to continue in {}; pass --session",
            dir.display()
        ),
    }
}

/// Streams the turn to stderr, so stdout stays the answer alone.
async fn narrate(mut rx: tokio::sync::mpsc::UnboundedReceiver<ServerMsg>) {
    let mut err = std::io::stderr();
    while let Some(msg) = rx.recv().await {
        let ServerMsg::Event(e) = msg else { continue };
        let _ = match e.kind {
            EventKind::TurnEnded { .. } => {
                let _ = err.flush();
                return;
            }
            EventKind::TextDelta { text } => write!(err, "{text}"),
            EventKind::Message { .. } => writeln!(err),
            EventKind::ToolCalled { tool, args, .. } => writeln!(err, "> {tool} {args}"),
            EventKind::ToolReturned {
                ok: false, preview, ..
            } => writeln!(err, "! {preview}"),
            EventKind::JobStarted { job, tool } => writeln!(err, "~ {tool} is now job {job}"),
            EventKind::Error { message } => writeln!(err, "error: {message}"),
            EventKind::VerifyRan {
                why, exit, score, ..
            } => writeln!(err, "= verify ({why}): exit {exit:?}, score {score:.3}"),
            EventKind::FilesRestored { files, score, .. } => {
                writeln!(err, "= restored {} at score {score:.3}", files.join(", "))
            }
            _ => Ok(()),
        };
        let _ = err.flush();
    }
}

/// The first Ctrl-C cancels the turn, so the trace says how it ended; the
/// second quits.
async fn cancel_on_interrupt(node: Arc<Node>, session: String) {
    if tokio::signal::ctrl_c().await.is_ok() {
        eprintln!("\nthumbs: cancelling the turn (Ctrl-C again quits)");
        let _ = node.cancel(&session);
    }
    if tokio::signal::ctrl_c().await.is_ok() {
        std::process::exit(130);
    }
}
