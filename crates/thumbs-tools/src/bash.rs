//! `bash`: one command through `bash -c` in the session's directory, with
//! stdout and stderr together in the order they came.  Too much of it keeps
//! its head and tail, or Pi's tail alone (`builtins.bash_output`).

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{BashOutput, Effect, Tool, ToolCx, ToolResult, ToolWords};
use thumbs_proto::ToolSpec;

use crate::shell::{self, Ending, Spec};
use crate::truncate::{CMD_HEAD_LINES, CMD_TAIL_LINES, MAX_BYTES, MAX_LINES};
use crate::{Args, builtin};

/// `default_timeout` applies when the model gives none.  Pi has no default,
/// and neither does `Bash::default()`; a bench runner may want one.
#[derive(Default)]
pub struct Bash {
    pub default_timeout: Option<Duration>,
    pub output: BashOutput,
    pub text: ToolWords,
}

#[async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        let kept = match self.output {
            BashOutput::HeadTail => {
                format!("its first {CMD_HEAD_LINES} and last {CMD_TAIL_LINES} lines")
            }
            BashOutput::Tail => format!("its last {MAX_LINES} lines or {}KB", MAX_BYTES / 1024),
        };
        builtin(
            "bash",
            &format!(
                "Run a bash command in the working directory and return its output, stdout and \
                 stderr together. Long output keeps {kept}, and the full output is saved to a \
                 file. A non-zero exit code is reported as an error. Give timeout in seconds for \
                 commands that might hang."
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
        let r = match self.text {
            ToolWords::Thumbs => self.run(&cx, input).await,
            ToolWords::Pi => self.run_pi(&cx, input).await,
        };
        match r {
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
            base: cx.host.session_env(&cx.session),
            output: self.output,
            pi: false,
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
        // `Effect::Ran` tells the loop's guards a command ran: it may have
        // changed files, and a nonzero exit or a hang (a test stuck in a
        // loop) says something about the code, not that the call was wrong.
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
            Ending::Cancelled => return Ok(ToolResult::err(with("Command aborted".into()))),
        }
        .with(Effect::Ran))
    }

    /// Pi's bash: its argument checks, and the output as it came, trailing
    /// newlines and all, with any status after a blank line.  A failed
    /// command with no output still says "(no output)" first, as Pi's does.
    async fn run_pi(&self, cx: &ToolCx, input: Value) -> Result<ToolResult, String> {
        let v = crate::pi::validate("bash", &crate::pi::BASH_ARGS, input)?;
        let command = v["command"].as_str().unwrap_or_default();
        let secs = v.get("timeout").and_then(Value::as_f64);
        let timeout = match secs {
            None => self.default_timeout,
            Some(t) if !t.is_finite() || t <= 0.0 => {
                return Err("Invalid timeout: must be a finite number of seconds".into());
            }
            Some(t) if t * 1000.0 > 2_147_483_647.0 => {
                return Err("Invalid timeout: maximum is 2147483.647 seconds".into());
            }
            Some(t) => Some(Duration::from_secs_f64(t)),
        };
        if cx.cancel.is_cancelled() {
            return Err("Command aborted".into());
        }
        if !cx.cwd.exists() {
            return Err(format!(
                "Working directory does not exist: {}\nCannot execute bash commands.",
                cx.cwd.display()
            ));
        }
        let spec = Spec {
            command,
            cwd: &cx.cwd,
            stdin: None,
            merge_stderr: true,
            timeout,
            env: vec![("THUMBS_SESSION", cx.session.clone())],
            base: cx.host.session_env(&cx.session),
            output: self.output,
            pi: true,
        };
        let run = shell::run(spec, &cx.cancel).await?;
        let text = run.out.render();
        let with = |status: String| {
            if text.is_empty() {
                status
            } else {
                format!("{text}\n\n{status}")
            }
        };
        let shown = if text.is_empty() {
            "(no output)"
        } else {
            text.as_str()
        };
        Ok(match run.ending {
            Ending::Exited(0) => ToolResult::ok(shown.to_string()),
            Ending::Exited(code) => {
                ToolResult::err(format!("{shown}\n\nCommand exited with code {code}"))
            }
            Ending::TimedOut => ToolResult::err(with(format!(
                "Command timed out after {} seconds",
                crate::pi::js_num(secs.or(timeout.map(|t| t.as_secs_f64())).unwrap_or(0.0))
            ))),
            Ending::Cancelled => return Ok(ToolResult::err(with("Command aborted".into()))),
        }
        .with(Effect::Ran))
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
        assert_eq!(r.effect, Effect::Ran, "it may have changed files");
        let r = Bash::default()
            .call(cx(d.path()), json!({"command": "echo nope >&2; exit 2"}))
            .await;
        assert!(!r.ok);
        assert_eq!(r.content, "nope\n\nCommand exited with code 2");
        assert_eq!(r.effect, Effect::Ran);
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
        assert_eq!(r.effect, Effect::Ran, "a hang is news about the code");
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(!marker.exists(), "a child outlived the timeout");
    }

    #[tokio::test]
    async fn default_timeout_applies_when_none_is_given() {
        let d = tempfile::tempdir().unwrap();
        let bash = Bash {
            default_timeout: Some(Duration::from_millis(300)),
            ..Default::default()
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
    async fn long_output_keeps_the_head_and_the_tail() {
        let d = tempfile::tempdir().unwrap();
        let r = Bash::default()
            .call(cx(d.path()), json!({"command": "seq 1 3000"}))
            .await;
        assert!(r.ok);
        let (head, rest) = r.content.split_once("\n\n[").unwrap();
        let (note, tail) = rest.split_once("]\n\n").unwrap();
        assert_eq!(head.lines().count(), CMD_HEAD_LINES);
        assert!(head.starts_with("1\n2\n"), "{head}");
        assert_eq!(tail.lines().count(), CMD_TAIL_LINES);
        assert!(tail.ends_with("\n3000"), "{tail}");
        assert!(note.starts_with("2900 lines cut, of 3000"), "{note}");
        let path = note.rsplit("Full output: ").next().unwrap();
        let full = std::fs::read_to_string(path).unwrap();
        assert!(full.ends_with("2999\n3000\n"));
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn tail_mode_keeps_pis_last_lines_and_says_so_as_pi_does() {
        let d = tempfile::tempdir().unwrap();
        let bash = Bash {
            output: BashOutput::Tail,
            ..Default::default()
        };
        assert!(bash.spec().description.contains("last 2000 lines or 50KB"));
        let r = bash
            .call(cx(d.path()), json!({"command": "seq 1 300"}))
            .await;
        assert_eq!(
            r.content.lines().count(),
            300,
            "under Pi's caps, nothing is cut"
        );
        let r = bash
            .call(cx(d.path()), json!({"command": "seq 1 3000"}))
            .await;
        let (body, note) = r.content.rsplit_once("\n\n").unwrap();
        assert_eq!(body.lines().count(), MAX_LINES);
        assert!(
            body.starts_with("1001\n") && body.ends_with("\n3000"),
            "{body}"
        );
        assert!(
            note.starts_with("[Showing lines 1001-3000 of 3000. Full output: "),
            "{note}"
        );
        let path = note
            .trim_end_matches(']')
            .rsplit("Full output: ")
            .next()
            .unwrap();
        assert!(
            std::fs::read_to_string(path)
                .unwrap()
                .ends_with("2999\n3000\n")
        );
        std::fs::remove_file(path).unwrap();
        let r = bash
            .call(
                cx(d.path()),
                json!({"command": "seq -f %050g 1 3000; exit 1"}),
            )
            .await;
        assert!(!r.ok);
        assert!(
            r.content.contains("of 3000 (50.0KB limit). Full output: ")
                && r.content.ends_with("]\n\nCommand exited with code 1"),
            "{}",
            &r.content[r.content.len() - 200..]
        );
        let path = r.content.rsplit("Full output: ").next().unwrap();
        std::fs::remove_file(path.split(']').next().unwrap()).unwrap();
    }

    fn pi() -> Bash {
        Bash {
            output: BashOutput::Tail,
            text: ToolWords::Pi,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn pi_words_keep_trailing_newlines_and_say_no_output() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a"), "").unwrap();
        let r = pi().call(cx(d.path()), json!({"command": "ls"})).await;
        assert_eq!((r.ok, r.content.as_str()), (true, "a\n"));
        let r = pi()
            .call(cx(d.path()), json!({"command": "printf 'x\\n\\n'; exit 1"}))
            .await;
        assert_eq!(r.content, "x\n\n\n\nCommand exited with code 1");
        let r = pi().call(cx(d.path()), json!({"command": "exit 2"})).await;
        assert_eq!(r.content, "(no output)\n\nCommand exited with code 2");
        assert_eq!(r.effect, Effect::Ran);
        let r = pi().call(cx(d.path()), json!({"command": "true"})).await;
        assert_eq!((r.ok, r.content.as_str()), (true, "(no output)"));
        let r = pi()
            .call(
                cx(d.path()),
                json!({"command": "echo a; sleep 5", "timeout": "0.3"}),
            )
            .await;
        assert_eq!(r.content, "a\n\n\nCommand timed out after 0.3 seconds");
    }

    #[tokio::test]
    async fn pi_words_check_arguments_as_pi_does() {
        let d = tempfile::tempdir().unwrap();
        let r = pi().call(cx(d.path()), json!({"timeout": 1})).await;
        assert_eq!(
            r.content,
            "Validation failed for tool \"bash\":\n  - command: missing\n\nReceived arguments:\n{\n  \"timeout\": 1\n}"
        );
        assert_eq!(r.effect, Effect::None);
        let r = pi()
            .call(cx(d.path()), json!({"command": "true", "timeout": 0}))
            .await;
        assert_eq!(
            r.content,
            "Invalid timeout: must be a finite number of seconds"
        );
        let r = pi()
            .call(cx(d.path()), json!({"command": "true", "timeout": 3e6}))
            .await;
        assert_eq!(r.content, "Invalid timeout: maximum is 2147483.647 seconds");
        let r = pi()
            .call(cx(&d.path().join("gone")), json!({"command": "true"}))
            .await;
        assert!(
            r.content.ends_with("gone\nCannot execute bash commands."),
            "{}",
            r.content
        );
    }

    #[tokio::test]
    async fn rejects_bad_input() {
        let d = tempfile::tempdir().unwrap();
        let r = Bash::default().call(cx(d.path()), json!({})).await;
        assert!(!r.ok && r.content.contains("`command`"));
        assert_eq!(r.effect, Effect::None);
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
