//! A terminal client for an opposablethumbs node, after Claude Code: a
//! session in the terminal's own scrollback, the prompt under it, and
//! `-p` for one job and out.  It speaks `thumbs-proto` over WebSocket, and
//! reaches the node through `thumbs-client` (README rule 3).

pub mod app;
pub mod clock;
pub mod md;
pub mod net;
pub mod oneoff;
mod tty;
pub mod ui;

use std::collections::BTreeMap;
use std::io::{Write, stdout};
use std::time::Duration;

use anyhow::bail;
use app::{Action, App, NetEvent, transcript_text};
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyEventKind,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{cursor, execute, terminal};
use futures_util::StreamExt;
use ratatui::buffer::Buffer;
use ratatui::{Terminal, TerminalOptions, Viewport};
use serde_json::Value;
use thumbs_proto::{ClientMsg, ServerMsg, SessionState};
use tokio::sync::mpsc::unbounded_channel;

pub const DEFAULT_URL: &str = thumbs_client::LOCAL;

/// Connects once, replays `session` and returns its transcript as plain
/// text, with tool output, once the node says the replay is live.
pub async fn print(url: &str, session: &str) -> anyhow::Result<String> {
    let (out_tx, out_rx) = unbounded_channel();
    let (tx, mut rx) = unbounded_channel();
    tokio::spawn(net::run(
        url.into(),
        None,
        session.into(),
        false,
        out_rx,
        tx,
    ));
    let mut app = App::new(session);
    app.expanded = true;
    while let Some(ev) = rx.recv().await {
        match &ev {
            NetEvent::Disconnected(why) => bail!("lost {url} before the replay finished: {why}"),
            // Before live, an error is the attach being refused, and no
            // replay is coming.
            NetEvent::Msg(ServerMsg::Error { message }) => bail!("{url}: {message}"),
            _ => {}
        }
        app.net(ev);
        if app.live {
            drop(out_tx);
            return Ok(transcript_text(&app));
        }
    }
    bail!("lost {url} before the replay finished")
}

/// Where and how a session starts.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// A `ws://` URL, or [`thumbs_client::LOCAL`] for this machine's node.
    pub url: String,
    pub cwd: String,
    /// The environment the session's commands run in.
    pub env: Option<BTreeMap<String, String>>,
    /// Session config, such as `{"model": {"pick": "opus"}}`.
    pub config: Option<Value>,
    /// A session to pick back up, or a new one when `None`.
    pub session: Option<String>,
    /// The first thing to say.
    pub prompt: Option<String>,
    /// A slash command to run first, such as `/resume`.
    pub command: Option<String>,
}

impl Options {
    pub fn open(&self) -> ClientMsg {
        ClientMsg::Open {
            session: self.session.clone(),
            cwd: Some(self.cwd.clone()),
            config: self.config.clone(),
            env: self.env.clone(),
        }
    }
}

type Term = Terminal<tty::Tty>;

/// An inline viewport `height` tall, from the cursor, in a terminal of
/// `size`.  The terminal is asked for either only when they aren't given.
fn inline(
    height: u16,
    at: Option<ratatui::layout::Position>,
    size: Option<ratatui::layout::Size>,
) -> std::io::Result<Term> {
    Terminal::with_options(
        tty::Tty::new(at, size)?,
        TerminalOptions {
            viewport: Viewport::Inline(height),
        },
    )
}

/// The live area at a new height.  Ratatui can't resize an inline viewport,
/// so this clears it and makes another where it started.
fn reshape(term: &mut Term, height: u16) -> std::io::Result<()> {
    let top = term.get_frame().area().top();
    execute!(
        stdout(),
        cursor::MoveTo(0, top),
        terminal::Clear(terminal::ClearType::FromCursorDown)
    )?;
    let size = term.size()?;
    *term = inline(
        height,
        Some(ratatui::layout::Position::new(0, top)),
        Some(size),
    )?;
    Ok(())
}

