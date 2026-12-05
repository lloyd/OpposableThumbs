//! Starts a node when none answers, so opening the app is all it takes.  The
//! app looks for a `thumbs` binary beside its own executable (inside the
//! bundle that's `Contents/MacOS`), then on the login shell's PATH.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const BINARY: &str = "thumbs";
const PROBE: Duration = Duration::from_millis(300);
/// How long the window waits for a node it started before it opens anyway.
const READY: Duration = Duration::from_secs(5);

/// What `ensure_node` found or did.
pub enum Node {
    /// Something already answers at the URL.
    Running,
    /// The URL isn't on this machine, so starting a node wouldn't help.
    Remote,
    Started(Launched),
    /// Nothing answers and there's no binary to start, or it wouldn't start.
    Failed(String),
}

impl Node {
    /// One line for the window to show about where its node came from.
    pub fn describe(&self) -> String {
        match self {
            Node::Running | Node::Remote => String::new(),
            Node::Started(l) => format!(
                "Started a node: {} (log: {})",
                l.binary.display(),
                l.log.display()
            ),
            Node::Failed(why) => why.clone(),
        }
    }
}

/// Runs the node with its lifetime tied to a pipe from the app: when the app
/// goes away, however it goes (quit, crash, kill -9), the pipe closes and the
/// node is stopped.  `$0 "$@"` is the node's command line; the node itself
/// gets no stdin, and the shell exits with the node's status.
const LEASH: &str = r#"exec 3<&0 0</dev/null
"$0" "$@" 3<&- &
node=$!
(read _ <&3; kill $node 2>/dev/null) &
exec 3<&-
wait $node"#;

/// A node this app started.  Dropping it stops the node, so quitting the app
/// doesn't leave one behind.
pub struct Launched {
    child: Child,
    pub binary: PathBuf,
    pub log: PathBuf,
}

