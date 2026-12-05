//! The WebSocket link to a node: one JSON message per text frame.  It says
//! hello, attaches, and on reconnect attaches again from the last event it
//! saw, so the transcript carries on where it left off.  When the node has
//! fewer events than that (it restarted), it starts over from the top.

use crate::app::{CLIENT, NetEvent};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use thumbs_proto::{ClientMsg, Seq, ServerMsg, to_line};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_tungstenite::tungstenite::Message;

const FIRST_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(5);

/// Runs until `out` closes or `tx` has no listener.  Messages on `out` sent
/// while the link is down wait in the channel and go out after the next
/// attach.  Without `reconnect` it gives up after the first connection ends.
pub async fn run(
    url: String,
    session: String,
    reconnect: bool,
    mut out: UnboundedReceiver<ClientMsg>,
    tx: UnboundedSender<NetEvent>,
) {
    let mut link = Link {
        session,
        last: None,
    };
    let mut retry = FIRST_RETRY;
    loop {
        if tx.send(NetEvent::Connecting).is_err() {
            return;
        }
        let why = match tokio_tungstenite::connect_async(url.as_str()).await {
            Ok((ws, _)) => {
                retry = FIRST_RETRY;
                if tx.send(NetEvent::Connected).is_err() {
                    return;
                }
                match link.serve(ws, &mut out, &tx).await {
                    Some(why) => why,
                    None => return,
                }
            }
            Err(e) => e.to_string(),
        };
        if tx.send(NetEvent::Disconnected(why)).is_err() || !reconnect {
            return;
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(MAX_RETRY);
    }
}

struct Link {
    session: String,
    /// The newest traced event seen on `session`.
    last: Option<Seq>,
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

impl Link {
    /// Returns why the connection ended, or `None` when the client is done.
    async fn serve(
        &mut self,
        ws: Ws,
        out: &mut UnboundedReceiver<ClientMsg>,
        tx: &UnboundedSender<NetEvent>,
    ) -> Option<String> {
        let (mut sink, mut stream) = ws.split();
        let hello = ClientMsg::Hello {
            client: CLIENT.into(),
            filter: None,
        };
        if let Err(e) = sink.send(Message::Text(to_line(&hello).into())).await {
            return Some(e.to_string());
        }
        // The welcome lists how far the node's copy of each session goes,
        // which is how a restarted node shows itself.
        loop {
            let msg = match stream.next().await {
                None | Some(Ok(Message::Close(_))) => return Some("closed by node".into()),
                Some(Err(e)) => return Some(e.to_string()),
                Some(Ok(Message::Text(t))) => match serde_json::from_str::<ServerMsg>(&t) {
                    Ok(m) => m,
                    Err(_) => continue,
                },
                Some(Ok(_)) => continue,
            };
            let welcome = matches!(msg, ServerMsg::Welcome { .. });
            if let ServerMsg::Welcome { sessions, .. } = &msg
                && let Some(last) = self.last
                && sessions
                    .iter()
                    .find(|s| s.id == self.session)
                    .is_none_or(|s| s.last_seq < last)
            {
                self.last = None;
                if tx.send(NetEvent::Reset).is_err() {
                    return None;
                }
            }
            if tx.send(NetEvent::Msg(msg)).is_err() {
                return None;
            }
            if welcome {
                break;
            }
        }
        let attach = ClientMsg::Attach {
            session: self.session.clone(),
            from: self.last.map_or(0, |s| s + 1),
        };
        if let Err(e) = sink.send(Message::Text(to_line(&attach).into())).await {
            return Some(e.to_string());
        }
        loop {
            tokio::select! {
                msg = out.recv() => {
                    let Some(msg) = msg else {
                        let _ = sink.close().await;
                        return None;
                    };
                    if let ClientMsg::Attach { session, from } = &msg {
                        self.session = session.clone();
                        self.last = from.checked_sub(1);
                    }
                    if let Err(e) = sink.send(Message::Text(to_line(&msg).into())).await {
                        return Some(e.to_string());
                    }
                }
                frame = stream.next() => {
                    let msg = match frame {
                        None | Some(Ok(Message::Close(_))) => return Some("closed by node".into()),
                        Some(Err(e)) => return Some(e.to_string()),
                        Some(Ok(Message::Text(t))) => serde_json::from_str::<ServerMsg>(&t)
                            .unwrap_or_else(|e| ServerMsg::Error { message: format!("unreadable message from node: {e}") }),
                        Some(Ok(_)) => continue,
                    };
                    if let ServerMsg::Event(e) = &msg
                        && e.session == self.session
                        && e.kind.traced()
                    {
                        self.last = Some(self.last.map_or(e.seq, |l| l.max(e.seq)));
                    }
                    if tx.send(NetEvent::Msg(msg)).is_err() {
                        return None;
                    }
                }
            }
        }
    }
}