/// Moves what can't change any more into the scrollback, in order: whole
/// entries, runs of tools that are over, and the paragraphs of a message
/// still streaming that have settled.
fn flush(term: &mut Term, app: &mut App) -> std::io::Result<()> {
    let (end, text) = ui::flushable(app);
    if end == app.printed && text <= app.printed_text {
        return Ok(());
    }
    let width = term.size()?.width;
    let buf = ui::history(app, end, text, width);
    let screen = term.size()?.height;
    let live = term.get_frame().area().height;
    let step = screen.saturating_sub(live).max(1);
    let mut row = 0;
    while row < buf.area.height {
        let n = step.min(buf.area.height - row);
        term.insert_before(n, |dest: &mut Buffer| {
            for y in 0..n {
                for x in 0..width.min(dest.area.width) {
                    if let (Some(to), Some(from)) = (dest.cell_mut((x, y)), buf.cell((x, row + y)))
                    {
                        *to = from.clone();
                    }
                }
            }
        })?;
        row += n;
    }
    app.printed = end;
    app.printed_text = text;
    Ok(())
}

/// The window's title: the session's goal in a few words, as Claude Code
/// names its window after the work.
fn window_title(app: &App) -> String {
    let words: Vec<&str> = app.goal.split_whitespace().take(3).collect();
    if words.is_empty() {
        "thumbs".into()
    } else {
        words.join(" ")
    }
}

