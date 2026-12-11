//! `CommandTool`: a tool whose body is a shell command, for
//! `ToolSource::Command`.  The input arrives as JSON on stdin and stdout is
//! the result, so a tool can be written in one line of bash by an agent
//! mid-task (rule 8) or by a client through `tools.put`.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;

use crate::shell::{self, Ending, Spec};

/// A command tool that hangs would hold its turn forever, and nobody wrote a
/// timeout into a one-line tool, so it gets this one.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

pub struct CommandTool {
    spec: ToolSpec,
    command: String,
    timeout: Duration,
}

impl CommandTool {
    pub fn new(spec: ToolSpec, command: String) -> Self {
        CommandTool {
            spec,
            command,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn command(&self) -> &str {
        &self.command
    }
}

#[async_trait]
impl Tool for CommandTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn source(&self) -> Option<(String, String)> {
        Some(("sh".into(), self.command.clone()))
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let spec = Spec {
            command: &self.command,
            cwd: &cx.cwd,
            stdin: Some(serde_json::to_vec(&input).unwrap_or_default()),
            merge_stderr: false,
            timeout: Some(self.timeout),
            env: vec![
                ("THUMBS_SESSION", cx.session.clone()),
                ("THUMBS_TOOL", self.spec.name.clone()),
            ],
            base: cx.host.session_env(&cx.session),
            output: thumbs_core::BashOutput::HeadTail,
            pi: false,
        };
        let run = match shell::run(spec, &cx.cancel).await {
            Ok(r) => r,
            Err(e) => return ToolResult::err(e),
        };
        let out = run.out.render();
        let failed = |status: String| {
            let mut parts: Vec<String> = Vec::new();
            for (label, o) in [("stdout", &run.out), ("stderr", &run.err)] {
                if !o.is_empty() {
                    parts.push(format!("{label}:\n{}", o.render().trim_end()));
                }
            }
            parts.push(status);
            ToolResult::err(parts.join("\n\n"))
        };
        match run.ending {
            Ending::Exited(0) => ToolResult::ok(out.trim_end_matches('\n')),
            Ending::Exited(code) => {
                failed(format!("Tool `{}` exited with code {code}", self.spec.name))
            }
            Ending::TimedOut => failed(format!(
                "Tool `{}` timed out after {} seconds",
                self.spec.name,
                self.timeout.as_secs_f64()
            )),
            Ending::Cancelled => failed("Tool call aborted".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::cx;
    use serde_json::json;

    fn spec(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: "test tool".into(),
            input_schema: json!({"type": "object"}),
            version: 1,
            source: "script".into(),
            domains: Vec::new(),
            chest: None,
            keywords: String::new(),
        }
    }

    #[tokio::test]
    async fn input_on_stdin_and_stdout_is_the_result() {
        let d = tempfile::tempdir().unwrap();
        let t = CommandTool::new(spec("echoer"), "cat; echo; echo $THUMBS_TOOL".into());
        assert_eq!(t.spec(), spec("echoer"));
        let r = t.call(cx(d.path()), json!({"a": 1})).await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(r.content, "{\"a\":1}\nechoer");
    }

    #[tokio::test]
    async fn stderr_is_hidden_on_success_and_shown_on_failure() {
        let d = tempfile::tempdir().unwrap();
        let t = CommandTool::new(spec("t"), "echo fine; echo noise >&2".into());
        assert_eq!(t.call(cx(d.path()), json!({})).await.content, "fine");
        let t = CommandTool::new(spec("t"), "echo partial; echo broke >&2; exit 4".into());
        let r = t.call(cx(d.path()), json!({})).await;
        assert!(!r.ok);
        assert_eq!(
            r.content,
            "stdout:\npartial\n\nstderr:\nbroke\n\nTool `t` exited with code 4"
        );
    }

    #[tokio::test]
    async fn runs_in_cwd_and_times_out() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("here"), "").unwrap();
        let t = CommandTool::new(spec("t"), "ls".into());
        assert_eq!(t.call(cx(d.path()), json!({})).await.content, "here");
        let t = CommandTool::new(spec("slow"), "sleep 10".into())
            .with_timeout(Duration::from_millis(200));
        let r = t.call(cx(d.path()), json!({})).await;
        assert_eq!(
            (r.ok, r.content.as_str()),
            (false, "Tool `slow` timed out after 0.2 seconds")
        );
    }
}
