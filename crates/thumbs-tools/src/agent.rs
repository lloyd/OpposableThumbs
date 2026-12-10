//! Subagents (rule 13) and live tool edits (rule 8), through the node's `Host`.

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::{SessionState, ToolSource, ToolSpec};

use crate::{Args, builtin, finish};

pub struct AgentSpawn;

#[async_trait]
impl Tool for AgentSpawn {
    fn spec(&self) -> ToolSpec {
        builtin(
            "agent_spawn",
            "Start a subagent: a new session on this node that works on a task by itself. \
             Its messages come back to you in your inbox. Use agent_send to talk to it and \
             agent_list to see how it's doing.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "A short name to reach it by, such as tests or docs"},
                    "task": {"type": "string", "description": "What it should do, with everything it needs to know"},
                    "tools": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Tool names it starts with (the node's default set if left out)"
                    },
                    "budget": {
                        "type": "object",
                        "description": "What it may spend over its life; it stops and closes when any runs out. turns = 1 for one reply.",
                        "properties": {
                            "turns": {"type": "integer"},
                            "steps": {"type": "integer", "description": "Model calls"},
                            "tokens": {"type": "integer"},
                            "minutes": {"type": "number"}
                        }
                    }
                },
                "required": ["name", "task"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        finish(spawn(&cx, input).await)
    }
}

async fn spawn(cx: &ToolCx, input: Value) -> Result<String, String> {
    let args = Args::new(input)?;
    let name = args.str("name")?.trim();
    let task = args.str("task")?;
    if name.is_empty() || name.chars().any(char::is_whitespace) {
        return Err("name must be one short word with no spaces, such as tests".into());
    }
    let mut config = serde_json::Map::new();
    match args.get("tools") {
        None => {}
        Some(Value::Array(list)) if list.iter().all(Value::is_string) => {
            config.insert("tools".into(), json!({"start": list}));
        }
        Some(_) => return Err("tools must be a list of tool names".into()),
    }
    match args.get("budget") {
        None => {}
        Some(Value::Object(b)) => {
            for (k, v) in b {
                if !["turns", "steps", "tokens", "minutes"].contains(&k.as_str()) {
                    return Err(format!(
                        "budget takes turns, steps, tokens and minutes, not {k}"
                    ));
                }
                let ok = if k == "minutes" {
                    v.as_f64().is_some_and(|n| n > 0.0)
                } else {
                    v.as_u64().is_some_and(|n| n > 0)
                };
                if !ok {
                    return Err(format!("budget {k} must be a number above 0"));
                }
            }
            config.insert("budget".into(), Value::Object(b.clone()));
        }
        Some(_) => return Err("budget must be an object, such as {\"turns\": 1}".into()),
    }
    let config = (!config.is_empty()).then_some(Value::Object(config));
    let id = cx
        .host
        .spawn_agent(&cx.session, name, task, config)
        .await
        .map_err(|e| format!("Could not start agent {name}: {e}"))?;
    Ok(format!(
        "Started agent {name} (session {id}). It's working on the task now, and its messages \
         will arrive in your inbox."
    ))
}

pub struct AgentStop;

#[async_trait]
impl Tool for AgentStop {
    fn spec(&self) -> ToolSpec {
        builtin(
            "agent_stop",
            "Stop a subagent you started and close it, mid-call if need be. It sends nothing \
             more, and its trace stays. Agents it started are closed too.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The agent's name or session id"}
                },
                "required": ["name"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let name = input["name"].as_str().unwrap_or("").trim();
        match cx.host.stop_agent(&cx.session, name).await {
            Ok(id) => ToolResult::ok(format!("Stopped and closed {name} (session {id}).")),
            Err(e) => ToolResult::err(e.to_string()),
        }
    }
}

pub struct AgentList;

#[async_trait]
impl Tool for AgentList {
    fn spec(&self) -> ToolSpec {
        builtin(
            "agent_list",
            "List the other sessions on this node, the subagents you started first, with \
             whether each is working or idle.",
            json!({"type": "object", "properties": {}}),
        )
    }

