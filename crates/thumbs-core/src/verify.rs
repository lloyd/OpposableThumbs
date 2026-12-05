//! `[verify]`: the harness runs the task's tests itself, scores them, and
//! keeps the files from the best run.  A small model often has the answer
//! partway through a turn and then talks itself out of it, and the tests
//! know before the model does.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::config::VerifyScore;

/// File contents by path relative to the session's cwd.
pub(crate) type Files = BTreeMap<PathBuf, Vec<u8>>;

/// What one run said.
pub(crate) struct Run {
    /// None when it timed out, died from a signal, or never finished.
    pub exit: Option<i32>,
    pub output: String,
    pub ms: u64,
    /// Whether the run says anything about the files.  A timeout or a crash
    /// does: the bench would score that code 0 too.  A run stopped by a
    /// cancel or an urgent message, or one that couldn't start, doesn't.
    pub known: bool,
}

/// A run's score: tests passed, failed, and the share passed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Score {
    pub passed: u32,
    pub failed: u32,
    pub score: f64,
}

/// What this turn's runs have shown.
#[derive(Default)]
pub(crate) struct Track {
    /// The best score so far, and with `restore_best` the files behind it.
    pub best: f64,
    pub files: Option<Files>,
    /// The last run's score: the files as they stand, unless `stale`.
    pub last: f64,
    /// Changes since the best that didn't beat it.
    pub no_gain: u32,
    /// A command ran since the last run, and may have changed files.
    pub stale: bool,
}

