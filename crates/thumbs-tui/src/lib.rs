//! A terminal client for an opposablethumbs node.  It speaks `thumbs-proto`
//! over WebSocket, and reaches the node through `thumbs-client` (README
//! rule 3).

pub mod app;
pub mod clock;
pub mod md;
pub mod net;
pub mod ui;

use anyhow::bail;
use app::{App, NetEvent, transcript_text};
use thumbs_proto::ServerMsg;
use tokio::sync::mpsc::unbounded_channel;

pub const DEFAULT_URL: &str = thumbs_client::LOCAL;

/// Connects once, replays `session` and returns its transcript as plain
/// text, with tool previews, once the node says the replay is live.
pub async fn print(url: &str, session: &str) -> anyhow::Result<String> {
    let (out_tx, out_rx) = unbounded_channel();
    let (tx, mut rx) = unbounded_channel();
    tokio::spawn(net::run(url.into(), session.into(), false, out_rx, tx));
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
        tokio::spawn(net::run(url, "main".into(), true, out_rx, tx));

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
        assert_eq!(app.entries.len(), 5);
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
            6,
            "the replayed seq 9 is dropped, seq 10 lands"
        );
        assert!(transcript_text(&app).contains("✉ client:mac: hello from the mac"));

        // A node that comes back with fewer events restarted: start over.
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
        assert!(app.entries.is_empty(), "{:?}", app.entries);
        assert_eq!(app.state, thumbs_proto::SessionState::Working);
    }

    fn welcome_at(last_seq: u64) -> ServerMsg {
        let mut info = crate::app::tests::info("main", thumbs_proto::SessionState::Idle);
        info.last_seq = last_seq;
        ServerMsg::Welcome {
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
            text.contains("▸ bash  cargo test  ok 1.2s\n    test result: ok. 3 passed"),
            "{text}"
        );
        assert!(text.contains("── done · 2 steps"));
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
