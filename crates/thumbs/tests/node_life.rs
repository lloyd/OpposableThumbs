//! The node's life with no one minding it: clients start it, two at once
//! get one node, and it goes away when nobody needs it or its binary is
//! rebuilt.  Runs the real binary in a short scratch home, since a Unix
//! socket path has to fit in about 100 bytes.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use thumbs_client::{Home, Launch, Reached, Record};
use thumbs_proto::{ClientMsg, ServerMsg, to_line};
use tokio_tungstenite::tungstenite::{self, Message};

const BIN: &str = env!("CARGO_BIN_EXE_thumbs");

struct Scratch {
    root: PathBuf,
}

impl Scratch {
    fn new(name: &str, idle_exit: u64) -> Scratch {
        let root = PathBuf::from(format!("/tmp/tn-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("config.toml"),
            format!(
                "idle_exit = {idle_exit}\n[model]\nkind = \"openai\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"fake\"\n"
            ),
        )
        .unwrap();
        Scratch { root }
    }

    fn home(&self) -> Home {
        Home::at(self.root.join(".thumbs"))
    }

    /// A `thumbs` that runs `binary` with this scratch as home and config,
    /// and no HTTP, so tests don't fight over a port.
    fn launcher(&self, binary: &Path) -> Launch {
        let wrapper = self.root.join("thumbs");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nHOME={root} exec {bin} \"$@\" --config {root}/config.toml --trace-dir {root}/traces --listen 127.0.0.1:0\n",
                root = self.root.display(),
                bin = binary.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        Launch {
            binary: Some(wrapper),
            ready: Duration::from_secs(20),
            ..Launch::default()
        }
    }

    fn thumbs(&self, args: &[&str]) -> String {
        let out = Command::new(BIN)
            .args(args)
            .env("HOME", &self.root)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = thumbs_client::stop(&self.home());
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Says hello over the socket and returns the node's welcome.
fn hello(stream: UnixStream) -> (tungstenite::WebSocket<UnixStream>, ServerMsg) {
    let (mut ws, _) = tungstenite::client("ws://localhost/ws", stream).unwrap();
    let msg = ClientMsg::Hello {
        client: "test".into(),
        filter: None,
    };
    ws.send(Message::Text(to_line(&msg).into())).unwrap();
    loop {
        if let Message::Text(t) = ws.read().unwrap() {
            return (ws, serde_json::from_str(t.as_str()).unwrap());
        }
    }
}

fn until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn two_clients_at_once_get_one_node_that_leaves_when_unused() {
    let s = Scratch::new("race", 1);
    let (home, launch) = (s.home(), s.launcher(Path::new(BIN)));
    let racers: Vec<_> = (0..2)
        .map(|_| {
            let (home, launch) = (home.clone(), launch.clone());
            thread::spawn(move || thumbs_client::open(&home, &launch).unwrap())
        })
        .collect();
    let reached: Vec<_> = racers.into_iter().map(|t| t.join().unwrap()).collect();
    assert!(
        reached
            .iter()
            .any(|(_, r)| matches!(r, Reached::Started { .. })),
        "{reached:?}"
    );
    let pid = Record::read(&home).expect("the node wrote its record").pid;
    let mut links = vec![];
    for (stream, _) in reached {
        let (ws, welcome) = hello(stream);
        assert!(matches!(welcome, ServerMsg::Welcome { .. }), "{welcome:?}");
        links.push(ws);
    }
    let log = fs::read_to_string(home.log()).unwrap();
    assert_eq!(
        log.matches(&format!("thumbs node on {}", home.socket().display()))
            .count(),
        1,
        "one node serves, and any other steps aside:\n{log}"
    );
    assert!(
        s.thumbs(&["node", "status"])
            .contains(&format!("pid {pid}"))
    );

    // Attached clients keep it alive past idle_exit.
    thread::sleep(Duration::from_secs(3));
    assert!(thumbs_client::status(&home).is_some());
    drop(links);
    until("the idle node to exit", Duration::from_secs(15), || {
        !home.socket().exists() && !home.record().exists()
    });
    assert!(
        fs::read_to_string(home.log())
            .unwrap()
            .contains("nobody has used it")
    );
    assert_eq!(s.thumbs(&["node", "status"]).trim(), "not running");
}

#[test]
fn node_stop_stops_it() {
    let s = Scratch::new("stop", 0);
    let (home, launch) = (s.home(), s.launcher(Path::new(BIN)));
    let (stream, reached) = thumbs_client::open(&home, &launch).unwrap();
    assert!(matches!(reached, Reached::Started { .. }));
    drop(stream);
    let (_again, reached) = thumbs_client::open(&home, &launch).unwrap();
    assert_eq!(reached, Reached::Running);
    assert_eq!(s.thumbs(&["node", "stop"]).trim(), "stopped");
    assert!(!home.socket().exists(), "the node took its socket with it");
    assert_eq!(s.thumbs(&["node", "stop"]).trim(), "not running");
}

#[test]
fn a_rebuilt_binary_replaces_its_node() {
    let s = Scratch::new("rebuild", 0);
    let copy = s.root.join("bin/thumbs");
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    fs::copy(BIN, &copy).unwrap();
    let (home, launch) = (s.home(), s.launcher(&copy));
    let (stream, _) = thumbs_client::open(&home, &launch).unwrap();
    let (mut ws, _) = hello(stream);
    let first = Record::read(&home).unwrap();
    assert_eq!(first.binary, copy);

    // A rebuild is a new file in its place: a new modification time will do.
    thread::sleep(Duration::from_millis(1100));
    let out = Command::new("touch").arg(&copy).status().unwrap();
    assert!(out.success());
    until(
        "the node to drop its client",
        Duration::from_secs(15),
        || ws.read().is_err(),
    );
    assert!(fs::read_to_string(home.log()).unwrap().contains("rebuilt"));
    let (stream, reached) = thumbs_client::open(&home, &launch).unwrap();
    assert!(matches!(reached, Reached::Started { .. }), "{reached:?}");
    drop(hello(stream));
    assert_ne!(Record::read(&home).unwrap().pid, first.pid);
}

#[test]
fn a_one_off_whose_node_goes_away_says_so_and_exits() {
    // A model that takes the request and never answers.
    let model = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = model.local_addr().unwrap().port();
    thread::spawn(move || {
        let mut held = vec![];
        for s in model.incoming().flatten() {
            held.push(s);
        }
    });
    let s = Scratch::new("gone", 0);
    fs::write(
        s.root.join("config.toml"),
        format!("[model]\nkind = \"openai\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodel = \"slow\"\n"),
    )
    .unwrap();
    let home = s.home();
    let launch = s.launcher(Path::new(BIN));
    drop(thumbs_client::open(&home, &launch).unwrap());
    let mut child = Command::new(BIN)
        .args(["-p", "hello"])
        .env("HOME", &s.root)
        .env("NO_PROXY", "127.0.0.1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_secs(3));
    assert!(
        child.try_wait().unwrap().is_none(),
        "the turn is waiting on the model"
    );
    assert_eq!(s.thumbs(&["node", "stop"]).trim(), "stopped");
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "the one-off hung after its node went away"
        );
        thread::sleep(Duration::from_millis(50));
    };
    let out = child.wait_with_output().unwrap();
    assert!(!status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("lost the node"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
