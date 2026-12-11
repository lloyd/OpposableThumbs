//! How a client finds, starts and reaches the node (README rule 3).  There's
//! one node per user, on a Unix socket in `~/.thumbs`.  A client that finds
//! nothing there starts `thumbs node --auto`, and the node holds a lock for
//! its whole life, so two clients starting at once end up on the same node.
//! The node exits on its own when nobody needs it, so nothing here stops it
//! except `stop`, which is for `thumbs node stop`.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// The address a client gives to mean "the node on this machine, started if
/// it isn't running", where it would otherwise give a `ws://` URL.
pub const LOCAL: &str = "local";
/// How long a client waits for a node it started to answer.
pub const READY: Duration = Duration::from_secs(5);
/// A node's log is cut back to nothing when it starts past this size.
const LOG_LIMIT: u64 = 1 << 20;
const BINARY: &str = "thumbs";

/// The directory a node and its clients share.
#[derive(Clone, Debug)]
pub struct Home {
    pub dir: PathBuf,
}

impl Home {
    /// `~/.thumbs`.
    pub fn user() -> Home {
        let dir = std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(".thumbs"))
            .unwrap_or_else(|| std::env::temp_dir().join("thumbs"));
        Home { dir }
    }

    pub fn at(dir: impl Into<PathBuf>) -> Home {
        Home { dir: dir.into() }
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.join("node.sock")
    }

    pub fn record(&self) -> PathBuf {
        self.dir.join("node.json")
    }

    pub fn log(&self) -> PathBuf {
        self.dir.join("node.log")
    }

    fn lock(&self) -> PathBuf {
        self.dir.join("node.lock")
    }
}

/// What the node says about itself in `node.json`, for `thumbs node status`
/// and for stopping it.
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    pub pid: u32,
    pub binary: PathBuf,
    /// Which build `binary` was when the node started (see [`stamp`]).
    pub stamp: String,
    /// Where it serves HTTP, when it does.
    pub listen: Option<String>,
}

impl Record {
    pub fn read(home: &Home) -> Option<Record> {
        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(home.record()).ok()?).ok()?;
        Some(Record {
            pid: u32::try_from(v["pid"].as_u64()?).ok()?,
            binary: PathBuf::from(v["binary"].as_str()?),
            stamp: v["stamp"].as_str()?.to_string(),
            listen: v["listen"].as_str().map(String::from),
        })
    }

    fn write(&self, home: &Home) -> io::Result<()> {
        let v = serde_json::json!({
            "pid": self.pid,
            "binary": self.binary,
            "stamp": self.stamp,
            "listen": self.listen,
        });
        fs::write(home.record(), v.to_string())
    }
}

