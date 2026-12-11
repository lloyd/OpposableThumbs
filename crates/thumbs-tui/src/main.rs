use crossterm::event::{Event, EventStream, KeyEventKind};
use futures_util::StreamExt;
use ratatui::DefaultTerminal;
use thumbs_proto::{DEFAULT_SESSION, SessionState};
use thumbs_tui::app::{Action, App};
use thumbs_tui::{DEFAULT_URL, net, ui};
use tokio::sync::mpsc::unbounded_channel;

const USAGE: &str = "usage: thumbs-tui [--url ws://host:port/ws] [--session main] [--print]

  --url      a node's WebSocket endpoint [default: this machine's node, started if need be]
  --session  the session to attach to
  --print    replay the session as plain text and exit

keys: Enter say (or steer while working), Ctrl-U urgent steer, Esc cancel turn,
      Ctrl-S sessions, Ctrl-O tool previews, PgUp/PgDn/End scroll, Ctrl-Q quit";

struct Args {
    url: String,
    session: String,
    print: bool,
}

fn parse(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args {
        url: DEFAULT_URL.into(),
        session: DEFAULT_SESSION.into(),
        print: false,
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--url" => a.url = it.next().ok_or("--url needs a value")?,
            "--session" => a.session = it.next().ok_or("--session needs a value")?,
            "--print" => a.print = true,
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = match parse(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(why) => {
            if !why.is_empty() {
                eprintln!("{why}\n");
            }
            eprintln!("{USAGE}");
            std::process::exit(if why.is_empty() { 0 } else { 2 });
        }
    };
    if args.print {
        print!("{}", thumbs_tui::print(&args.url, &args.session).await?);
        return Ok(());
    }
    let mut term = ratatui::init();
    let res = interactive(&mut term, args).await;
    ratatui::restore();
    res
}

async fn interactive(term: &mut DefaultTerminal, args: Args) -> anyhow::Result<()> {
    let (out_tx, out_rx) = unbounded_channel();
    let (net_tx, mut net_rx) = unbounded_channel();
    tokio::spawn(net::run(
        args.url,
        args.session.clone(),
        true,
        out_rx,
        net_tx,
    ));
    let mut app = App::new(args.session);
    app.offset = thumbs_tui::clock::local_offset();
    let mut keys = EventStream::new();
    let mut spin = tokio::time::interval(std::time::Duration::from_millis(100));
    loop {
        term.draw(|f| ui::render(&app, f))?;
        tokio::select! {
            _ = spin.tick(), if app.state == SessionState::Working => app.tick += 1,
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
                                let _ = out_tx.send(msg);
                            }
                            Action::Quit => return Ok(()),
                        }
                    }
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

    fn args(s: &str) -> Result<Args, String> {
        parse(s.split_whitespace().map(String::from))
    }

    #[test]
    fn flags_override_defaults() {
        let a = args("").unwrap();
        assert_eq!(
            (a.url.as_str(), a.session.as_str(), a.print),
            (DEFAULT_URL, "main", false)
        );
        let a = args("--url ws://h:1/ws --session s2 --print").unwrap();
        assert_eq!(
            (a.url.as_str(), a.session.as_str(), a.print),
            ("ws://h:1/ws", "s2", true)
        );
        assert!(args("--session").is_err());
        assert!(args("--bogus").is_err());
    }
}
