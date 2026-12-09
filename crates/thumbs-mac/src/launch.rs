//! Starts the shared node when none answers, so opening the app is all it
//! takes.  The app looks for a `thumbs` binary beside its own executable
//! (inside the bundle that's `Contents/MacOS`), then on the login shell's
//! PATH.  The node outlives the app; a rebuilt app replaces the node it
//! started from an older build.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
    /// Nothing answered, so the app started the shared node.
    Started(Launched),
    /// The node the app started last time is from an older build, so the
    /// app stopped it and started this build's.
    Replaced(Launched),
    /// Nothing answers and there's no binary to start, or it wouldn't start.
    Failed(String),
}

impl Node {
    /// One line for the window to show about where its node came from.
    pub fn describe(&self) -> String {
        match self {
            Node::Running | Node::Remote => String::new(),
            Node::Started(l) => format!(
                "Started the shared node (log: {}).  It keeps running when the app quits.",
                l.log.display()
            ),
            Node::Replaced(l) => format!(
                "Replaced an older node with this build's (log: {}).",
                l.log.display()
            ),
            Node::Failed(why) => why.clone(),
        }
    }
}

/// The shared node the app started.  It is its own process group, so it
/// outlives the app: the terminal client, the web UI and the next launch all
/// use it.  `~/.thumbs/node.json` says which build it is.
pub struct Launched {
    pub pid: u32,
    pub binary: PathBuf,
    pub log: PathBuf,
}

/// Which build a binary is: its size and modification time.
fn stamp(binary: &Path) -> Option<String> {
    let m = fs::metadata(binary).ok()?;
    let t = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(format!(
        "{}.{:09}:{}",
        t.as_secs(),
        t.subsec_nanos(),
        m.len()
    ))
}

/// What the app wrote when it started a node.
struct Record {
    pid: u32,
    binary: PathBuf,
    stamp: String,
    listen: String,
}

fn read_record(path: &Path) -> Option<Record> {
    let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    Some(Record {
        pid: u32::try_from(v["pid"].as_u64()?).ok()?,
        binary: PathBuf::from(v["binary"].as_str()?),
        stamp: v["stamp"].as_str()?.to_string(),
        listen: v["listen"].as_str()?.to_string(),
    })
}

fn write_record(path: &Path, r: &Record) {
    let v = serde_json::json!({
        "pid": r.pid,
        "binary": r.binary,
        "stamp": r.stamp,
        "listen": r.listen,
    });
    let _ = fs::write(path, v.to_string());
}

/// The command line of a live process, or None when it's gone.
fn args_of(pid: u32) -> Option<String> {
    let out = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "args="])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let args = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !args.is_empty()).then_some(args)
}

/// Whether the process a record names is still that node: a pid can be
/// reused, and a node that exited may linger as a zombie with no arguments.
fn running(r: &Record) -> bool {
    args_of(r.pid).is_some_and(|a| a.contains(&*r.binary.to_string_lossy()))
}

/// Stops the node a record names, if that process is still the node, and
/// waits for it to go.
fn stop(r: &Record) -> bool {
    if !running(r) {
        return true;
    }
    let _ = Command::new("kill")
        .arg(r.pid.to_string())
        .stderr(Stdio::null())
        .status();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !running(r) {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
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

fn thumbs_dir() -> PathBuf {
    let dir = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".thumbs"))
        .unwrap_or_else(std::env::temp_dir);
    let _ = fs::create_dir_all(&dir);
    dir
}

/// The config the shared node reads: `$THUMBS_CONFIG`, else
/// `~/.thumbs/config.toml`.
pub fn config_path() -> PathBuf {
    match std::env::var_os("THUMBS_CONFIG") {
        Some(p) => PathBuf::from(p),
        None => thumbs_dir().join("config.toml"),
    }
}

/// A first run: with no config the node talks to a local model nobody
/// started, so the window asks for a provider's key before anything else.
pub fn needs_model() -> bool {
    !config_path().exists()
}

