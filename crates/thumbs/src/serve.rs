//! `thumbs node`: a long-running node, over HTTP (the WebSocket and the web
//! UI) and the Unix socket clients on this machine use, or over stdio for a
//! parent process such as the Python driver.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::{Args, Subcommand};
use thumbs_client::{Home, Owner};
use thumbs_core::Node;
use thumbs_proto::{ClientMsg, ServerMsg, SessionState, to_line};
use thumbs_web::{CaptureSink, Connect, TraceIndex, TracePage, WebOptions};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::config::{self, ConfigFlags, ModelFlags, Settings};
use crate::setup;

/// How long a node a client started waits, unused, before it exits.
const IDLE_EXIT: u64 = 600;

#[derive(Args, Debug)]
pub struct NodeArgs {
    #[command(subcommand)]
    pub action: Option<NodeAction>,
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
    /// Started by a client: exit after `idle_exit` seconds (600 unless the
    /// config says) with nobody attached and no turn running, or when this
    /// binary is rebuilt and no turn is running, and step aside when
    /// another node already has the socket
    #[arg(long)]
    pub auto: bool,
}

#[derive(Subcommand, Debug)]
pub enum NodeAction {
    /// Says whether a node is running, and where
    Status,
    /// Stops the running node
    Stop,
}

pub async fn node(cf: &ConfigFlags, a: NodeArgs) -> anyhow::Result<()> {
    let home = Home::user();
    match a.action {
        Some(NodeAction::Status) => {
            match thumbs_client::status(&home) {
                Some(r) => println!(
                    "running: pid {}, {}, socket {}{}, log {}",
                    r.pid,
                    r.binary.display(),
                    home.socket().display(),
                    r.listen
                        .map(|l| format!(", http://{l}/"))
                        .unwrap_or_default(),
                    home.log().display()
                ),
                None => println!("not running"),
            }
            return Ok(());
        }
        Some(NodeAction::Stop) => {
            let stopped = thumbs_client::stop(&home).map_err(anyhow::Error::msg)?;
            println!("{}", if stopped { "stopped" } else { "not running" });
            return Ok(());
        }
        None => {}
    }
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
    if a.stdio {
        return stdio(setup::node(&settings, cwd, true).await?).await;
    }
    // Claimed before the node is built, which can take a second with many
    // adapters: a client that connects meanwhile waits in the socket's
    // backlog instead of starting a second node.
    let owner = match Owner::claim(&home) {
        Ok(Some(o)) => Some(o),
        Ok(None) if a.auto => {
            println!("thumbs node: another node has {}", home.socket().display());
            return Ok(());
        }
        Ok(None) => {
            eprintln!(
                "thumbs node: another node has {}, so this one serves HTTP only",
                home.socket().display()
            );
            None
        }
        Err(e) if a.auto => {
            return Err(e).with_context(|| format!("can't listen on {}", home.socket().display()));
        }
        Err(e) => {
            eprintln!(
                "thumbs node: can't listen on {} ({e}), so this one serves HTTP only",
                home.socket().display()
            );
            None
        }
    };
    if let Some(o) = &owner {
        o.record(None)?;
    }
    let started = std::env::current_exe()
        .ok()
        .and_then(|b| Some((thumbs_client::stamp(&b)?, b)));
    // A node a client started has no `main` of its own: each client opens
    // the session it wants, with its own prompt (the Mac app's assistant).
    let node = setup::node(&settings, cwd, !a.auto).await?;
    let tcp = match TcpListener::bind(a.listen).await {
        Ok(l) => Some(l),
        Err(e) if owner.is_some() => {
            eprintln!("thumbs node: no HTTP, since {} is taken: {e}", a.listen);
            None
        }
        Err(e) => return Err(e).with_context(|| format!("can't listen on {}", a.listen)),
    };
    let addr = tcp.as_ref().map(|l| l.local_addr()).transpose()?;
    if let Some(addr) = addr {
        println!(
            "thumbs node on http://{addr}/ (WebSocket ws://{addr}/ws), traces in {}, captures in {}",
            settings.trace_dir.display(),
            settings.captures.display()
        );
    }
    let live = Arc::new(AtomicUsize::new(0));
    let connect: Connect = {
        let (node, live) = (node.clone(), live.clone());
        Arc::new(move || counted(node.connect(), live.clone()))
    };
    let unix = match &owner {
        Some(o) => {
            if addr.is_some() {
                o.record(addr.map(|a| a.to_string()))?;
            }
            println!("thumbs node on {}", home.socket().display());
            let l = o.listener.try_clone()?;
            l.set_nonblocking(true)?;
            Some(tokio::net::UnixListener::from_std(l)?)
        }
        None => None,
    };
    let idle = a
        .auto
        .then(|| settings.idle_exit.unwrap_or(IDLE_EXIT))
        .filter(|&s| s > 0)
        .map(Duration::from_secs);
    let rebuilt = started.filter(|_| a.auto);
    let http = async {
        match tcp {
            Some(l) => http(l, &settings, connect.clone(), a.test_site).await,
            None => std::future::pending().await,
        }
    };
    let local = async {
        match unix {
            Some(l) => thumbs_web::serve_unix(l, connect.clone()).await,
            None => std::future::pending().await,
        }
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let r = tokio::select! {
        r = http => r,
        r = local => r,
        why = watch(node.clone(), live, idle, rebuilt) => {
            println!("thumbs node: exiting, {why}");
            Ok(())
        }
        _ = term.recv() => Ok(()),
        _ = tokio::signal::ctrl_c() => Ok(()),
    };
    drop(owner);
    if let Err(e) = &r {
        eprintln!("thumbs node: {e:#}");
    }
    // Its socket is gone; exit now rather than wait on work that won't
    // finish (a blocking read, a server's pipe) while holding the lock the
    // next node needs.
    std::process::exit(i32::from(r.is_err()));
}

/// Counts a connection while it lasts, for idle exit.  It ends when the
/// client's side lets go of its receiver, or the node's side closes.
fn counted(
    (tx, mut rx): (
        mpsc::UnboundedSender<ClientMsg>,
        mpsc::UnboundedReceiver<ServerMsg>,
    ),
    live: Arc<AtomicUsize>,
) -> (
    mpsc::UnboundedSender<ClientMsg>,
    mpsc::UnboundedReceiver<ServerMsg>,
) {
    live.fetch_add(1, Ordering::SeqCst);
    let (out, theirs) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                msg = rx.recv() => {
                    if msg.is_none_or(|m| out.send(m).is_err()) {
                        break;
                    }
                }
                _ = out.closed() => break,
            }
        }
        live.fetch_sub(1, Ordering::SeqCst);
    });
    (tx, theirs)
}

