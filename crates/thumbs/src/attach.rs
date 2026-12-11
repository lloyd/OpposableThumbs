//! `thumbs attach`: a plain line client for a running node.  Events go to
//! stdout, lines on stdin become `say` (or an urgent `steer` when they start
//! with `!`), and `--say` sends one message and exits when its turn ends.

use std::io::Write;

use anyhow::{Context, bail};
use clap::Args;
use futures_util::{SinkExt, StreamExt};
use thumbs_proto::{ClientMsg, DEFAULT_SESSION, EventKind, ServerMsg, to_line};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_tungstenite::tungstenite::Message;

#[derive(Args, Debug)]
pub struct AttachArgs {
    /// The node's WebSocket endpoint
    #[arg(long, default_value = "ws://127.0.0.1:7878/ws")]
    pub url: String,
    #[arg(long, default_value = DEFAULT_SESSION)]
    pub session: String,
    /// Replay from this sequence number
    #[arg(long, default_value_t = 0)]
    pub from: u64,
    /// Send this once the replay is live, and exit when its turn ends
    #[arg(long)]
    pub say: Option<String>,
    /// Print each node message as its JSON line
    #[arg(long)]
    pub json: bool,
}

pub async fn attach(a: AttachArgs) -> anyhow::Result<()> {
    let (ws, _) = tokio_tungstenite::connect_async(a.url.as_str())
        .await
        .with_context(|| format!("can't reach a node at {}", a.url))?;
    let (mut sink, mut stream) = ws.split();
    let mut hello = vec![ClientMsg::Hello {
        client: "thumbs-attach".into(),
        filter: None,
    }];
    // A script that says something opens its session if need be, so one
    // node can take a fresh session per job.
    if a.say.is_some() {
        hello.push(ClientMsg::Open {
            session: Some(a.session.clone()),
            cwd: None,
            config: None,
            env: None,
        });
    }
    hello.push(ClientMsg::Attach {
        session: a.session.clone(),
        from: a.from,
    });
    for m in hello {
        sink.send(Message::Text(to_line(&m).into())).await?;
    }
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut stdin_open = a.say.is_none();
    let mut said: Option<u64> = None;
    let mut out = std::io::stdout();
    let mut streamed = false;
    loop {
        tokio::select! {
            frame = stream.next() => {
                let text = match frame {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Close(_))) | None => bail!("the node closed the connection"),
                    Some(Err(e)) => bail!("lost the node: {e}"),
                    Some(Ok(_)) => continue,
                };
                let msg: ServerMsg = serde_json::from_str(&text)
                    .with_context(|| format!("the node sent something that isn't a message: {text}"))?;
                if a.json {
                    writeln!(out, "{text}")?;
                } else {
                    show(&mut out, &msg, &mut streamed)?;
                }
                out.flush()?;
                match &msg {
                    ServerMsg::Live { session, seq, .. } if *session == a.session && said.is_none() => {
                        if let Some(text) = &a.say {
                            let say = ClientMsg::Say { session: a.session.clone(), text: text.clone() };
                            sink.send(Message::Text(to_line(&say).into())).await?;
                            said = Some(*seq);
                        }
                    }
                    ServerMsg::Event(e) if matches!(e.kind, EventKind::TurnEnded { .. })
                        && said.is_some_and(|s| e.seq > s) => return Ok(()),
                    ServerMsg::Error { message } if a.say.is_some() => bail!("{message}"),
                    _ => {}
                }
            }
            line = stdin.next_line(), if stdin_open => match line? {
                None => stdin_open = false,
                Some(l) if l.trim().is_empty() => {}
                Some(l) => {
                    let msg = match l.strip_prefix('!') {
                        Some(t) => ClientMsg::Steer { session: a.session.clone(), text: t.trim().into(), urgent: true },
                        None => ClientMsg::Say { session: a.session.clone(), text: l },
                    };
                    sink.send(Message::Text(to_line(&msg).into())).await?;
                }
            },
        }
    }
}

/// `streamed` says the message about to finish was already printed delta by
/// delta, so it isn't printed twice; a replayed message has no deltas.
fn show(out: &mut impl Write, msg: &ServerMsg, streamed: &mut bool) -> std::io::Result<()> {
    match msg {
        ServerMsg::Event(e) => match &e.kind {
            EventKind::TextDelta { text } => {
                *streamed = true;
                write!(out, "{text}")
            }
            EventKind::Message { .. } if std::mem::take(streamed) => writeln!(out),
            k => writeln!(out, "#{} {}", e.seq, thumbs_trace::describe(k)),
        },
        ServerMsg::Live { session, seq, .. } => writeln!(out, "-- {session} is live at #{seq}"),
        ServerMsg::Error { message } => writeln!(out, "error: {message}"),
        _ => Ok(()),
    }
}