/// Runs `thumbs setup` with the key on its stdin, never its arguments.  It
/// checks the key, keeps it in the keychain and writes the config.  Its one
/// line of output, or why it failed.
pub fn setup_model(provider: &str, key: &str) -> Result<String, String> {
    use std::io::Write;
    let path = login_path().or_else(|| std::env::var_os("PATH"));
    let exe = std::env::current_exe().ok();
    let binary = find_thumbs(exe.as_deref(), path.as_ref())
        .ok_or_else(|| format!("no `{BINARY}` binary beside the app or on PATH"))?;
    let mut child = Command::new(binary)
        .args(["setup", "--provider", provider])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("can't run {BINARY} setup: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(key.trim().as_bytes())
            .map_err(|e| format!("can't hand over the key: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("{BINARY} setup: {e}"))?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
    if out.status.success() {
        Ok(text(&out.stdout))
    } else {
        let why = text(&out.stderr);
        Err(why.strip_prefix("thumbs: ").unwrap_or(&why).to_string())
    }
}

/// Stops the shared node the app started and starts it again, so it reads a
/// new config.  A node someone else runs is left alone.
pub fn restart_node(url: &str) -> Node {
    let record = thumbs_dir().join("node.json");
    let Some(hp) = host_port(url) else {
        return Node::Failed(format!("can't read a host and port from {url}"));
    };
    match read_record(&record).filter(|r| r.listen == hp) {
        Some(r) if running(&r) => {
            if !stop(&r) {
                return Node::Failed("the node didn't stop; quit and reopen the app".into());
            }
            let _ = fs::remove_file(&record);
        }
        _ if is_local(&hp) && answers(&addr_of(&hp)) => {
            return Node::Failed(format!(
                "the node at {hp} wasn't started by the app: restart it to use the new model"
            ));
        }
        _ => {}
    }
    ensure_node(url)
}

fn addr_of(hp: &str) -> SocketAddr {
    hp.to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next())
        .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 0)))
}

/// Makes sure this build's node answers at `url`.  A local URL with nothing
/// behind it gets the shared node; one the app started from an older build
/// is replaced; any other node that answers is used as it is.
pub fn ensure_node(url: &str) -> Node {
    let Some(hp) = host_port(url) else {
        return Node::Failed(format!("can't read a host and port from {url}"));
    };
    if !is_local(&hp) {
        return Node::Remote;
    }
    let path = login_path().or_else(|| std::env::var_os("PATH"));
    let exe = std::env::current_exe().ok();
    let binary = find_thumbs(exe.as_deref(), path.as_ref());
    let dir = thumbs_dir();
    ensure(
        url,
        &hp,
        binary.as_deref(),
        path,
        &dir.join("node.json"),
        &dir.join("mac-node.log"),
        READY,
    )
}

/// `ensure_node` with its lookups done, so tests can give their own.
pub fn ensure(
    url: &str,
    hp: &str,
    binary: Option<&Path>,
    path: Option<OsString>,
    record: &Path,
    log: &Path,
    ready: Duration,
) -> Node {
    let Some(addr) = hp.to_socket_addrs().ok().and_then(|mut a| a.next()) else {
        return Node::Failed(format!("can't resolve {hp}"));
    };
    if answers(&addr) {
        let ours = read_record(record).filter(|r| r.listen == hp);
        let ours = ours.filter(running);
        let stale = match (&ours, binary.and_then(stamp)) {
            (Some(r), Some(now)) => r.stamp != now || binary != Some(r.binary.as_path()),
            _ => false,
        };
        if !stale || !ours.as_ref().is_some_and(stop) {
            return Node::Running;
        }
        let _ = fs::remove_file(record);
        let Some(binary) = binary else {
            return Node::Running;
        };
        return match start(binary, hp, &addr, path, record, log, ready) {
            Node::Started(l) => Node::Replaced(l),
            other => other,
        };
    }
    let Some(binary) = binary else {
        return Node::Failed(format!(
            "No node at {url}, and no `{BINARY}` binary beside the app or on PATH to start one."
        ));
    };
    start(binary, hp, &addr, path, record, log, ready)
}

