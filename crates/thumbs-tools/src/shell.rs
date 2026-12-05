//! Running `bash -c` for `bash` and for command-backed tools: its own process
//! group so a timeout or cancel takes down everything it started, output
//! kept to a bounded tail in memory with the whole of it spilled to a temp
//! file once it grows.

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::truncate::{self, MAX_BYTES, MAX_LINES};

/// How long to keep reading after the shell exits.  A background job the
/// command started (`server &`) can hold the pipes open forever, and its
/// output after the shell is done isn't the command's.
const AFTER_EXIT: Duration = Duration::from_millis(200);

#[derive(Debug, PartialEq)]
pub enum Ending {
    Exited(i32),
    TimedOut,
    Cancelled,
}

/// One stream of output: all of it while it's small, and past that the
/// last few caps' worth, with everything also in a file.
pub struct Output {
    kept: Vec<u8>,
    total: usize,
    newlines: usize,
    last: Option<u8>,
    file: Option<(PathBuf, File)>,
    spill_error: Option<String>,
}

impl Output {
    fn new() -> Self {
        Output {
            kept: Vec::new(),
            total: 0,
            newlines: 0,
            last: None,
            file: None,
            spill_error: None,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.total += chunk.len();
        self.newlines += chunk.iter().filter(|&&b| b == b'\n').count();
        self.last = chunk.last().copied();
        if self.total > MAX_BYTES && self.file.is_none() && self.spill_error.is_none() {
            match spill_file() {
                Ok((path, mut f)) => match f.write_all(&self.kept) {
                    Ok(()) => self.file = Some((path, f)),
                    Err(e) => self.spill_error = Some(e.to_string()),
                },
                Err(e) => self.spill_error = Some(e.to_string()),
            }
        }
        if let Some((_, f)) = &mut self.file
            && let Err(e) = f.write_all(chunk)
        {
            self.spill_error = Some(e.to_string());
            self.file = None;
        }
        self.kept.extend_from_slice(chunk);
        if self.total > MAX_BYTES && self.kept.len() > 4 * MAX_BYTES {
            self.kept.drain(..self.kept.len() - 2 * MAX_BYTES);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }

    /// The output as a model should see it: the tail, with a note saying
    /// what was cut and where the rest is.
    pub fn render(&self) -> String {
        let text = String::from_utf8_lossy(&self.kept);
        let total_lines = self.newlines + usize::from(self.last.is_some_and(|b| b != b'\n'));
        let t = truncate::tail(&text, MAX_LINES, MAX_BYTES);
        if t.by.is_none() && self.total == self.kept.len() {
            return t.content;
        }
        let rest = match (&self.file, &self.spill_error) {
            (Some((p, _)), _) => format!("Full output: {}", p.display()),
            (None, Some(e)) => format!("Could not save the full output: {e}"),
            // Cut by lines while still small, so `kept` is all of it.
            (None, None) => {
                match spill_file().and_then(|(p, mut f)| f.write_all(&self.kept).map(|()| p)) {
                    Ok(p) => format!("Full output: {}", p.display()),
                    Err(e) => format!("Could not save the full output: {e}"),
                }
            }
        };
        let first = total_lines.saturating_sub(t.output_lines) + 1;
        let note = if t.last_line_partial {
            format!(
                "Showing the last {} of line {total_lines}",
                truncate::size(t.output_bytes)
            )
        } else if t.by == Some(truncate::By::Lines) {
            format!("Showing lines {first}-{total_lines} of {total_lines}")
        } else {
            format!(
                "Showing lines {first}-{total_lines} of {total_lines} ({} limit)",
                truncate::size(MAX_BYTES)
            )
        };
        format!("{}\n\n[{note}. {rest}]", t.content)
    }
}

fn spill_file() -> std::io::Result<(PathBuf, File)> {
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!(
        "thumbs-bash-{}-{nanos}-{}.log",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    );
    let path = std::env::temp_dir().join(name);
    let f = File::create(&path)?;
    Ok((path, f))
}

pub struct Run {
    pub ending: Ending,
    /// stdout, plus stderr when the run merged them.
    pub out: Output,
    /// stderr when it was kept apart.
    pub err: Output,
}

pub struct Spec<'a> {
    pub command: &'a str,
    pub cwd: &'a Path,
    pub stdin: Option<Vec<u8>>,
    pub merge_stderr: bool,
    pub timeout: Option<Duration>,
    pub env: Vec<(&'static str, String)>,
}

async fn read_some<R: AsyncRead + Unpin>(
    r: &mut Option<R>,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    match r {
        Some(r) => r.read(buf).await,
        None => std::future::pending().await,
    }
}

fn kill_group(pid: Option<u32>) {
    if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
        // SAFETY: kill(2) takes no pointers; a negative pid names the process
        // group the child leads, which we created with process_group(0).
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
}

pub async fn run(spec: Spec<'_>, cancel: &CancellationToken) -> Result<Run, String> {
    if !spec.cwd.is_dir() {
        return Err(format!(
            "Working directory does not exist: {}",
            spec.cwd.display()
        ));
    }
    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(spec.command)
        .current_dir(spec.cwd)
        .stdin(if spec.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not start bash: {e}"))?;
    let pid = child.id();
    if let (Some(input), Some(mut stdin)) = (spec.stdin, child.stdin.take()) {
        tokio::spawn(async move {
            let _ = stdin.write_all(&input).await;
        });
    }
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut out = Output::new();
    let mut err = Output::new();
    let (mut b1, mut b2) = (vec![0u8; 16 * 1024], vec![0u8; 16 * 1024]);
    let deadline = spec.timeout.map(|t| Instant::now() + t);
    let mut exited: Option<(i32, Instant)> = None;
    let ending = loop {
        if let Some((code, _)) = exited
            && stdout.is_none()
            && stderr.is_none()
        {
            break Ending::Exited(code);
        }
        tokio::select! {
            n = read_some(&mut stdout, &mut b1) => match n {
                Ok(n) if n > 0 => out.push(&b1[..n]),
                _ => stdout = None,
            },
            n = read_some(&mut stderr, &mut b2) => match n {
                Ok(n) if n > 0 => if spec.merge_stderr { out.push(&b2[..n]) } else { err.push(&b2[..n]) },
                _ => stderr = None,
            },
            status = child.wait(), if exited.is_none() => {
                let code = match status {
                    Ok(s) => s.code().unwrap_or_else(|| {
                        use std::os::unix::process::ExitStatusExt;
                        128 + s.signal().unwrap_or(0)
                    }),
                    Err(_) => 1,
                };
                exited = Some((code, Instant::now() + AFTER_EXIT));
            },
            _ = async { sleep_until(exited.map(|e| e.1).unwrap_or_else(Instant::now)).await }, if exited.is_some() => {
                break Ending::Exited(exited.map_or(1, |e| e.0));
            },
            _ = async { sleep_until(deadline.unwrap_or_else(Instant::now)).await }, if deadline.is_some() => {
                break Ending::TimedOut;
            },
            _ = cancel.cancelled() => break Ending::Cancelled,
        }
    };
    if !matches!(ending, Ending::Exited(_)) {
        kill_group(pid);
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }
    Ok(Run { ending, out, err })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec<'a>(command: &'a str, cwd: &'a Path) -> Spec<'a> {
        Spec {
            command,
            cwd,
            stdin: None,
            merge_stderr: true,
            timeout: None,
            env: Vec::new(),
        }
    }

    #[tokio::test]
    async fn merges_streams_and_reports_exit() {
        let d = tempfile::tempdir().unwrap();
        let r = run(
            spec("echo out; echo err >&2; exit 3", d.path()),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(r.ending, Ending::Exited(3));
        let text = r.out.render();
        assert!(text.contains("out") && text.contains("err"), "{text}");
    }

    #[tokio::test]
    async fn keeps_streams_apart_and_feeds_stdin() {
        let d = tempfile::tempdir().unwrap();
        let mut s = spec("cat; echo oops >&2", d.path());
        s.merge_stderr = false;
        s.stdin = Some(b"{\"x\":1}".to_vec());
        let r = run(s, &CancellationToken::new()).await.unwrap();
        assert_eq!(r.out.render(), "{\"x\":1}");
        assert_eq!(r.err.render(), "oops\n");
    }

    #[tokio::test]
    async fn spills_big_output_and_keeps_the_tail() {
        let d = tempfile::tempdir().unwrap();
        let r = run(spec("seq 1 100000", d.path()), &CancellationToken::new())
            .await
            .unwrap();
        let text = r.out.render();
        assert!(
            text.contains("\n100000\n\n[Showing lines"),
            "{}",
            &text[text.len() - 200..]
        );
        let path = text
            .rsplit("Full output: ")
            .next()
            .unwrap()
            .trim_end_matches(']');
        let full = std::fs::read_to_string(path).unwrap();
        assert!(full.starts_with("1\n2\n") && full.ends_with("100000\n"));
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn does_not_wait_on_background_jobs_holding_the_pipes() {
        let d = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let r = run(
            spec("sleep 3 & echo done", d.path()),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(r.ending, Ending::Exited(0));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(r.out.render(), "done\n");
    }
}
