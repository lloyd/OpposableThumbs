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

use thumbs_core::BashOutput;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::truncate::{
    self, By, CMD_HEAD_BYTES, CMD_HEAD_LINES, CMD_TAIL_BYTES, CMD_TAIL_LINES, MAX_BYTES, MAX_LINES,
};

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
/// start and the last few caps' worth, with everything also in a file.
pub struct Output {
    mode: BashOutput,
    /// `builtins.text = "pi"`: Pi's words and temp file names in the note.
    pi: bool,
    head: Vec<u8>,
    kept: Vec<u8>,
    total: usize,
    newlines: usize,
    last: Option<u8>,
    /// Bytes since the last newline, over the whole stream, not just what
    /// `kept` still holds: Pi sizes a cut last line by all of it.
    open_line: usize,
    file: Option<(PathBuf, File)>,
    spill_error: Option<String>,
}

impl Output {
    fn new(mode: BashOutput, pi: bool) -> Self {
        Output {
            mode,
            pi,
            head: Vec::new(),
            kept: Vec::new(),
            total: 0,
            newlines: 0,
            last: None,
            open_line: 0,
            file: None,
            spill_error: None,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        // One byte past the cap, so a line cut off here can't pass for whole.
        let room = (CMD_HEAD_BYTES + 1).saturating_sub(self.head.len());
        self.head.extend_from_slice(&chunk[..room.min(chunk.len())]);
        self.total += chunk.len();
        self.newlines += chunk.iter().filter(|&&b| b == b'\n').count();
        self.last = chunk.last().copied();
        self.open_line = match chunk.iter().rposition(|&b| b == b'\n') {
            Some(i) => chunk.len() - i - 1,
            None => self.open_line + chunk.len(),
        };
        if self.total > self.shown_at_most() && self.file.is_none() && self.spill_error.is_none() {
            match spill_file(self.pi) {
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

    /// Bytes past which output is always cut, so it goes to a file too.
    fn shown_at_most(&self) -> usize {
        match self.mode {
            BashOutput::HeadTail => CMD_HEAD_BYTES + CMD_TAIL_BYTES,
            BashOutput::Tail => MAX_BYTES,
        }
    }

    fn total_lines(&self) -> usize {
        self.newlines + usize::from(self.last.is_some_and(|b| b != b'\n'))
    }

    /// Where the whole output is, for the note on a cut.
    fn rest(&self) -> String {
        match (&self.file, &self.spill_error) {
            (Some((p, _)), _) => format!("Full output: {}", p.display()),
            (None, Some(e)) => format!("Could not save the full output: {e}"),
            // Cut while still small, so `kept` is all of it.
            (None, None) => {
                match spill_file(self.pi).and_then(|(p, mut f)| f.write_all(&self.kept).map(|()| p))
                {
                    Ok(p) => format!("Full output: {}", p.display()),
                    Err(e) => format!("Could not save the full output: {e}"),
                }
            }
        }
    }

    /// The output as a model should see it, cut the way `mode` says.
    pub fn render(&self) -> String {
        match self.mode {
            BashOutput::HeadTail => self.head_tail(),
            BashOutput::Tail => self.tail(),
        }
    }

    /// The head and the tail, with a note between them saying what was cut
    /// and where the rest is.
    fn head_tail(&self) -> String {
        let text = String::from_utf8_lossy(&self.kept);
        let total_lines = self.total_lines();
        let all_kept = self.total == self.kept.len();
        if all_kept
            && total_lines <= CMD_HEAD_LINES + CMD_TAIL_LINES
            && self.total <= CMD_HEAD_BYTES + CMD_TAIL_BYTES
        {
            return text.into_owned();
        }
        let rest = self.rest();
        let head = truncate::head(
            &String::from_utf8_lossy(&self.head),
            CMD_HEAD_LINES,
            CMD_HEAD_BYTES,
        );
        let tail = truncate::tail(&text, CMD_TAIL_LINES, CMD_TAIL_BYTES);
        let shown = head.output_lines + tail.output_lines;
        if shown >= total_lines || head.output_lines == 0 {
            // A few very long lines: the end alone says the most.
            let t = truncate::tail(&text, usize::MAX, CMD_HEAD_BYTES + CMD_TAIL_BYTES);
            return format!(
                "[Showing the last {} of {}. {rest}]\n\n{}",
                truncate::size(t.output_bytes),
                truncate::size(self.total),
                t.content
            );
        }
        format!(
            "{}\n\n[{} lines cut, of {total_lines} ({} in all). {rest}]\n\n{}",
            head.content,
            total_lines - shown,
            truncate::size(self.total),
            tail.content
        )
    }

    /// Pi's cut, notes worded as Pi words them: the last lines, then what
    /// was shown and where the rest is.
    fn tail(&self) -> String {
        let text = String::from_utf8_lossy(&self.kept);
        let t = truncate::tail(&text, MAX_LINES, MAX_BYTES);
        if t.by.is_none() && self.total == self.kept.len() {
            return text.into_owned();
        }
        let rest = self.rest();
        let total = self.total_lines();
        let start = total + 1 - t.output_lines.min(total);
        let size = if self.pi {
            crate::pi::size
        } else {
            truncate::size
        };
        let note = if t.last_line_partial {
            // Pi sizes the line still open when output stopped, which is
            // nothing at all when the output ends in a newline.
            let line = if self.pi {
                self.open_line
            } else {
                text.trim_end_matches('\n')
                    .rsplit('\n')
                    .next()
                    .unwrap_or("")
                    .len()
            };
            format!(
                "[Showing last {} of line {start} (line is {}). {rest}]",
                size(t.output_bytes),
                size(line)
            )
        } else if t.by == Some(By::Lines) {
            format!("[Showing lines {start}-{total} of {total}. {rest}]")
        } else {
            format!(
                "[Showing lines {start}-{total} of {total} ({} limit). {rest}]",
                size(MAX_BYTES)
            )
        };
        format!("{}\n\n{note}", t.content)
    }
}

/// A new file for the whole output.  Pi names its own `pi-bash-` and 16
/// hex digits, which a pi-equiv session copies so its notes read the same.
fn spill_file(pi: bool) -> std::io::Result<(PathBuf, File)> {
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = N.fetch_add(1, Ordering::Relaxed);
    let name = if pi {
        let mixed = (nanos as u64) ^ (u64::from(std::process::id()) << 40) ^ n.rotate_left(20);
        format!("pi-bash-{mixed:016x}.log")
    } else {
        format!("thumbs-bash-{}-{nanos}-{n}.log", std::process::id())
    };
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
    /// The client's whole environment, in place of the node's, before `env`.
    pub base: Option<std::sync::Arc<std::collections::BTreeMap<String, String>>>,
    pub output: BashOutput,
    /// `builtins.text = "pi"`.
    pub pi: bool,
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
    if let Some(base) = &spec.base {
        cmd.env_clear().envs(base.iter());
    }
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
    let mut out = Output::new(spec.output, spec.pi);
    let mut err = Output::new(spec.output, spec.pi);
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
            base: None,
            output: BashOutput::HeadTail,
            pi: false,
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
    async fn spills_big_output_and_keeps_the_head_and_tail() {
        let d = tempfile::tempdir().unwrap();
        let r = run(spec("seq 1 100000", d.path()), &CancellationToken::new())
            .await
            .unwrap();
        let text = r.out.render();
        assert!(text.starts_with("1\n2\n"), "{}", &text[..50]);
        assert!(text.ends_with("\n100000"), "{}", &text[text.len() - 50..]);
        let path = text
            .split("Full output: ")
            .nth(1)
            .unwrap()
            .split(']')
            .next()
            .unwrap();
        let full = std::fs::read_to_string(path).unwrap();
        assert!(full.starts_with("1\n2\n") && full.ends_with("100000\n"));
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn a_few_huge_lines_show_their_end() {
        let d = tempfile::tempdir().unwrap();
        let r = run(
            spec(
                "head -c 20000 /dev/zero | tr '\\0' a; echo; echo end",
                d.path(),
            ),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let text = r.out.render();
        assert!(
            text.starts_with("[Showing the last 3B of 19.5KB."),
            "{}",
            &text[..80]
        );
        assert!(text.ends_with("]\n\nend"), "{}", &text[text.len() - 20..]);
        let path = text
            .split("Full output: ")
            .nth(1)
            .unwrap()
            .split(']')
            .next()
            .unwrap();
        std::fs::remove_file(path).unwrap();
    }

    /// The note after a Pi-worded cut, with the file it names removed.
    async fn pi_note(command: &str) -> String {
        let d = tempfile::tempdir().unwrap();
        let mut s = spec(command, d.path());
        s.output = BashOutput::Tail;
        s.pi = true;
        let text = run(s, &CancellationToken::new())
            .await
            .unwrap()
            .out
            .render();
        let note = text.rsplit("\n\n").next().unwrap().to_string();
        let path = note
            .split("Full output: ")
            .nth(1)
            .unwrap()
            .trim_end_matches(']');
        std::fs::remove_file(path).unwrap();
        note
    }

    #[tokio::test]
    async fn pi_notes_size_the_whole_open_line_and_name_the_file_as_pi_does() {
        let a = |n: usize| format!("head -c {n} /dev/zero | tr '\\0' a");
        let note = pi_note(&a(60_000)).await;
        assert!(
            note.starts_with("[Showing last 50.0KB of line 1 (line is 58.6KB). Full output: "),
            "{note}"
        );
        let name = note.rsplit('/').next().unwrap();
        assert_eq!(name.len(), "pi-bash-.log]".len() + 16, "{name}");
        assert!(
            name.starts_with("pi-bash-") && name.ends_with(".log]"),
            "{name}"
        );
        // Longer than thumbs keeps in memory, so only a running count has it.
        let note = pi_note(&a(300_000)).await;
        assert!(note.contains("(line is 293.0KB)"), "{note}");
        let note = pi_note(&format!("{}; echo", a(60_000))).await;
        assert!(note.contains("of line 1 (line is 0B)"), "{note}");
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