impl Drop for Launched {
    fn drop(&mut self) {
        // Closing the leash stops the node; the shell exits once it has.
        drop(self.child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `host:port` from a `ws://host:port/path` URL.
pub fn host_port(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let hp = rest.split('/').next()?;
    (!hp.is_empty()).then(|| hp.to_string())
}

fn is_local(host_port: &str) -> bool {
    let host = host_port
        .rsplit_once(':')
        .map_or(host_port, |(h, _)| h)
        .trim_matches(['[', ']']);
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

fn answers(addr: &SocketAddr) -> bool {
    TcpStream::connect_timeout(addr, PROBE).is_ok()
}

/// Finds `thumbs` beside `exe`, then in each directory of `path`.
pub fn find_thumbs(exe: Option<&Path>, path: Option<&OsString>) -> Option<PathBuf> {
    let beside = exe.and_then(Path::parent).map(|d| d.join(BINARY));
    let on_path: Vec<PathBuf> = path
        .map(|p| std::env::split_paths(p).map(|d| d.join(BINARY)).collect())
        .unwrap_or_default();
    beside.into_iter().chain(on_path).find(|p| is_executable(p))
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The PATH a terminal would have.  An app opened from Finder gets only the
/// system directories, which would hide `thumbs` and leave the node's bash
/// tool without the user's commands.
pub fn login_path() -> Option<OsString> {
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/zsh".into());
    let mut child = Command::new(shell)
        .args(["-l", "-c", "printf '%s' \"$PATH\""])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while child.try_wait().ok()?.is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    let path = out.lines().last()?.trim().to_string();
    (!path.is_empty()).then(|| path.into())
}

fn log_path() -> PathBuf {
    let dir = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".thumbs"))
        .unwrap_or_else(std::env::temp_dir);
    let _ = fs::create_dir_all(&dir);
    dir.join("mac-node.log")
}

/// Makes sure a node answers at `url`, starting `thumbs node` when it's a
/// local URL with nothing behind it.  Waits briefly for a node it starts.
pub fn ensure_node(url: &str) -> Node {
    let Some(hp) = host_port(url) else {
        return Node::Failed(format!("can't read a host and port from {url}"));
    };
    if !is_local(&hp) {
        return Node::Remote;
    }
    let Some(addr) = hp.to_socket_addrs().ok().and_then(|mut a| a.next()) else {
        return Node::Failed(format!("can't resolve {hp}"));
    };
    if answers(&addr) {
        return Node::Running;
    }
    let path = login_path().or_else(|| std::env::var_os("PATH"));
    let exe = std::env::current_exe().ok();
    let Some(binary) = find_thumbs(exe.as_deref(), path.as_ref()) else {
        return Node::Failed(format!(
            "No node at {url}, and no `{BINARY}` binary beside the app or on PATH to start one."
        ));
    };
    start(&binary, &hp, &addr, path, &log_path(), READY)
}

/// Runs `binary node --listen host:port` in the home directory and waits
/// until it answers, exits or `ready` runs out.
pub fn start(
    binary: &Path,
    hp: &str,
    addr: &SocketAddr,
    path: Option<OsString>,
    log: &Path,
    ready: Duration,
) -> Node {
    let (out, err) = match File::create(log).and_then(|f| Ok((f.try_clone()?, f))) {
        Ok(pair) => pair,
        Err(e) => return Node::Failed(format!("can't write {}: {e}", log.display())),
    };
    let home = std::env::var_os("HOME").unwrap_or_else(|| "/".into());
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", LEASH])
        .arg(binary)
        .args(["node", "--listen", hp, "--cwd"])
        .arg(&home)
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(out)
        .stderr(err);
    if let Some(p) = path {
        cmd.env("PATH", p);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Node::Failed(format!("can't run {}: {e}", binary.display())),
    };
    let deadline = Instant::now() + ready;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            let tail = fs::read_to_string(log).unwrap_or_default();
            let tail = tail.lines().rev().take(3).collect::<Vec<_>>();
            let tail = tail.into_iter().rev().collect::<Vec<_>>().join(" / ");
            return Node::Failed(format!(
                "{} node exited ({status}): {tail}",
                binary.display()
            ));
        }
        if answers(addr) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    Node::Started(Launched {
        child,
        binary: binary.to_path_buf(),
        log: log.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("thumbs-mac-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn script(path: &Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn urls_split_into_host_and_port() {
        assert_eq!(
            host_port("ws://127.0.0.1:7878/ws").as_deref(),
            Some("127.0.0.1:7878")
        );
        assert!(is_local("localhost:1") && is_local("[::1]:7878"));
        assert!(!is_local("example.com:7878"));
        assert!(matches!(
            ensure_node("ws://example.com:7878/ws"),
            Node::Remote
        ));
    }

    #[test]
    fn a_running_node_is_used_as_is() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/ws", l.local_addr().unwrap());
        assert!(matches!(ensure_node(&url), Node::Running));
    }

    #[test]
    fn the_binary_beside_the_app_wins_over_path() {
        let dir = scratch("find");
        let (macos, bin) = (dir.join("MacOS"), dir.join("bin"));
        fs::create_dir_all(&macos).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let app = macos.join("thumbs-mac");
        script(&bin.join("thumbs"), "exit 0");
        let path = OsString::from(format!("/nonexistent:{}", bin.display()));
        assert_eq!(
            find_thumbs(Some(&app), Some(&path)),
            Some(bin.join("thumbs"))
        );
        script(&macos.join("thumbs"), "exit 0");
        assert_eq!(
            find_thumbs(Some(&app), Some(&path)),
            Some(macos.join("thumbs"))
        );
        let plain = dir.join("plain");
        fs::create_dir_all(&plain).unwrap();
        fs::write(plain.join("thumbs"), "").unwrap();
        let path = OsString::from(plain.as_os_str());
        assert_eq!(find_thumbs(None, Some(&path)), None, "not executable");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_node_that_dies_at_start_says_why() {
        let dir = scratch("dies");
        let bin = dir.join("thumbs");
        script(&bin, "echo \"thumbs: bad config\" >&2; exit 3");
        let free = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let ready = Duration::from_secs(5);
        let node = start(
            &bin,
            &free.to_string(),
            &free,
            None,
            &dir.join("log"),
            ready,
        );
        let Node::Failed(why) = node else {
            panic!("expected a failure")
        };
        assert!(why.contains("bad config"), "{why}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_started_node_gets_the_listen_address_and_stops_on_drop() {
        let dir = scratch("starts");
        let bin = dir.join("thumbs");
        let (args, pidfile) = (dir.join("args"), dir.join("pid"));
        script(
            &bin,
            &format!(
                "echo $$ > {}; echo \"$@\" > {}; exec sleep 30",
                pidfile.display(),
                args.display()
            ),
        );
        let free = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let ready = Duration::from_millis(400);
        let started = Instant::now();
        let node = start(
            &bin,
            &free.to_string(),
            &free,
            None,
            &dir.join("log"),
            ready,
        );
        let Node::Started(launched) = node else {
            panic!("expected a started node")
        };
        assert!(
            started.elapsed() >= ready,
            "waits for a node that never answers"
        );
        let seen = fs::read_to_string(&args).unwrap();
        assert!(
            seen.starts_with(&format!("node --listen {free} --cwd ")),
            "{seen}"
        );
        let pid = fs::read_to_string(&pidfile).unwrap().trim().to_string();
        let alive = || {
            Command::new("kill")
                .args(["-0", &pid])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        assert!(alive());
        // What the kernel does to the pipe when the app dies, however it dies.
        let mut launched = launched;
        drop(launched.child.stdin.take());
        let gone = Instant::now() + Duration::from_secs(3);
        while alive() && Instant::now() < gone {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !alive(),
            "the node stops when the app's end of the leash closes"
        );
        drop(launched);
        fs::remove_dir_all(&dir).unwrap();
    }
}