    async fn call(&self, cx: ToolCx, _input: Value) -> ToolResult {
        let mut sessions: Vec<_> = cx
            .host
            .sessions()
            .into_iter()
            .filter(|s| s.id != cx.session)
            .collect();
        if sessions.is_empty() {
            return ToolResult::ok("No other sessions. Start a subagent with agent_spawn.");
        }
        sessions.sort_by_key(|s| s.parent.as_deref() != Some(cx.session.as_str()));
        let lines: Vec<String> = sessions
            .iter()
            .map(|s| {
                let state = match s.state {
                    SessionState::Idle => "idle",
                    SessionState::Working => "working",
                };
                let mine = if s.parent.as_deref() == Some(cx.session.as_str()) {
                    ", yours"
                } else {
                    ""
                };
                match &s.name {
                    Some(n) => format!("{n}: {state} (session {}{mine})", s.id),
                    None => format!("{}: {state}{mine}", s.id),
                }
            })
            .collect();
        ToolResult::ok(lines.join("\n"))
    }
}

pub struct AgentSend;

#[async_trait]
impl Tool for AgentSend {
    fn spec(&self) -> ToolSpec {
        builtin(
            "agent_send",
            "Send a message to a subagent or another session. It lands in their inbox and \
             they see it before their next step. Replies come back to your inbox.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The agent's name or session id"},
                    "text": {"type": "string", "description": "The message"}
                },
                "required": ["name", "text"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        finish(send(&cx, input).await)
    }
}

async fn send(cx: &ToolCx, input: Value) -> Result<String, String> {
    let args = Args::new(input)?;
    let name = args.str("name")?.trim();
    let text = args.str("text")?;
    cx.host.send(&cx.session, name, text).await.map_err(|e| {
        format!("Could not send to {name}: {e}. Use agent_list to see who you can reach.")
    })?;
    Ok(format!("Sent to {name}."))
}

pub struct ToolPut;

#[async_trait]
impl Tool for ToolPut {
    fn spec(&self) -> ToolSpec {
        builtin(
            "tool_put",
            "Add a tool, or replace one, backed by a bash command. When the tool is called \
             its input arrives on stdin as JSON (read it with jq, say) and whatever the \
             command prints to stdout is the result; a non-zero exit is an error. It runs \
             in the working directory.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Tool name: letters, digits, _ and -"},
                    "description": {"type": "string", "description": "What the tool does and when to use it"},
                    "input_schema": {"type": "object", "description": "JSON Schema for the tool's input"},
                    "command": {"type": "string", "description": "The bash command that implements it"}
                },
                "required": ["name", "description", "command"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        finish(put(&cx, input).await)
    }
}

async fn put(cx: &ToolCx, input: Value) -> Result<String, String> {
    let args = Args::new(input)?;
    let name = args.str("name")?.trim();
    let description = args.str("description")?;
    let command = args.str("command")?;
    let valid = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if name.is_empty() || name.len() > 64 || !name.chars().all(valid) {
        return Err("name must be 1 to 64 letters, digits, _ or -".into());
    }
    if command.trim().is_empty() {
        return Err("command must not be empty".into());
    }
    let input_schema = match args.get("input_schema") {
        None => json!({"type": "object", "properties": {}}),
        Some(Value::String(s)) => {
            serde_json::from_str(s).map_err(|e| format!("input_schema isn't valid JSON: {e}"))?
        }
        Some(v) => v.clone(),
    };
    if !input_schema.is_object() {
        return Err("input_schema must be a JSON Schema object, such as {\"type\": \"object\", \"properties\": {...}}".into());
    }
    let spec = ToolSpec {
        name: name.into(),
        description: description.into(),
        input_schema,
        version: 1,
        source: "script".into(),
        domains: Vec::new(),
        chest: None,
        keywords: String::new(),
    };
    let version = cx
        .host
        .put_tool(
            spec,
            ToolSource::Command {
                command: command.into(),
            },
        )
        .await
        .map_err(|e| format!("Could not put tool {name}: {e}"))?;
    Ok(format!(
        "Tool {name} is in the registry at version {version}."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockHost, cx_with, session};
    use std::path::Path;
    use std::sync::Arc;

    fn host() -> Arc<MockHost> {
        Arc::new(MockHost::default())
    }

    #[tokio::test]
    async fn spawn_passes_name_task_and_tools() {
        let h = host();
        let r = AgentSpawn
            .call(
                cx_with(Path::new("/"), h.clone()),
                json!({"name": "tests", "task": "run them"}),
            )
            .await;
        assert!(r.ok, "{}", r.content);
        assert!(
            r.content.contains("Started agent tests (session s1.tests)"),
            "{}",
            r.content
        );
        let r = AgentSpawn
            .call(
                cx_with(Path::new("/"), h.clone()),
                json!({"name": "d", "task": "t", "tools": ["read"]}),
            )
            .await;
        assert!(r.ok);
        let spawned = h.spawned.lock().unwrap();
        assert_eq!(
            spawned[0],
            ("s1".into(), "tests".into(), "run them".into(), None)
        );
        assert_eq!(spawned[1].3, Some(json!({"tools": {"start": ["read"]}})));
    }

    #[tokio::test]
    async fn spawn_rejects_bad_names_and_tools() {
        let h = host();
        let r = AgentSpawn
            .call(
                cx_with(Path::new("/"), h.clone()),
                json!({"name": "two words", "task": "t"}),
            )
            .await;
        assert!(!r.ok);
        let r = AgentSpawn
            .call(
                cx_with(Path::new("/"), h.clone()),
                json!({"name": "a", "task": "t", "tools": "read"}),
            )
            .await;
        assert!(!r.ok);
        assert!(h.spawned.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_shows_own_agents_first_and_skips_self() {
        let h = host();
        *h.sessions.lock().unwrap() = vec![
            session("s1", None, None, SessionState::Working),
            session("other", None, None, SessionState::Idle),
            session("s1.tests", Some("s1"), Some("tests"), SessionState::Working),
        ];
        let r = AgentList.call(cx_with(Path::new("/"), h), json!({})).await;
        assert_eq!(
            r.content,
            "tests: working (session s1.tests, yours)\nother: idle"
        );
        let r = AgentList
            .call(cx_with(Path::new("/"), host()), json!({}))
            .await;
        assert!(r.ok && r.content.contains("agent_spawn"));
    }

    #[tokio::test]
    async fn send_reaches_the_host_and_explains_failure() {
        let h = host();
        let r = AgentSend
            .call(
                cx_with(Path::new("/"), h.clone()),
                json!({"name": "tests", "text": "hurry"}),
            )
            .await;
        assert_eq!((r.ok, r.content.as_str()), (true, "Sent to tests."));
        assert_eq!(
            h.sent.lock().unwrap()[0],
            ("s1".into(), "tests".into(), "hurry".into())
        );
        let failing = Arc::new(MockHost {
            fail_send: true,
            ..Default::default()
        });
        let r = AgentSend
            .call(
                cx_with(Path::new("/"), failing),
                json!({"name": "ghost", "text": "hi"}),
            )
            .await;
        assert!(
            !r.ok && r.content.contains("ghost") && r.content.contains("agent_list"),
            "{}",
            r.content
        );
    }

    #[tokio::test]
    async fn tool_put_registers_a_command_tool() {
        let h = host();
        let input = json!({
            "name": "word_count",
            "description": "Counts words",
            "input_schema": "{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\"}}}",
            "command": "jq -r .text | wc -w"
        });
        let r = ToolPut
            .call(cx_with(Path::new("/"), h.clone()), input)
            .await;
        assert_eq!(
            (r.ok, r.content.as_str()),
            (true, "Tool word_count is in the registry at version 1.")
        );
        let put = h.put.lock().unwrap();
        let (spec, source) = &put[0];
        assert_eq!(spec.name, "word_count");
        assert_eq!(spec.source, "script");
        assert_eq!(spec.input_schema["properties"]["text"]["type"], "string");
        assert_eq!(
            source,
            &ToolSource::Command {
                command: "jq -r .text | wc -w".into()
            }
        );
    }

    #[tokio::test]
    async fn tool_put_validates() {
        let h = host();
        let bad = [
            json!({"name": "has space", "description": "d", "command": "true"}),
            json!({"name": "ok", "description": "d", "command": " "}),
            json!({"name": "ok", "description": "d", "command": "true", "input_schema": [1]}),
            json!({"name": "ok", "description": "d", "command": "true", "input_schema": "{nope"}),
            json!({"name": "ok", "command": "true"}),
        ];
        for input in bad {
            let r = ToolPut
                .call(cx_with(Path::new("/"), h.clone()), input.clone())
                .await;
            assert!(!r.ok, "{input} should fail");
        }
        assert!(h.put.lock().unwrap().is_empty());
        let r = ToolPut
            .call(
                cx_with(Path::new("/"), h.clone()),
                json!({"name": "x", "description": "d", "command": "true"}),
            )
            .await;
        assert!(r.ok);
        assert_eq!(
            h.put.lock().unwrap()[0].0.input_schema,
            json!({"type": "object", "properties": {}})
        );
    }
}