/// Resolves when a node a client started should go: after `idle` with
/// nobody attached and no turn running, or once its binary has been rebuilt
/// and no turn is running.  Clients reconnect and start the new build.
async fn watch(
    node: Arc<Node>,
    live: Arc<AtomicUsize>,
    idle: Option<Duration>,
    rebuilt: Option<(String, PathBuf)>,
) -> &'static str {
    if idle.is_none() && rebuilt.is_none() {
        return std::future::pending().await;
    }
    let tick = idle.map_or(Duration::from_secs(1), |d| {
        (d / 4).min(Duration::from_secs(1))
    });
    let mut quiet = Instant::now();
    let mut changed: Option<String> = None;
    loop {
        tokio::time::sleep(tick).await;
        let busy = node
            .sessions()
            .iter()
            .any(|s| s.state == SessionState::Working);
        if let Some((was, binary)) = &rebuilt
            && !busy
        {
            let now = thumbs_client::stamp(binary).filter(|n| n != was);
            // The same new build twice in a row, so one still being written
            // has finished.
            if now.is_some() && now == changed {
                return "its binary was rebuilt";
            }
            changed = now;
        }
        if busy || live.load(Ordering::SeqCst) > 0 {
            quiet = Instant::now();
        } else if idle.is_some_and(|d| quiet.elapsed() >= d) {
            return "nobody has used it";
        }
    }
}

/// The web UI, the WebSocket and the extension's endpoints, over TCP.
async fn http(
    listener: TcpListener,
    settings: &Settings,
    connect: Connect,
    site: bool,
) -> anyhow::Result<()> {
    let addr = listener.local_addr()?;
    let link = |s: &str| format!("/trace/{s}");
    let dir = settings.trace_dir.clone();
    let trace_index: TraceIndex =
        Arc::new(move || thumbs_trace::render_index_html_with(&dir, &link));
    let dir = settings.trace_dir.clone();
    let trace_page: TracePage =
        Arc::new(move |s| thumbs_trace::render_session_html_with(&dir, s, &link));
    let store = setup::captures(settings);
    let vault = setup::vault(settings);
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
            site: site.then(|| {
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
