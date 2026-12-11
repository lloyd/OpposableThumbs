//! The WebSocket link to the node, on a thread of its own so the window never
//! waits on the network.  It reconnects forever and reattaches from 0 each
//! time, so a node restart looks like a fresh replay.  The node on this Mac
//! is reached over its Unix socket, and started first when it isn't running,
//! on every reconnect, since a node exits when it has been rebuilt.

use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use thumbs_proto::{ClientMsg, ServerMsg, to_line};
use tungstenite::{Message, WebSocket};

/// What the thread tells the window.  Each lives only until the window
/// reads it, so its size doesn't matter.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Incoming {
    /// A new connection is up and about to replay `session` from the start.
    Connected {
        session: String,
    },
    Disconnected {
        reason: String,
    },
    Msg(ServerMsg),
    /// How long the node took to answer, in milliseconds.
    Answered {
        ms: u64,
    },
}

/// What the window tells the thread, again only until it's read.
#[derive(Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Command {
    Send(ClientMsg),
    /// Leave the current session and replay another one from the start.
    Switch(String),
}

pub struct Conn {
    commands: Sender<Command>,
    pub incoming: Receiver<Incoming>,
}

/// How long a read waits before the thread checks for something to send.
const POLL: Duration = Duration::from_millis(30);
const SESSIONS_EVERY: Duration = Duration::from_secs(3);
const MAX_BACKOFF: Duration = Duration::from_secs(3);

/// A node elsewhere, over TCP, or this Mac's, over its socket.
pub enum Stream {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(buf),
            Stream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(buf),
            Stream::Unix(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.flush(),
            Stream::Unix(s) => s.flush(),
        }
    }
}

type Ws = WebSocket<Stream>;

/// `host:port` from a `ws://host:port/path` URL.
fn host_port(url: &str) -> Option<&str> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split('/').next().filter(|hp| !hp.is_empty())
}

/// Connects and says the WebSocket handshake.  `launch` is how to start this
/// Mac's node, worked out on the first connect that needs it.
fn connect(url: &str, launch: &mut Option<thumbs_client::Launch>) -> Result<Ws, String> {
    let (stream, url) = if url == thumbs_client::LOCAL {
        let launch = launch.get_or_insert_with(|| {
            let path = thumbs_client::login_path().or_else(|| std::env::var_os("PATH"));
            let exe = std::env::current_exe().ok();
            thumbs_client::Launch {
                binary: thumbs_client::find_thumbs(exe.as_deref(), path.as_ref()),
                path,
                ..thumbs_client::Launch::default()
            }
        });
        let (s, _) = thumbs_client::open(&thumbs_client::Home::user(), launch)?;
        (Stream::Unix(s), "ws://localhost/ws")
    } else {
        let hp = host_port(url).ok_or_else(|| format!("can't read a host and port from {url}"))?;
        let s = TcpStream::connect(hp).map_err(|e| e.to_string())?;
        let _ = s.set_nodelay(true);
        (Stream::Tcp(s), url)
    };
    tungstenite::client(url, stream)
        .map(|(ws, _)| ws)
        .map_err(|e| e.to_string())
}

impl Conn {
    /// Starts the thread.  `wake` runs after every message so the window
    /// repaints in lock step with the node instead of on its next frame.
    pub fn spawn(url: String, session: String, wake: impl Fn() + Send + 'static) -> Conn {
        let (commands, command_rx) = mpsc::channel();
        let (incoming_tx, incoming) = mpsc::channel();
        thread::Builder::new()
            .name("thumbs-ws".into())
            .spawn(move || run(&url, session, &command_rx, &incoming_tx, &wake))
            .expect("spawning a thread only fails when the process is out of resources");
        Conn { commands, incoming }
    }

    /// A link over channels the caller drives instead of a socket.
    pub fn from_channels(commands: Sender<Command>, incoming: Receiver<Incoming>) -> Conn {
        Conn { commands, incoming }
    }