/// The terminal's size, asked every half second on a thread of its own:
/// resize events can be missed, and an ask can take long enough to hold up
/// a key if the loop made it.
fn sizes() -> tokio::sync::mpsc::UnboundedReceiver<(u16, u16)> {
    let (tx, rx) = unbounded_channel();
    std::thread::spawn(move || {
        let mut last = None;
        while !tx.is_closed() {
            if let Ok(size) = terminal::size()
                && last != Some(size)
            {
                last = Some(size);
                if tx.send(size).is_err() {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    rx
}

/// The interactive client, until the person exits.
pub async fn interactive(o: Options) -> anyhow::Result<()> {
    let (out_tx, out_rx) = unbounded_channel();
    let (net_tx, mut net_rx) = unbounded_channel();
    tokio::spawn(net::run(
        o.url.clone(),
        Some(o.open()),
        String::new(),
        true,
        out_rx,
        net_tx,
    ));
    let mut app = App::new("");
    app.cwd = o.cwd.clone();
    app.env = o.env.clone();
    app.config = o.config.clone();
    app.pending = o.prompt.clone();
    // The accounts say which model answers, and again once the providers
    // have listed theirs.
    let _ = out_tx.send(ClientMsg::Account(thumbs_proto::AccountAsk::Status));
    if let Some(c) = &o.command {
        for action in app.command(c) {
            if let Action::Send(msg) = action {
                let _ = out_tx.send(msg);
            }
        }
    }
    terminal::enable_raw_mode()?;
    // Keep the window's title to give back on the way out (xterm's title stack).
    print!("\x1b[22;0t");
    execute!(stdout(), EnableBracketedPaste)?;
    let width = terminal::size()?.0;
    let mut height = ui::live_height(&app, width);
    let mut term = inline(height, None, None)?;
    // Ask for the Kitty keyboard protocol so Shift+Enter reaches us distinct
    // from Enter in terminals that support it.
    let enhanced = terminal::supports_keyboard_enhancement().unwrap_or(false);
    if enhanced {
        let _ = execute!(
            stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    let result = run_loop(&mut term, &mut app, &mut height, &out_tx, &mut net_rx).await;
    // Leave the transcript, and the cursor under it.
    let _ = reshape(&mut term, 1);
    if enhanced {
        let _ = execute!(stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = execute!(stdout(), DisableBracketedPaste);
    let _ = terminal::disable_raw_mode();
    print!("\x1b[23;0t");
    let _ = stdout().flush();
    result
}

async fn run_loop(
    term: &mut Term,
    app: &mut App,
    height: &mut u16,
    out: &tokio::sync::mpsc::UnboundedSender<ClientMsg>,
    net_rx: &mut tokio::sync::mpsc::UnboundedReceiver<NetEvent>,
) -> anyhow::Result<()> {
    let mut keys = EventStream::new();
    let mut resized = sizes();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let mut titled = String::new();
    loop {
        flush(term, app)?;
        let t = window_title(app);
        if t != titled {
            execute!(stdout(), terminal::SetTitle(&t))?;
            titled = t;
        }
        if let Some(text) = app.ready_prompt() {
            let session = app.session.clone();
            let _ = out.send(ClientMsg::Say { session, text });
        }
        let size = term.size()?;
        let want = ui::live_height(app, size.width)
            .min(size.height.saturating_sub(1))
            .max(1);
        if want != *height {
            reshape(term, want)?;
            *height = want;
        }
        term.draw(|f| ui::render(app, f))?;
        tokio::select! {
            _ = tick.tick(), if app.state == SessionState::Working || app.quit_armed.is_some() => {
                if app.quit_armed.is_some_and(|t| t.elapsed() > Duration::from_secs(2)) {
                    app.quit_armed = None;
                }
            }
            Some((w, h)) = resized.recv() => {
                if term.size()? != ratatui::layout::Size::new(w, h) {
                    term.backend_mut().resized(w, h);
                    term.autoresize()?;
                }
            }
            ev = net_rx.recv() => {
                let Some(ev) = ev else { return Ok(()) };
                app.net(ev);
                // Replays arrive in bursts; draw once per burst, not per event.
                while let Ok(ev) = net_rx.try_recv() {
                    app.net(ev);
                }
            }
            input = keys.next() => match input {
                Some(Ok(Event::Key(k))) if k.kind != KeyEventKind::Release => {
                    for action in app.key(k) {
                        match action {
                            Action::Send(msg) => {
                                let _ = out.send(msg);
                            }
                            Action::Quit => return Ok(()),
                        }
                    }
                }
                Some(Ok(Event::Paste(text))) => app.paste(&text),
                Some(Ok(Event::Resize(w, h))) => {
                    term.backend_mut().resized(w, h);
                    term.autoresize()?;
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.into()),
                None => return Ok(()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{canned, ev};
    use futures_util::{SinkExt, StreamExt};
    use std::time::Duration;
    use thumbs_proto::{ClientMsg, EventKind, to_line};
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::{WebSocketStream, accept_async};

    type Peer = WebSocketStream<tokio::net::TcpStream>;

    async fn listen() -> (TcpListener, String) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws", l.local_addr().unwrap());
        (l, url)
    }

    async fn accept(l: &TcpListener) -> Peer {
        accept_async(l.accept().await.unwrap().0).await.unwrap()
    }

    async fn recv(ws: &mut Peer) -> ClientMsg {
        loop {
            match timeout(Duration::from_secs(5), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            {
                Message::Text(t) => return serde_json::from_str(&t).unwrap(),
                _ => continue,
            }
        }
    }

    async fn send(ws: &mut Peer, msgs: impl IntoIterator<Item = ServerMsg>) {
        for m in msgs {
            ws.send(Message::Text(to_line(&m).into())).await.unwrap();
        }
    }

    async fn until_live(rx: &mut tokio::sync::mpsc::UnboundedReceiver<NetEvent>, app: &mut App) {
        while !app.live {
            app.net(
                timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
    }

    #[tokio::test]
    async fn client_greets_attaches_says_and_resumes_after_a_drop() {
        let (l, url) = listen().await;
        let (out_tx, out_rx) = unbounded_channel();
        let (tx, mut rx) = unbounded_channel();
        tokio::spawn(net::run(url, None, "main".into(), true, out_rx, tx));

        let mut ws = accept(&l).await;
        assert_eq!(
            recv(&mut ws).await,
            ClientMsg::Hello {
                client: "tui".into(),
                filter: None
            }
        );
        let mut replay = canned();
        let welcome = replay.remove(0);
        send(&mut ws, [welcome]).await;
        assert_eq!(
            recv(&mut ws).await,
            ClientMsg::Attach {
                session: "main".into(),
                from: 0
            }
        );
        send(&mut ws, replay).await;

        let mut app = App::new("main");
        until_live(&mut rx, &mut app).await;
        assert_eq!(app.entries.len(), 4, "the turn's stats aren't an entry");
        assert_eq!(app.conn, app::Conn::Connected);

        let say = ClientMsg::Say {
            session: "main".into(),
            text: "and lint it".into(),
        };
        out_tx.send(say.clone()).unwrap();
        assert_eq!(recv(&mut ws).await, say);

        drop(ws);
        loop {
            let ev = timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let lost = matches!(ev, NetEvent::Disconnected(_));
            app.net(ev);
            if lost {
                break;
            }
        }
        assert!(!app.live);
        let mut ws = accept(&l).await;
        assert_eq!(
            recv(&mut ws).await,
            ClientMsg::Hello {
                client: "tui".into(),
                filter: None
            }
        );
        send(&mut ws, [welcome_at(9)]).await;
        assert_eq!(
            recv(&mut ws).await,
            ClientMsg::Attach {
                session: "main".into(),
                from: 10
            }
        );
        send(
            &mut ws,
            [
                ev(
                    9,
                    EventKind::TurnEnded {
                        reason: "done".into(),
                        ms: 1,
                        steps: 1,
                        tokens_in: 1,
                        tokens_out: 1,
                        cached: 0,
                    },
                ),
                ev(
                    10,
                    EventKind::InboxReceived {
                        from: "client:mac".into(),
                        text: "hello from the mac".into(),
                        urgent: false,
                    },
                ),
                ServerMsg::Live {
                    session: "main".into(),
                    seq: 10,
                    open: Vec::new(),
                },
            ],
        )
        .await;
        until_live(&mut rx, &mut app).await;
        assert_eq!(
            app.entries.len(),
            5,
            "the replayed seq 9 is dropped, seq 10 lands"
        );
        assert!(transcript_text(&app).contains("> hello from the mac"));

        // A node that comes back with fewer events restarted.  What it
        // replays is already in the scrollback, so nothing is added twice.
        drop(ws);
        while app.live {
            app.net(
                timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        let mut ws = accept(&l).await;
        recv(&mut ws).await;
        send(&mut ws, [welcome_at(1)]).await;
        assert_eq!(
            recv(&mut ws).await,
            ClientMsg::Attach {
                session: "main".into(),
                from: 0
            }
        );
        send(
            &mut ws,
            [
                ev(1, EventKind::TurnStarted {}),
                ServerMsg::Live {
                    session: "main".into(),
                    seq: 1,
                    open: Vec::new(),
                },
            ],
        )
        .await;
        until_live(&mut rx, &mut app).await;
        assert_eq!(app.entries.len(), 5, "{:?}", app.entries);
        assert_eq!(app.printed, 5);
        assert_eq!(app.state, thumbs_proto::SessionState::Working);
    }

    fn welcome_at(last_seq: u64) -> ServerMsg {
        let mut info = crate::app::tests::info("main", thumbs_proto::SessionState::Idle);
        info.last_seq = last_seq;
        ServerMsg::Welcome {
            protocol: thumbs_proto::PROTOCOL,
            node: "n".into(),
            version: "0".into(),
            sessions: vec![info],
        }
    }

    #[tokio::test]
    async fn print_replays_and_returns_the_transcript() {
        let (l, url) = listen().await;
        let server = tokio::spawn(async move {
            let mut ws = accept(&l).await;
            recv(&mut ws).await;
            send(&mut ws, canned()).await;
            recv(&mut ws).await;
            // Hold the socket open: print must stop at live, not at close.
            let _ = ws.next().await;
        });
        let text = print(&url, "main").await.unwrap();
        assert!(
            text.contains("⏺ bash(cargo test)\n  ⎿  test result: ok. 3 passed"),
            "{text}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn print_fails_when_the_node_refuses_the_attach() {
        let (l, url) = listen().await;
        tokio::spawn(async move {
            let mut ws = accept(&l).await;
            recv(&mut ws).await;
            send(&mut ws, [welcome_at(0)]).await;
            recv(&mut ws).await;
            send(
                &mut ws,
                [ServerMsg::Error {
                    message: "no session nope".into(),
                }],
            )
            .await;
            let _ = ws.next().await;
        });
        let err = print(&url, "nope").await.unwrap_err().to_string();
        assert!(err.contains("no session nope"), "{err}");
    }

    #[tokio::test]
    async fn print_fails_when_no_node_listens() {
        let (l, url) = listen().await;
        drop(l);
        assert!(print(&url, "main").await.is_err());
    }
}
