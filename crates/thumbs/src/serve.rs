//! `thumbs node`: a long-running node, over HTTP (the WebSocket and the web
//! UI) or over stdio for a parent process such as the Python driver.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Args;
use thumbs_core::Node;
use thumbs_proto::{ClientMsg, ServerMsg, SessionState, to_line};
use thumbs_web::{CaptureSink, Connect, TraceIndex, TracePage, WebOptions};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::config::{self, ConfigFlags, ModelFlags};
use crate::setup;

#[derive(Args, Debug)]
pub struct NodeArgs {
    #[command(flatten)]
    pub model: ModelFlags,
    /// Where to serve HTTP: the web UI at /, the WebSocket at /ws
    #[arg(long, default_value = "127.0.0.1:7878")]
    pub listen: SocketAddr,
    /// Speak one JSON message per line on stdin and stdout instead of HTTP
    #[arg(long)]
    pub stdio: bool,
    /// The main session's working directory [default: .]
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Serve a made-up club schedule site at /site/, to teach and test the builder on
    #[arg(long)]
    pub test_site: bool,
    /// Work as an assistant for the user's sites that keeps the tools it
    /// makes, unless the config has a system prompt of its own
    #[arg(long)]
    pub assistant: bool,
}

pub async fn node(cf: &ConfigFlags, a: NodeArgs) -> anyhow::Result<()> {
    let mut settings = config::load(cf, &a.model)?;
    // Someone works here turn after turn, so name the goals unless the
    // config says not to.
    settings.session.goals.get_or_insert(true);
    if a.assistant {
        settings
            .session
            .system_prompt
            .get_or_insert_with(|| thumbs_core::prompt::ASSISTANT_PROMPT.to_string());
    }
    // Mapping a site is the researcher's work, done in a session of its own
    // that starts with these; the person's sessions hand it over.
    settings.session.tools.hide.get_or_insert_with(|| {
        thumbs_script::research::MAPPING
            .iter()
            .map(|s| s.to_string())
            .collect()
    });
    let cwd = match &a.cwd {
        Some(d) => config::expand(d)
            .canonicalize()
            .with_context(|| format!("--cwd {}", d.display()))?,
        None => std::env::current_dir()?,
    };
    let node = setup::node(&settings, cwd, true).await?;
    if a.stdio {
        return stdio(node).await;
    }
    let listener = TcpListener::bind(a.listen)
        .await
        .with_context(|| format!("can't listen on {}", a.listen))?;
    let addr = listener.local_addr()?;
    println!(
        "thumbs node on http://{addr}/ (WebSocket ws://{addr}/ws), traces in {}, captures in {}",
        settings.trace_dir.display(),
        settings.captures.display()
    );
    let connect: Connect = {
        let node = node.clone();
        Arc::new(move || node.connect())
    };
    let link = |s: &str| format!("/trace/{s}");
    let dir = settings.trace_dir.clone();
    let trace_index: TraceIndex =
        Arc::new(move || thumbs_trace::render_index_html_with(&dir, &link));
    let dir = settings.trace_dir.clone();
    let trace_page: TracePage =
        Arc::new(move |s| thumbs_trace::render_session_html_with(&dir, s, &link));
    let store = setup::captures(&settings);
    let vault = setup::vault(&settings);
    let desk = thumbs_script::teach::Desk::global();
    desk.set_base(&format!("http://{addr}"));
    let capture: CaptureSink = {
        let desk = desk.clone();
        Arc::new(move |msg| {
            let put: thumbs_script::capture::Put =
                serde_json::from_value(msg).map_err(|e| format!("bad capture.put: {e}"))?;
            let name = put.capture.clone();
            let script = put.exchange.is_script();
            let line = format!("{} {}", put.exchange.method, put.exchange.url);
            let lesson = desk.get(&name);
            let site = lesson.as_ref().map(|l| l.url.as_str());
            // The signed-in session, before cleaning takes it out.
            let session = thumbs_script::teach::keep_session(
                &store,
                vault.as_ref(),
                &name,
                site,
                &put.exchange,
            )?;
            let moved = store.put_into(put, vault.as_ref())?;
            if !script {
                desk.saw(&name);
            }
            Ok(format!(
                "kept {line}, {moved} secrets moved to the vault{}",
                if session { ", session kept" } else { "" }
            ))
        })
    };
    let teach = {
        let dir = extension_dir();
        let (lesson_desk, done_desk) = (desk.clone(), desk.clone());
        thumbs_web::Teach {
            page: Arc::new(move |c| thumbs_script::teach::page(c, &dir)),
            lesson: Arc::new(move |c| lesson_desk.take(c)),
            done: Arc::new(move |c| done_desk.finish(c)),
        }
    };
    thumbs_web::serve_on(
        listener,
        WebOptions {
            listen: addr,
            connect,
            trace_index: Some(trace_index),
            trace_page: Some(trace_page),
            capture: Some(capture),
            teach: Some(teach),
            site: a.test_site.then(|| {
                println!(
                    "test site on http://{addr}/site/ (sign in as {} / {})",
                    thumbs_script::testsite::EMAIL,
                    thumbs_script::testsite::PASSWORD
                );
                test_site()
            }),
        },
    )
    .await
}

/// Where the thumbs extension is, for the page that says how to add it:
/// the `extension` folder of the checkout the binary was built in.
fn extension_dir() -> String {
    let exe = std::env::current_exe().unwrap_or_default();
    exe.ancestors()
        .map(|d| d.join("extension"))
        .find(|d| d.join("manifest.json").is_file())
        .map(|d| d.display().to_string())
        .unwrap_or_else(|| "the extension folder of your thumbs checkout".into())
}

/// The made-up site, answering through the node's own listener.
fn test_site() -> thumbs_web::SiteHandler {
    let site = Arc::new(thumbs_script::testsite::Site::default());
    Arc::new(move |method, path, headers, body| {
        let req = thumbs_script::connect::HttpRequest {
            method: method.into(),
            url: path.into(),
            headers,
            body: Some(body),
        };
        let r = site.handle(&req, path);
        (r.status, r.headers, r.body)
    })
}

/// Bridges stdin and stdout to one node connection.  When stdin closes, the
/// node finishes the turns it's running and then exits, so a driver can send
/// a `say` and hang up.
async fn stdio(node: Arc<Node>) -> anyhow::Result<()> {
    let (tx, mut rx) = node.connect();
    let (out, mut lines) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(mut line) = lines.recv().await {
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let forward = out.clone();
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if forward.send(to_line(&msg)).is_err() {
                break;
            }
        }
    });
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = stdin.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<ClientMsg>(&line) {
            Ok(msg) => {
                if tx.send(msg).is_err() {
                    break;
                }
            }
            Err(e) => {
                let err = ServerMsg::Error {
                    message: format!("bad message: {e}. Send one ClientMsg JSON object per line."),
                };
                let _ = out.send(to_line(&err));
            }
        }
    }
    // A say sent just before hanging up may not have started its turn yet.
    tokio::time::sleep(Duration::from_millis(200)).await;
    while node
        .sessions()
        .iter()
        .any(|s| s.state == SessionState::Working)
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(tx);
    drop(out);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    Ok(())
}