/// Runs `command` with bash in `cwd`.  Output goes to a file rather than a
/// pipe, so a background process holding the pipe can't keep the run open,
/// and the whole process group goes on a timeout or cancel.
pub(crate) async fn run(
    command: &str,
    cwd: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Run {
    static N: AtomicU64 = AtomicU64::new(0);
    let t0 = Instant::now();
    let log = std::env::temp_dir().join(format!(
        "thumbs-verify-{}-{}.log",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let (exit, known, note) = match spawn(command, cwd, &log) {
        Err(e) => (None, false, format!("\n[verify couldn't start: {e}]")),
        Ok(mut child) => {
            let pid = child.id();
            let ended = tokio::select! {
                s = child.wait() => Ok(s),
                _ = tokio::time::sleep(timeout) => Err((true, format!("timed out after {}s", timeout.as_secs()))),
                _ = cancel.cancelled() => Err((false, "stopped".to_string())),
            };
            match ended {
                Ok(s) => (s.ok().and_then(|s| s.code()), true, String::new()),
                Err((known, why)) => {
                    kill_group(pid);
                    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                    (None, known, format!("\n[verify {why}]"))
                }
            }
        }
    };
    let output = read_capped(&log);
    let _ = std::fs::remove_file(&log);
    Run {
        exit,
        output: output + &note,
        ms: t0.elapsed().as_millis() as u64,
        known,
    }
}

/// Past this, a run keeps its first and last halves: a test stuck printing
/// in a loop shouldn't fill memory and the blob store, and the summaries
/// that score a run come at the end of it.
const MAX_OUTPUT: u64 = 1 << 20;

fn read_capped(path: &Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map_or(0, |m| m.len());
    let mut head = Vec::new();
    if len <= MAX_OUTPUT {
        let _ = f.read_to_end(&mut head);
        return String::from_utf8_lossy(&head).into_owned();
    }
    let half = MAX_OUTPUT / 2;
    let mut tail = Vec::new();
    let _ = (&mut f).take(half).read_to_end(&mut head);
    if f.seek(SeekFrom::Start(len - half)).is_ok() {
        let _ = f.read_to_end(&mut tail);
    }
    format!(
        "{}\n[... {} bytes cut ...]\n{}",
        String::from_utf8_lossy(&head),
        len - 2 * half,
        String::from_utf8_lossy(&tail)
    )
}

fn spawn(command: &str, cwd: &Path, log: &Path) -> std::io::Result<tokio::process::Child> {
    let out = std::fs::File::create(log)?;
    let err = out.try_clone()?;
    Command::new("bash")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
}

fn kill_group(pid: Option<u32>) {
    if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
        // SAFETY: kill(2) takes no pointers; a negative pid names the process
        // group the child leads, which spawn made with process_group(0).
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
}

/// Reads a score from a run.  `Counts` reads only the lines that summarise
/// a run, so a test named `test_2_failed` or source echoed in a traceback
/// can't add to them: pytest's last summary line, or failing that every
/// cargo `test result:` line, one per test binary.  A run with no exit
/// code scores 0, as the bench scores a timeout.
pub(crate) fn score(how: VerifyScore, run: &Run) -> Score {
    let (passed, failed) = match how {
        VerifyScore::Counts => counts(&run.output),
        VerifyScore::Exit => (0, 0),
    };
    let score = if run.exit == Some(0) {
        1.0
    } else if run.exit.is_none() || passed + failed == 0 {
        0.0
    } else {
        f64::from(passed) / f64::from(passed + failed)
    };
    Score {
        passed,
        failed,
        score,
    }
}

fn counts(output: &str) -> (u32, u32) {
    let (mut pytest, mut cargo) = (None, (0u32, 0u32));
    for line in output.lines() {
        let line = line.trim().trim_matches('=').trim();
        if let Some(rest) = line.strip_prefix("test result:") {
            let (p, f) = tally(rest);
            cargo = (cargo.0.saturating_add(p), cargo.1.saturating_add(f));
        } else if let Some(c) = pytest_summary(line) {
            pytest = Some(c);
        }
    }
    pytest.unwrap_or(cargo)
}

/// `2 failed, 6 passed, 1 warning in 0.12s`: every part before the last
/// " in " is a count and a word, and what follows is a time.
fn pytest_summary(line: &str) -> Option<(u32, u32)> {
    let (parts, time) = line.rsplit_once(" in ")?;
    let secs = time.split_whitespace().next()?.strip_suffix('s')?;
    secs.parse::<f64>().ok()?;
    let counted = parts.split(", ").all(|p| {
        p.split_once(' ').is_some_and(|(n, w)| {
            n.parse::<u32>().is_ok() && w.chars().all(|c| c.is_ascii_lowercase())
        })
    });
    counted.then(|| tally(parts))
}

fn tally(text: &str) -> (u32, u32) {
    let words: Vec<&str> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    let (mut passed, mut failed) = (0u32, 0u32);
    for w in words.windows(2) {
        let Ok(n) = w[0].parse::<u32>() else { continue };
        match w[1] {
            "passed" => passed = passed.saturating_add(n),
            "failed" | "error" | "errors" => failed = failed.saturating_add(n),
            _ => {}
        }
    }
    (passed, failed)
}

/// Directories a build or test run fills, which are never the work itself.
const SKIP: [&str; 3] = ["target", "node_modules", "__pycache__"];
const MAX_FILE: u64 = 1 << 20;
const MAX_FILES: usize = 2000;
const MAX_TOTAL: u64 = 64 << 20;

/// Every file under `root` that could be the work: not hidden, not in a
/// build directory, at most 1 MB.  None when there's more than a project's
/// worth, so `restore_best` gives up rather than copy a home directory.
pub(crate) fn snapshot(root: &Path) -> Option<Files> {
    let mut files = Files::new();
    let mut total = 0;
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || SKIP.contains(&name.as_ref()) {
                continue;
            }
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_dir() {
                dirs.push(e.path());
                continue;
            }
            let len = e.metadata().map_or(u64::MAX, |m| m.len());
            if !kind.is_file() || len > MAX_FILE {
                continue;
            }
            total += len;
            if files.len() >= MAX_FILES || total > MAX_TOTAL {
                return None;
            }
            if let (Ok(bytes), Ok(rel)) = (std::fs::read(e.path()), e.path().strip_prefix(root)) {
                files.insert(rel.to_path_buf(), bytes);
            }
        }
    }
    Some(files)
}

/// Writes back every file in `files` that differs on disk, and says which.
/// A file made since is left alone: one stray file rarely moves a score,
/// and deleting is the one thing a restore could get badly wrong.
pub(crate) fn restore(root: &Path, files: &Files) -> Vec<String> {
    let mut put = Vec::new();
    for (rel, bytes) in files {
        let path = root.join(rel);
        if std::fs::read(&path).ok().as_deref() == Some(bytes.as_slice()) {
            continue;
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::write(&path, bytes).is_ok() {
            put.push(rel.display().to_string());
        }
    }
    put
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ran(exit: i32, output: &str) -> Run {
        Run {
            exit: Some(exit),
            output: output.into(),
            ms: 0,
            known: true,
        }
    }

    #[test]
    fn counts_read_pytest_and_cargo() {
        let py = ran(1, "==== 2 failed, 6 passed, 1 warning in 0.12s ====");
        assert_eq!(
            score(VerifyScore::Counts, &py),
            Score {
                passed: 6,
                failed: 2,
                score: 0.75
            }
        );
        let cargo = ran(
            101,
            "test result: ok. 0 passed; 0 failed; 0 ignored\n\
             test it ... FAILED\n\
             test result: FAILED. 3 passed; 1 failed; 0 ignored; 0 measured\n\
             error: test failed, to rerun pass `--test it`",
        );
        assert_eq!(score(VerifyScore::Counts, &cargo).score, 0.75);
        let broken = ran(2, "==== 1 error in 0.05s ====");
        assert_eq!(score(VerifyScore::Counts, &broken).score, 0.0);
        let compile = ran(101, "error: could not compile `x` due to 2 previous errors");
        assert_eq!(score(VerifyScore::Counts, &compile).failed, 0);
        assert_eq!(score(VerifyScore::Counts, &ran(0, "all good")).score, 1.0);
        assert_eq!(score(VerifyScore::Exit, &py).score, 0.0);
        assert_eq!(score(VerifyScore::Exit, &ran(0, "1 failed")).score, 1.0);
    }

    #[test]
    fn counts_read_only_summary_lines() {
        let noisy = ran(
            1,
            "test_2_failed_attempts PASSED\n\
             E   assert '3 passed' == got\n\
             test result: FAILED. 9 passed; 1 failed; 0 ignored\n\
             ===== 1 failed, 3 passed in 0.10s =====\n\
             == 2 failed, 2 passed in 1.00s (0:00:01) ==",
        );
        let s = score(VerifyScore::Counts, &noisy);
        assert_eq!((s.passed, s.failed), (2, 2), "pytest's last summary wins");
        let mut hung = ran(0, "== 4 passed in 0.1s ==");
        hung.exit = None;
        assert_eq!(score(VerifyScore::Counts, &hung).score, 0.0);
    }

    #[test]
    fn a_long_output_keeps_its_ends() {
        let path = std::env::temp_dir().join(format!("thumbs-verify-cap-{}", std::process::id()));
        let body = "x".repeat(2 * MAX_OUTPUT as usize);
        std::fs::write(&path, format!("start\n{body}\n== 1 passed in 0.1s ==")).unwrap();
        let out = read_capped(&path);
        let _ = std::fs::remove_file(&path);
        assert!(out.len() < MAX_OUTPUT as usize + 100);
        assert!(out.starts_with("start") && out.ends_with("== 1 passed in 0.1s =="));
        assert!(out.contains("bytes cut"));
    }

    #[test]
    fn snapshots_skip_build_output_and_restore_only_what_moved() {
        let root = std::env::temp_dir().join(format!("thumbs-verify-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (p, text) in [
            ("a.py", "good"),
            ("src/b.rs", "fine"),
            ("target/debug/x", "junk"),
            (".git/HEAD", "ref"),
        ] {
            let path = root.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let snap = snapshot(&root).unwrap();
        let names: Vec<_> = snap.keys().map(|p| p.display().to_string()).collect();
        assert_eq!(names, ["a.py", "src/b.rs"]);
        std::fs::write(root.join("a.py"), "worse").unwrap();
        std::fs::write(root.join("new.py"), "made later").unwrap();
        assert_eq!(restore(&root, &snap), ["a.py"]);
        assert_eq!(std::fs::read_to_string(root.join("a.py")).unwrap(), "good");
        assert!(root.join("new.py").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_run_reports_its_exit_and_a_timeout_kills_it() {
        let dir = std::env::temp_dir();
        let never = CancellationToken::new();
        let r = run(
            "echo 3 passed; exit 4",
            &dir,
            Duration::from_secs(10),
            &never,
        )
        .await;
        assert_eq!((r.exit, r.output.trim()), (Some(4), "3 passed"));
        let r = run("sleep 30", &dir, Duration::from_millis(100), &never).await;
        assert_eq!(r.exit, None);
        assert!(r.output.contains("timed out"), "{}", r.output);
        assert!(r.known, "a timeout says the code hangs");
        assert!(r.ms < 5000);
        let stop = CancellationToken::new();
        stop.cancel();
        let r = run("sleep 30", &dir, Duration::from_secs(10), &stop).await;
        assert!(r.exit.is_none() && !r.known, "a stopped run says nothing");
    }
}
