//! MCP's stdio transport: the server is a child process, JSON-RPC runs over
//! its stdin and stdout, and its stderr is kept apart so a chatty server's
//! logs never reach the protocol stream.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{oneshot, watch};

use crate::McpServerConfig;
use crate::rpc::{Closed, LineClient};

/// Enough stderr to show why a server died, without growing forever.
const STDERR_KEEP: usize = 8 * 1024;

/// The tail of a server's stderr, shared between the task that reads it and
/// whoever needs to explain a failure.
#[derive(Clone, Default)]
pub(crate) struct StderrTail(Arc<Mutex<VecDeque<u8>>>);

impl StderrTail {
    fn push(&self, bytes: &[u8]) {
        let mut buf = self.0.lock().unwrap();
        buf.extend(bytes);
        let extra = buf.len().saturating_sub(STDERR_KEEP);
        buf.drain(..extra);
    }

    pub(crate) fn text(&self) -> String {
        let buf = self.0.lock().unwrap();
        let (a, b) = buf.as_slices();
        String::from_utf8_lossy(&[a, b].concat()).trim().to_string()
    }
}

pub(crate) fn spawn(cfg: &McpServerConfig) -> Result<(LineClient, StderrTail)> {
    let shown = std::iter::once(cfg.command.as_str())
        .chain(cfg.args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    let mut child = Command::new(&cfg.command)
        .args(&cfg.args)
        .envs(&cfg.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| {
            format!(
                "could not start MCP server '{}' with `{shown}`: check that the command is installed and on PATH",
                cfg.name
            )
        })?;
    let stdin = child.stdin.take().expect("stdin is piped");
    let stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");

    let tail = StderrTail::default();
    let stderr_task = {
        let tail = tail.clone();
        tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                tail.push(&chunk[..n]);
            }
        })
    };

    let (status_tx, mut status_rx) = watch::channel(None::<String>);
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        tokio::select! {
            status = child.wait() => {
                let status = status.map(|s| s.to_string()).unwrap_or_else(|e| format!("unknown status ({e})"));
                status_tx.send_replace(Some(status));
            }
            _ = stop_rx => {
                // Its stdin is closed by now, which is how MCP asks a stdio
                // server to exit.  Give it a moment before killing it.
                if tokio::time::timeout(Duration::from_secs(1), child.wait()).await.is_err() {
                    let _ = child.kill().await;
                }
            }
        }
    });

    let name = cfg.name.clone();
    let tail_for_close = tail.clone();
    let closed: Closed = Box::pin(async move {
        let status =
            tokio::time::timeout(Duration::from_secs(2), status_rx.wait_for(Option::is_some))
                .await
                .ok()
                .and_then(|r| r.ok().and_then(|s| s.clone()));
        let _ = tokio::time::timeout(Duration::from_millis(500), stderr_task).await;
        let mut why = match status {
            Some(status) => format!("exited ({status})"),
            None => "closed its stdout".to_string(),
        };
        let err = tail_for_close.text();
        if !err.is_empty() {
            why.push_str(&format!(
                "; its stderr ends with: {}",
                last_chars(&err, 600)
            ));
        }
        why.push_str(&format!(
            ". Check that `{shown}` runs on its own, then reconnect the '{name}' server"
        ));
        why
    });

    let client = LineClient::new(
        &cfg.name,
        stdout,
        stdin,
        Some(closed),
        Some(Box::new(stop_tx)),
    );
    Ok((client, tail))
}

fn last_chars(s: &str, n: usize) -> &str {
    let count = s.chars().count();
    if count <= n {
        return s;
    }
    let (at, _) = s.char_indices().nth(count - n).expect("index is in range");
    &s[at..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_tail_keeps_the_end() {
        let t = StderrTail::default();
        t.push(&vec![b'a'; STDERR_KEEP]);
        t.push(b"the end");
        let text = t.text();
        assert_eq!(text.len(), STDERR_KEEP);
        assert!(text.ends_with("the end"));
    }

    #[test]
    fn last_chars_respects_char_boundaries() {
        assert_eq!(last_chars("héllo", 3), "llo");
        assert_eq!(last_chars("hé", 5), "hé");
    }
}