/// Runs `binary node --listen host:port` in the home directory as its own
/// process group, records it, and waits until it answers, exits or `ready`
/// runs out.
pub fn start(
    binary: &Path,
    hp: &str,
    addr: &SocketAddr,
    path: Option<OsString>,
    record: &Path,
    log: &Path,
    ready: Duration,
) -> Node {
    use std::os::unix::process::CommandExt;
    let (out, err) = match File::create(log).and_then(|f| Ok((f.try_clone()?, f))) {
        Ok(pair) => pair,
        Err(e) => return Node::Failed(format!("can't write {}: {e}", log.display())),
    };
    let home = std::env::var_os("HOME").unwrap_or_else(|| "/".into());
    let mut cmd = Command::new(binary);
    cmd.args(["node", "--listen", hp, "--cwd"])
        .arg(&home)
        .current_dir(&home)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .process_group(0);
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
    write_record(
        record,
        &Record {
            pid: child.id(),
            binary: binary.to_path_buf(),
            stamp: stamp(binary).unwrap_or_default(),
            listen: hp.to_string(),
        },
    );
    Node::Started(Launched {
        pid: child.id(),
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

    fn free() -> SocketAddr {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    }

    fn alive(pid: u32, bin: &Path) -> bool {
        args_of(pid).is_some_and(|a| a.contains(&*bin.to_string_lossy()))
    }

    #[test]
    fn a_node_that_dies_at_start_says_why() {
        let dir = scratch("dies");
        let bin = dir.join("thumbs");
        script(&bin, "echo \"thumbs: bad config\" >&2; exit 3");
        let addr = free();
        let node = start(
            &bin,
            &addr.to_string(),
            &addr,
            None,
            &dir.join("node.json"),
            &dir.join("log"),
            Duration::from_secs(5),
        );
        let Node::Failed(why) = node else {
            panic!("expected a failure")
        };
        assert!(why.contains("bad config"), "{why}");
        assert!(
            !dir.join("node.json").exists(),
            "a dead node isn't recorded"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_started_node_is_recorded_and_outlives_the_app() {
        let dir = scratch("starts");
        let bin = dir.join("thumbs");
        let args = dir.join("args");
        script(&bin, &format!("echo \"$@\" > {}; sleep 30", args.display()));
        let addr = free();
        let ready = Duration::from_millis(400);
        let started = Instant::now();
        let record = dir.join("node.json");
        let node = ensure(
            "ws://test/ws",
            &addr.to_string(),
            Some(&bin),
            None,
            &record,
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
            seen.starts_with(&format!("node --listen {addr} --cwd ")),
            "{seen}"
        );
        let r = read_record(&record).unwrap();
        assert_eq!((r.pid, r.binary.as_path()), (launched.pid, bin.as_path()));
        assert_eq!(r.listen, addr.to_string());
        assert_eq!(Some(r.stamp.clone()), stamp(&bin));
        drop(launched);
        assert!(
            alive(r.pid, &bin),
            "the node keeps running when the app lets go"
        );
        assert!(stop(&r));
        assert!(!alive(r.pid, &bin));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_rebuilt_app_replaces_the_node_it_started_and_leaves_others_alone() {
        let dir = scratch("rebuilt");
        let bin = dir.join("thumbs");
        script(&bin, "sleep 30");
        // Stands in for the node's port, answering throughout.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hp = listener.local_addr().unwrap().to_string();
        let record = dir.join("node.json");
        let log = dir.join("log");
        let ready = Duration::from_millis(100);
        let mut old = Command::new(&bin).spawn().unwrap();
        let mut r = Record {
            pid: old.id(),
            binary: bin.clone(),
            stamp: stamp(&bin).unwrap(),
            listen: hp.clone(),
        };
        write_record(&record, &r);
        let same = ensure("ws://t/ws", &hp, Some(&bin), None, &record, &log, ready);
        assert!(matches!(same, Node::Running), "the same build is kept");
        assert!(alive(old.id(), &bin));

        r.stamp = "an older build".into();
        write_record(&record, &r);
        let node = ensure("ws://t/ws", &hp, Some(&bin), None, &record, &log, ready);
        let Node::Replaced(new) = node else {
            panic!("expected the old node replaced")
        };
        assert!(!alive(old.id(), &bin), "the older build was stopped");
        // Reap it, so the stopped node leaves no zombie behind.
        let _ = old.wait();
        assert_eq!(read_record(&record).unwrap().pid, new.pid);

        // A node someone else started (no record of ours) is used as is.
        let mine = read_record(&record).unwrap();
        fs::remove_file(&record).unwrap();
        let other = ensure("ws://t/ws", &hp, Some(&bin), None, &record, &log, ready);
        assert!(matches!(other, Node::Running));
        assert!(alive(mine.pid, &bin));
        stop(&mine);
        drop(listener);
        fs::remove_dir_all(&dir).unwrap();
    }
}