/// Which build a binary is: its modification time and size.
pub fn stamp(binary: &Path) -> Option<String> {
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

/// The node's hold on its home: the lock, and the socket it listens on.
/// Dropping it takes the socket and the record away; the lock goes with the
/// process.
pub struct Owner {
    home: Home,
    pub listener: UnixListener,
    _lock: File,
}

impl Owner {
    /// Takes the node's place in `home`, or `None` when another node has it.
    /// A socket left by a node that died is removed first: holding the lock
    /// means nothing else is behind it.
    pub fn claim(home: &Home) -> io::Result<Option<Owner>> {
        fs::create_dir_all(&home.dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(home.lock())?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        match fs::remove_file(home.socket()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let listener = UnixListener::bind(home.socket())?;
        // Whoever can reach the socket can run commands as this user.
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home.socket(), fs::Permissions::from_mode(0o600))?;
        Ok(Some(Owner {
            home: home.clone(),
            listener,
            _lock: lock,
        }))
    }

    /// Writes `node.json` for this process.
    pub fn record(&self, listen: Option<String>) -> io::Result<()> {
        let binary = std::env::current_exe()?;
        Record {
            pid: std::process::id(),
            stamp: stamp(&binary).unwrap_or_default(),
            binary,
            listen,
        }
        .write(&self.home)
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.home.socket());
        if Record::read(&self.home).is_some_and(|r| r.pid == std::process::id()) {
            let _ = fs::remove_file(self.home.record());
        }
    }
}

/// How to start a node when none answers.
#[derive(Clone, Debug)]
pub struct Launch {
    /// The `thumbs` binary, else [`find_thumbs`] looks for it.
    pub binary: Option<PathBuf>,
    /// The PATH to give the node, else it inherits this process's.
    pub path: Option<OsString>,
    /// More arguments after `node --auto`.
    pub args: Vec<String>,
    pub ready: Duration,
}

impl Default for Launch {
    fn default() -> Launch {
        Launch {
            binary: None,
            path: None,
            args: Vec::new(),
            ready: READY,
        }
    }
}

/// Whether `open` found a node or started one.
#[derive(Debug, PartialEq)]
pub enum Reached {
    Running,
    Started { log: PathBuf },
}

/// Connects to the node in `home`, starting one first when nothing answers.
pub fn open(home: &Home, launch: &Launch) -> Result<(UnixStream, Reached), String> {
    if let Ok(s) = UnixStream::connect(home.socket()) {
        return Ok((s, Reached::Running));
    }
    let exe = std::env::current_exe().ok();
    let path = launch.path.clone().or_else(|| std::env::var_os("PATH"));
    let binary = launch
        .binary
        .clone()
        .or_else(|| find_thumbs(exe.as_deref(), path.as_ref()))
        .ok_or_else(|| {
            format!(
                "no node is running, and there's no `{BINARY}` binary here or on PATH to start one"
            )
        })?;
    start(home, &binary, launch)?;
    let s = UnixStream::connect(home.socket()).map_err(|e| {
        format!(
            "started {} but can't reach {}: {e}",
            binary.display(),
            home.socket().display()
        )
    })?;
    Ok((s, Reached::Started { log: home.log() }))
}

/// Runs `binary node --auto` as its own process group, so it outlives the
/// client and a Ctrl-C in the client's terminal doesn't reach it, and waits
/// until the socket answers.  A node that exits cleanly lost a race to one
/// another client started, so the wait goes on for that one.
fn start(home: &Home, binary: &Path, launch: &Launch) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    fs::create_dir_all(&home.dir).map_err(|e| format!("can't make {}: {e}", home.dir.display()))?;
    let log = home.log();
    let long = fs::metadata(&log).is_ok_and(|m| m.len() > LOG_LIMIT);
    let file = OpenOptions::new()
        .create(true)
        .append(!long)
        .write(true)
        .truncate(long)
        .open(&log)
        .and_then(|f| Ok((f.try_clone()?, f)));
    let (out, err) = file.map_err(|e| format!("can't write {}: {e}", log.display()))?;
    let cwd = std::env::var_os("HOME").unwrap_or_else(|| "/".into());
    let mut cmd = Command::new(binary);
    cmd.args(["node", "--auto"])
        .args(&launch.args)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .process_group(0);
    if let Some(p) = &launch.path {
        cmd.env("PATH", p);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("can't run {}: {e}", binary.display()))?;
    let deadline = Instant::now() + launch.ready;
    let mut exited = None;
    while Instant::now() < deadline {
        if UnixStream::connect(home.socket()).is_ok() {
            if exited.is_none() {
                // The node outlives this wait; reaping it here keeps it from
                // lingering as a zombie if it exits while this client runs.
                thread::spawn(move || child.wait());
            }
            return Ok(());
        }
        if exited.is_none()
            && let Ok(Some(status)) = child.try_wait()
        {
            if !status.success() {
                return Err(format!(
                    "{} node exited ({status}): {}",
                    binary.display(),
                    tail(&log)
                ));
            }
            exited = Some(status);
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(format!(
        "started {} but nothing answered at {} within {} s (log: {})",
        binary.display(),
        home.socket().display(),
        launch.ready.as_secs_f32(),
        log.display()
    ))
}

/// The last few lines of a log, on one line.
fn tail(log: &Path) -> String {
    let text = fs::read_to_string(log).unwrap_or_default();
    let last: Vec<&str> = text.lines().rev().take(3).collect();
    last.into_iter().rev().collect::<Vec<_>>().join(" / ")
}

/// The node's record, when a node answers.
pub fn status(home: &Home) -> Option<Record> {
    UnixStream::connect(home.socket()).ok()?;
    Record::read(home)
}

/// Stops the node in `home` and waits for it to go.  `Ok(false)` means none
/// was running.  It signals only a process that is still the recorded node,
/// since a pid can be reused.
pub fn stop(home: &Home) -> Result<bool, String> {
    let Some(r) = status(home) else {
        return Ok(false);
    };
    if !args_of(r.pid).is_some_and(|a| a.contains(&*r.binary.to_string_lossy())) {
        return Err(format!(
            "a node answers at {}, but pid {} in {} isn't it",
            home.socket().display(),
            r.pid,
            home.record().display()
        ));
    }
    let _ = Command::new("kill")
        .arg(r.pid.to_string())
        .stderr(Stdio::null())
        .status();
    let deadline = Instant::now() + READY;
    while Instant::now() < deadline {
        if UnixStream::connect(home.socket()).is_err() {
            return Ok(true);
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(format!(
        "pid {} didn't exit within {} s",
        r.pid,
        READY.as_secs()
    ))
}

/// The command line of a live process, or `None` when it's gone.
fn args_of(pid: u32) -> Option<String> {
    let out = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "args="])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let args = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !args.is_empty()).then_some(args)
}

/// The `thumbs` binary: `exe` itself when it is one, then the one beside
/// it (inside an app bundle that's `Contents/MacOS`), then the first on `path`.
pub fn find_thumbs(exe: Option<&Path>, path: Option<&OsString>) -> Option<PathBuf> {
    let itself = exe.filter(|e| e.file_name().is_some_and(|n| n == BINARY));
    let beside = exe.and_then(Path::parent).map(|d| d.join(BINARY));
    let on_path: Vec<PathBuf> = path
        .map(|p| std::env::split_paths(p).map(|d| d.join(BINARY)).collect())
        .unwrap_or_default();
    itself
        .map(Path::to_path_buf)
        .into_iter()
        .chain(beside)
        .chain(on_path)
        .find(|p| is_executable(p))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Short, since a socket path must fit in about 100 bytes.
    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(format!("/tmp/tc-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn script(path: &Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn the_binary_itself_then_beside_then_path() {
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
        let me = bin.join("thumbs");
        assert_eq!(find_thumbs(Some(&me), None), Some(me.clone()));
        let plain = dir.join("plain");
        fs::create_dir_all(&plain).unwrap();
        fs::write(plain.join("thumbs"), "").unwrap();
        let path = OsString::from(plain.as_os_str());
        assert_eq!(find_thumbs(None, Some(&path)), None, "not executable");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn one_owner_at_a_time_and_a_stale_socket_is_replaced() {
        let dir = scratch("own");
        let home = Home::at(dir.join("h"));
        let first = Owner::claim(&home).unwrap().expect("the first claim wins");
        assert!(Owner::claim(&home).unwrap().is_none(), "the lock is held");
        first.record(Some("127.0.0.1:1".into())).unwrap();
        let r = Record::read(&home).unwrap();
        assert_eq!(r.pid, std::process::id());
        assert_eq!(r.listen.as_deref(), Some("127.0.0.1:1"));
        assert_eq!(status(&home), Some(r));
        drop(first);
        assert!(!home.socket().exists() && !home.record().exists());

        // A node that died leaves its socket behind, and nothing listens.
        drop(UnixListener::bind(home.socket()).unwrap());
        assert!(home.socket().exists() && status(&home).is_none());
        let next = Owner::claim(&home).unwrap().expect("the lock was free");
        assert!(UnixStream::connect(home.socket()).is_ok());
        drop(next);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_node_that_dies_at_start_says_why() {
        let dir = scratch("dies");
        let bin = dir.join("thumbs");
        script(&bin, "echo \"thumbs: bad config\" >&2; exit 3");
        let launch = Launch {
            binary: Some(bin),
            ..Launch::default()
        };
        let err = open(&Home::at(dir.join("h")), &launch).unwrap_err();
        assert!(err.contains("bad config"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_node_that_never_answers_runs_out_the_wait() {
        let dir = scratch("slow");
        let bin = dir.join("thumbs");
        let args = dir.join("args");
        script(&bin, &format!("echo \"$@\" > {}; sleep 30", args.display()));
        let launch = Launch {
            binary: Some(bin),
            args: vec!["--assistant".into()],
            ready: Duration::from_millis(300),
            ..Launch::default()
        };
        let err = open(&Home::at(dir.join("h")), &launch).unwrap_err();
        assert!(err.contains("nothing answered"), "{err}");
        let seen = (0..50)
            .find_map(|_| {
                let s = fs::read_to_string(&args).ok();
                if s.is_none() {
                    thread::sleep(Duration::from_millis(100));
                }
                s
            })
            .expect("the node never wrote its arguments");
        assert_eq!(seen.trim(), "node --auto --assistant");
        let _ = Command::new("pkill").arg("-f").arg(&dir).status();
        fs::remove_dir_all(&dir).unwrap();
    }
}
