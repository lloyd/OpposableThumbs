//! `bash`: one command through `bash -c` in the session's directory, with
//! stdout and stderr together in the order they came, and the tail kept when
//! there's too much of it, as in Pi.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;

use crate::shell::{self, Ending, Spec};
use crate::truncate::{MAX_BYTES, MAX_LINES};
use crate::{Args, builtin};

/// `default_timeout` applies when the model gives none.  Pi has no default,
/// and neither does `Bash::default()`; a bench runner may want one.
#[derive(Default)]
pub struct Bash {
    pub default_timeout: Option<Duration>,
}

#[async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        builtin(
            "bash",
            &format!(
                "Run a bash command in the working directory and return its output, stdout and \
                 stderr together. Output past {MAX_LINES} lines or {}KB keeps only the end, and \
                 the full output is saved to a file. A non-zero exit code is reported as an \
                 error. Give timeout in seconds for commands that might hang.",
                MAX_BYTES / 1024
            ),
            json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "The bash command to run"},
                    "timeout": {"type": "number", "description": "Seconds before the command is killed (no limit by default)"}
                },
                "required": ["command"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        match self.run(&cx, input).await {
            Ok(r) => r,
            Err(e) => ToolResult::err(e),
        }
    }
}

impl Bash {
    async fn run(&self, cx: &ToolCx, input: Value) -> Result<ToolResult, String> {
        let args = Args::new(input)?;
        let command = args.str("command")?;
        let timeout = match args.opt_f64("timeout")? {
            None => self.default_timeout,
            Some(t) if t.is_finite() && t > 0.0 && t < 1e9 => Some(Duration::from_secs_f64(t)),
            Some(_) => return Err("timeout must be a positive number of seconds".into()),
        };
        if cx.cancel.is_cancelled() {
            return Err("Command aborted".into());
        }
        let spec = Spec {
            command,
            cwd: &cx.cwd,
            stdin: None,
            merge_stderr: true,
            timeout,
            env: vec![("THUMBS_SESSION", cx.session.clone())],
        };
        let run = shell::run(spec, &cx.cancel).await?;
        let rendered = run.out.render();
        let text = rendered.trim_end_matches('\n');
        let with = |status: String| {
            if text.is_empty() {
                status
            } else {
                format!("{text}\n\n{status}")
            }
        };
        Ok(match run.ending {
            Ending::Exited(0) if run.out.is_empty() => ToolResult::ok("(no output)"),
            Ending::Exited(0) => ToolResult::ok(text.to_string()),
            Ending::Exited(code) => {
                ToolResult::err(with(format!("Command exited with code {code}")))
            }
            Ending::TimedOut => ToolResult::err(with(format!(
                "Command timed out after {} seconds",
                timeout.map_or(0.0, |t| t.as_secs_f64())
            ))),
            Ending::Cancelled => ToolResult::err(with("Command aborted".into())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::cx;
    use std::time::Instant;

    #[tokio::test]
    async fn runs_in_cwd_and_returns_output() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("hello.txt"), "hi").unwrap();
        let r = Bash::default()
            .call(cx(d.path()), json!({"command": "ls; echo $THUMBS_SESSION"}))
            .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(r.content, "hello.txt\ns1");
    }

    #[tokio::test]
    async fn empty_output_and_nonzero_exit() {
        let d = tempfile::tempdir().unwrap();
        let r = Bash::default()
            .call(cx(d.path()), json!({"command": "true"}))
            .await;
        assert_eq!((r.ok, r.content.as_str()), (true, "(no output)"));
        let r = Bash::default()
            .call(cx(d.path()), json!({"command": "echo nope >&2; exit 2"}))
            .await;
        assert!(!r.ok);
        assert_eq!(r.content, "nope\n\nCommand exited with code 2");
        let r = Bash::default()
            .call(cx(d.path()), json!({"command": "exit 1"}))
            .await;
        assert_eq!(r.content, "Command exited with code 1");
    }

    #[tokio::test]
    async fn timeout_kills_the_whole_group() {
        let d = tempfile::tempdir().unwrap();
        let marker = d.path().join("survived");
        let cmd = format!(
            "echo start; (sleep 2; touch {}) & sleep 30",
            marker.display()
        );
        let started = Instant::now();
        let r = Bash::default()
            .call(cx(d.path()), json!({"command": cmd, "timeout": "0.5"}))
            .await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!r.ok);
        assert_eq!(r.content, "start\n\nCommand timed out after 0.5 seconds");
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(!marker.exists(), "a child outlived the timeout");
    }

    #[tokio::test]
    async fn default_timeout_applies_when_none_is_given() {
        let d = tempfile::tempdir().unwrap();
        let bash = Bash {
            default_timeout: Some(Duration::from_millis(300)),
        };
        let r = bash
            .call(cx(d.path()), json!({"command": "sleep 10"}))
            .await;
        assert!(
            r.content.contains("timed out after 0.3 seconds"),
            "{}",
            r.content
        );
    }

    #[tokio::test]
    async fn cancel_stops_the_command() {
        let d = tempfile::tempdir().unwrap();
        let c = cx(d.path());
        let token = c.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            token.cancel();
        });
        let started = Instant::now();
        let r = Bash::default()
            .call(c, json!({"command": "echo going; sleep 30"}))
            .await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            (r.ok, r.content.as_str()),
            (false, "going\n\nCommand aborted")
        );
    }

    #[tokio::test]
    async fn long_output_keeps_the_tail() {
        let d = tempfile::tempdir().unwrap();
        let r = Bash::default()
            .call(cx(d.path()), json!({"command": "seq 1 3000"}))
            .await;
        assert!(r.ok);
        assert!(r.content.starts_with("1001\n"), "{}", &r.content[..20]);
        assert!(
            r.content
                .contains("3000\n\n[Showing lines 1001-3000 of 3000. Full output: "),
            "{}",
            r.content
        );
        let path = r
            .content
            .rsplit("Full output: ")
            .next()
            .unwrap()
            .trim_end_matches(']');
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn rejects_bad_input() {
        let d = tempfile::tempdir().unwrap();
        let r = Bash::default().call(cx(d.path()), json!({})).await;
        assert!(!r.ok && r.content.contains("`command`"));
        let r = Bash::default()
            .call(cx(d.path()), json!({"command": "true", "timeout": -1}))
            .await;
        assert!(!r.ok && r.content.contains("timeout"));
        let r = Bash::default()
            .call(cx(&d.path().join("gone")), json!({"command": "true"}))
            .await;
        assert!(
            !r.ok && r.content.contains("does not exist"),
            "{}",
            r.content
        );
    }
}
