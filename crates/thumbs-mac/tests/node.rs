//! The app against a real `thumbs` node, over its WebSocket.  The node's
//! model points nowhere, so a turn costs nothing and ends in an error the
//! window shows.  Needs the node binary: `THUMBS_BIN=target/release/thumbs`.

use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use eframe::egui::{self, Key, accesskit::Role};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use thumbs_mac::app::App;
use thumbs_mac::conn::Conn;
use thumbs_mac::state::Item;

struct Node(Child);

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Steps the window until `done` holds, or fails after a while.
fn until(h: &mut Harness<'_, App>, what: &str, done: impl Fn(&App) -> bool) {
    let start = Instant::now();
    while !done(h.state()) {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "timed out waiting for {what}: {:#?}",
            h.state().chat().items
        );
        std::thread::sleep(Duration::from_millis(50));
        h.step();
    }
}

#[test]
fn the_window_opens_a_real_node_session_and_shows_its_turn() {
    let Some(bin) = std::env::var_os("THUMBS_BIN") else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("thumbs-mac-node-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        "[model]\nkind = \"openai\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"nowhere\"\n",
    )
    .unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let _node = Node(
        Command::new(bin)
            .arg("--config")
            .arg(&config)
            .arg("--trace-dir")
            .arg(dir.join("traces"))
            .args(["node", "--listen", &addr])
            .env("HOME", &dir)
            .env("THUMBS_VAULT", dir.join("vault.json"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let start = Instant::now();
    while TcpStream::connect(&addr).is_err() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the node never listened"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let conn = Conn::spawn(format!("ws://{addr}/ws"), "main".into(), || {});
    let app = App::with_conn(conn, format!("ws://{addr}/ws"), "main".into());
    let mut h = Harness::builder()
        .with_size(egui::vec2(760.0, 700.0))
        .build_ui_state(|ui, app: &mut App| app.draw(ui), app);
    until(&mut h, "the replay", |a| a.is_live() && a.chat().connected);
    assert_eq!(h.state().chat().model, "nowhere");

    h.get_by_role(Role::MultilineTextInput).focus();
    h.step();
    h.get_by_role(Role::MultilineTextInput)
        .type_text("hello node");
    h.step();
    h.key_press(Key::Enter);
    h.step();
    until(&mut h, "the user's words", |a| {
        a.chat()
            .items
            .iter()
            .any(|i| matches!(i, Item::User { text, .. } if text == "hello node"))
    });
    until(&mut h, "the turn to fail and end", |a| {
        let c = a.chat();
        !c.working && c.items.iter().any(|i| matches!(i, Item::Error { .. }))
    });
    let _ = std::fs::remove_dir_all(&dir);
}