    pub fn send(&self, msg: ClientMsg) {
        let _ = self.commands.send(Command::Send(msg));
    }

    pub fn switch(&self, session: String) {
        let _ = self.commands.send(Command::Switch(session));
    }
}

fn run(
    url: &str,
    mut session: String,
    commands: &Receiver<Command>,
    out: &Sender<Incoming>,
    wake: &dyn Fn(),
) {
    let mut backoff = Duration::from_millis(250);
    let mut launch = None;
    loop {
        let reason = match connect(url, &mut launch) {
            Ok(ws) => {
                backoff = Duration::from_millis(250);
                match serve(ws, &mut session, commands, out, wake) {
                    Ok(()) => return,
                    Err(e) => e,
                }
            }
            Err(e) => e,
        };
        if out.send(Incoming::Disconnected { reason }).is_err() {
            return;
        }
        wake();
        let until = Instant::now() + backoff;
        while Instant::now() < until {
            // Session switches made while offline still count when the link comes back.
            match commands.try_recv() {
                Ok(Command::Switch(s)) => session = s,
                Ok(Command::Send(_)) | Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return,
            }
            thread::sleep(POLL);
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Runs one connection.  `Ok` means the window has gone away, `Err` says why the link dropped.
fn serve(
    mut ws: Ws,
    session: &mut String,
    commands: &Receiver<Command>,
    out: &Sender<Incoming>,
    wake: &dyn Fn(),
) -> Result<(), String> {
    match ws.get_ref() {
        Stream::Tcp(s) => s.set_read_timeout(Some(POLL)),
        Stream::Unix(s) => s.set_read_timeout(Some(POLL)),
    }
    .map_err(|e| e.to_string())?;
    if out
        .send(Incoming::Connected {
            session: session.clone(),
        })
        .is_err()
    {
        return Ok(());
    }
    wake();
    send(
        &mut ws,
        &ClientMsg::Hello {
            client: "thumbs-mac".into(),
            filter: None,
        },
    )?;
    // Opened first, as the assistant, so it is one whoever started the
    // node; a session that's open or has a trace comes back as it was.
    send(
        &mut ws,
        &ClientMsg::Open {
            session: Some(session.clone()),
            cwd: None,
            config: Some(serde_json::json!({"system_prompt": "assistant"})),
            env: None,
        },
    )?;
    send(
        &mut ws,
        &ClientMsg::Attach {
            session: session.clone(),
            from: 0,
        },
    )?;
    send(&mut ws, &ClientMsg::Sessions)?;
    let mut asked_sessions = Instant::now();
    // When the question still waiting on an answer went out.  The first one
    // waits behind a replay, so it doesn't time the link.
    let mut asked: Option<Instant> = None;
    loop {
        match ws.read() {
            Ok(Message::Text(text)) => match parse(text.as_str()) {
                Ok(msg) => {
                    if matches!(msg, ServerMsg::Sessions { .. })
                        && let Some(at) = asked.take()
                    {
                        let ms = at.elapsed().as_millis() as u64;
                        let _ = out.send(Incoming::Answered { ms });
                    }
                    if out.send(Incoming::Msg(msg)).is_err() {
                        return Ok(());
                    }
                    wake();
                }
                Err(e) => eprintln!("thumbs-mac: ignoring a frame the protocol doesn't know: {e}"),
            },
            Ok(Message::Close(_)) => return Err("the node closed the connection".into()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Err(e.to_string()),
        }
        loop {
            match commands.try_recv() {
                Ok(Command::Send(msg)) => send(&mut ws, &msg)?,
                Ok(Command::Switch(next)) => {
                    send(
                        &mut ws,
                        &ClientMsg::Detach {
                            session: session.clone(),
                        },
                    )?;
                    *session = next;
                    send(
                        &mut ws,
                        &ClientMsg::Attach {
                            session: session.clone(),
                            from: 0,
                        },
                    )?;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    let _ = ws.close(None);
                    return Ok(());
                }
            }
        }
        // The protocol has no session-list push, so the picker asks now and then.
        if asked_sessions.elapsed() >= SESSIONS_EVERY {
            send(&mut ws, &ClientMsg::Sessions)?;
            asked_sessions = Instant::now();
            asked = Some(asked_sessions);
        }
    }
}

/// Goes through `Value` because `session.opened` carries a `parent` beside the
/// event's own, and a typed parse rejects the duplicate key where `Value` keeps one.
fn parse(text: &str) -> serde_json::Result<ServerMsg> {
    serde_json::from_value(serde_json::from_str(text)?)
}

fn send(ws: &mut Ws, msg: &ClientMsg) -> Result<(), String> {
    ws.send(Message::text(to_line(msg)))
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use thumbs_proto::{Event, EventKind};

    fn recv(ws: &mut WebSocket<TcpStream>) -> ClientMsg {
        loop {
            if let Message::Text(t) = ws.read().unwrap() {
                return serde_json::from_str(t.as_str()).unwrap();
            }
        }
    }

    #[test]
    fn session_opened_parses_despite_its_two_parent_keys() {
        let line = r#"{"type":"event","seq":1,"parent":null,"s":"main","at":"","kind":"session.opened","cwd":"/","model":"m","prompt_hash":"p","tools_hash":"t","config":{},"parent":null}"#;
        let ServerMsg::Event(e) = parse(line).unwrap() else {
            panic!("expected an event")
        };
        assert!(matches!(e.kind, EventKind::SessionOpened { .. }));
    }

    #[test]
    fn says_hello_attaches_forwards_events_and_reattaches_after_a_drop() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let conn = Conn::spawn(url, "main".into(), || {});

        let mut ws = tungstenite::accept(listener.accept().unwrap().0).unwrap();
        assert!(matches!(recv(&mut ws), ClientMsg::Hello { .. }));
        assert!(matches!(
            recv(&mut ws),
            ClientMsg::Open { session: Some(s), config: Some(c), .. }
                if s == "main" && c["system_prompt"] == "assistant"
        ));
        assert_eq!(
            recv(&mut ws),
            ClientMsg::Attach {
                session: "main".into(),
                from: 0
            }
        );
        assert_eq!(recv(&mut ws), ClientMsg::Sessions);
        let event = ServerMsg::Event(Event {
            seq: 1,
            parent: None,
            session: "main".into(),
            at: String::new(),
            kind: EventKind::TurnStarted {},
        });
        ws.send(Message::text(to_line(&event))).unwrap();

        let next = || conn.incoming.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(next(), Incoming::Connected { .. }));
        match next() {
            Incoming::Msg(m) => assert_eq!(m, event),
            other => panic!("expected the event, got {other:?}"),
        }

        conn.send(ClientMsg::Say {
            session: "main".into(),
            text: "hi".into(),
        });
        assert_eq!(
            recv(&mut ws),
            ClientMsg::Say {
                session: "main".into(),
                text: "hi".into()
            }
        );
        conn.switch("zeta".into());
        assert_eq!(
            recv(&mut ws),
            ClientMsg::Detach {
                session: "main".into()
            }
        );
        assert_eq!(
            recv(&mut ws),
            ClientMsg::Attach {
                session: "zeta".into(),
                from: 0
            }
        );

        drop(ws);
        assert!(matches!(next(), Incoming::Disconnected { .. }));
        let mut ws = tungstenite::accept(listener.accept().unwrap().0).unwrap();
        assert!(matches!(recv(&mut ws), ClientMsg::Hello { .. }));
        assert!(matches!(recv(&mut ws), ClientMsg::Open { .. }));
        assert_eq!(
            recv(&mut ws),
            ClientMsg::Attach {
                session: "zeta".into(),
                from: 0
            }
        );
        assert!(matches!(next(), Incoming::Connected { session } if session == "zeta"));
    }
}
