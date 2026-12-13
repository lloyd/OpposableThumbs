//! A design is a thumbs config file: its system prompt, tool text, tool
//! order and `[builtins] edit`.  The same file runs a full bench with
//! `--thumbs-config`, so a design that wins here goes straight to a race.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;
use thumbs_core::{ChatRequest, ChatResponse, Role, SessionConfig, Tool, prompt};
use thumbs_proto::ToolSpec;
use thumbs_tools::design::FILE_TOOLS;

use super::rebuild::Local;
use crate::config::{self, ConfigFlags, ModelFlags};

pub struct Design {
    pub name: String,
    pub path: PathBuf,
    pub config: SessionConfig,
    pub tools: HashMap<String, Arc<dyn Tool>>,
    /// The tool list as a session with this config would send it.
    pub specs: Vec<ToolSpec>,
    pub template: String,
    /// The design's own `read`, when it labels lines.
    pub read: Option<Arc<dyn Tool>>,
}

impl Design {
    pub fn load(path: &Path) -> anyhow::Result<Design> {
        let flags = ConfigFlags {
            config: Some(path.to_path_buf()),
            ..Default::default()
        };
        let s = config::load(&flags, &ModelFlags::default())?;
        Ok(Design::from_config(
            path.file_stem()
                .map_or("design".into(), |s| s.to_string_lossy().into_owned()),
            path.to_path_buf(),
            s.session,
        ))
    }

    pub fn from_config(name: String, path: PathBuf, config: SessionConfig) -> Design {
        let list = thumbs_tools::pi_tools_with(&config.builtins);
        let specs = shape(list.iter().map(|t| t.spec()).collect(), &config);
        let template = prompt::template(config.system_prompt.as_deref(), false, false);
        Design {
            name,
            path,
            read: thumbs_tools::design::read_for(config.builtins.edit),
            tools: list.into_iter().map(|t| (t.spec().name, t)).collect(),
            specs,
            template,
            config,
        }
    }
}

/// Mirrors the node: the registry lists tools by name, then the config's
/// tool text and order apply.
fn shape(mut tools: Vec<ToolSpec>, config: &SessionConfig) -> Vec<ToolSpec> {
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    for t in &mut tools {
        if let Some(text) = config.tool_text.get(&t.name) {
            if let Some(d) = &text.description {
                t.description = d.clone();
            }
            if let Some(s) = &text.input_schema {
                t.input_schema = s.clone();
            }
        }
    }
    let order = &config.tool_order;
    tools.sort_by_key(|t| {
        order
            .iter()
            .position(|n| *n == t.name)
            .unwrap_or(order.len())
    });
    tools
}

/// The recorded request with the design's system prompt and tools, and
/// each earlier `read` result shown the way the design's `read` shows it.
pub fn request(
    recorded: &ChatRequest,
    system: &str,
    specs: &[ToolSpec],
    reads: &HashMap<String, String>,
    outputs: &HashMap<String, String>,
) -> ChatRequest {
    let mut req = recorded.clone();
    if let Some(m) = req.messages.first_mut()
        && m.role == Role::System
    {
        m.content = system.to_string();
    }
    for m in &mut req.messages {
        let Some(id) = &m.tool_call_id else {
            continue;
        };
        let (Some(new), Some(old)) = (reads.get(id), outputs.get(id)) else {
            continue;
        };
        m.content = if !old.is_empty() && m.content.contains(old.as_str()) {
            m.content.replace(old.as_str(), new)
        } else {
            new.clone()
        };
    }
    req.tools = specs.to_vec();
    req
}

/// Whether `v` has the shape `schema` asks for: types, required keys, and
/// the same for nested objects and array items.  Enough JSON Schema for
/// tool inputs.
pub fn shaped(v: &Value, schema: &Value) -> Result<(), String> {
    let ok = match schema.get("type").and_then(Value::as_str) {
        Some("object") => {
            let Some(o) = v.as_object() else {
                return Err(format!("expected an object, got {}", kind(v)));
            };
            for r in schema["required"].as_array().into_iter().flatten() {
                let r = r.as_str().unwrap_or("");
                if o.get(r).is_none_or(Value::is_null) {
                    return Err(format!("missing `{r}`"));
                }
            }
            if let Some(props) = schema["properties"].as_object() {
                for (k, sub) in props {
                    if let Some(x) = o.get(k).filter(|x| !x.is_null()) {
                        shaped(x, sub).map_err(|e| format!("`{k}`: {e}"))?;
                    }
                }
            }
            true
        }
        Some("array") => {
            let Some(a) = v.as_array() else {
                return Err(format!("expected an array, got {}", kind(v)));
            };
            for (i, x) in a.iter().enumerate() {
                shaped(x, &schema["items"]).map_err(|e| format!("[{i}] {e}"))?;
            }
            true
        }
        Some("string") => v.is_string(),
        Some("integer") => v.as_f64().is_some_and(|n| n.fract() == 0.0),
        Some("number") => v.is_number(),
        Some("boolean") => v.is_boolean(),
        _ => true,
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "expected {}, got {}",
            schema["type"].as_str().unwrap_or("?"),
            kind(v)
        ))
    }
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// How one reply did at the decision point.
#[derive(Serialize, Debug, Default, PartialEq)]
pub struct Outcome {
    /// The call that decides: the first file-changing one, or else the first.
    pub tool: Option<String>,
    pub calls: usize,
    pub file_calls: usize,
    pub args_valid: bool,
    pub applied: bool,
    pub error: Option<String>,
}

/// Scores a reply: is its deciding call well formed, and do its file
/// changes apply to the copy in `local`?  Other calls aren't run.
pub async fn evaluate(
    resp: &ChatResponse,
    tools: &HashMap<String, Arc<dyn Tool>>,
    specs: &[ToolSpec],
    local: &Local,
) -> Outcome {
    let is_file = |n: &str| FILE_TOOLS.contains(&n);
    let mut o = Outcome {
        calls: resp.tool_calls.len(),
        file_calls: resp.tool_calls.iter().filter(|c| is_file(&c.name)).count(),
        ..Default::default()
    };
    let Some(call) = resp
        .tool_calls
        .iter()
        .find(|c| is_file(&c.name))
        .or(resp.tool_calls.first())
    else {
        o.error = Some(format!("no tool call (finish: {})", resp.finish));
        return o;
    };
    o.tool = Some(call.name.clone());
    let spec = specs.iter().find(|s| s.name == call.name);
    let parsed = serde_json::from_str::<Value>(&call.arguments);
    o.args_valid = match (spec, &parsed) {
        (Some(s), Ok(v)) => shaped(v, &s.input_schema)
            .map_err(|e| o.error = Some(e))
            .is_ok(),
        (None, _) => {
            o.error = Some(format!("{} isn't a tool in this design", call.name));
            false
        }
        (_, Err(e)) => {
            o.error = Some(format!("arguments aren't JSON: {e}"));
            false
        }
    };
    if !is_file(&call.name) {
        o.error.get_or_insert(format!(
            "called {}, not a file-changing tool; replay doesn't run it",
            call.name
        ));
        return o;
    }
    o.applied = true;
    for c in resp.tool_calls.iter().filter(|c| is_file(&c.name)) {
        let r = match tools.get(&c.name) {
            Some(t) => local.apply(t, &c.name, &c.arguments).await,
            None => thumbs_core::ToolResult::err(format!("{} isn't a tool in this design", c.name)),
        };
        if !r.ok {
            o.applied = false;
            o.error = Some(r.content);
            break;
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use thumbs_core::{ChatMessage, ToolCall, Usage};

    fn design(over: Value) -> Design {
        let c = SessionConfig::default().merged(Some(&over)).unwrap();
        Design::from_config("d".into(), PathBuf::new(), c)
    }

    #[test]
    fn a_design_lists_tools_as_a_session_would() {
        let d = design(json!({"builtins": {"edit": "anchor"}}));
        let names: Vec<&str> = d.specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["bash", "edit_anchor", "read", "write"]);
        assert!(d.read.is_some());
        let d = design(json!({
            "tool_order": ["read", "bash"],
            "system_prompt": "be {cwd}",
            "tool_text": {"bash": {"description": "shell"}}
        }));
        let names: Vec<&str> = d.specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["read", "bash", "edit", "write"]);
        assert_eq!(d.specs[1].description, "shell");
        assert_eq!(d.template, "be {cwd}");
        assert!(d.read.is_none());
    }

    #[test]
    fn requests_swap_the_prompt_tools_and_reads() {
        let mut tool_msg = ChatMessage::new(Role::Tool, "error: x\nplain text");
        tool_msg.tool_call_id = Some("c1".into());
        let recorded = ChatRequest {
            messages: vec![
                ChatMessage::new(Role::System, "old"),
                ChatMessage::new(Role::User, "go"),
                tool_msg,
            ],
            tools: vec![],
        };
        let d = design(json!({"builtins": {"edit": "lines"}}));
        let reads = HashMap::from([("c1".to_string(), "1|plain text".to_string())]);
        let outputs = HashMap::from([("c1".to_string(), "plain text".to_string())]);
        let req = request(&recorded, "new", &d.specs, &reads, &outputs);
        assert_eq!(req.messages[0].content, "new");
        assert_eq!(req.messages[2].content, "error: x\n1|plain text");
        assert_eq!(req.tools.len(), 4);
    }

    #[test]
    fn shapes_are_checked_deeply() {
        let d = design(json!({"builtins": {"edit": "anchor"}}));
        let schema = &d
            .specs
            .iter()
            .find(|s| s.name == "edit_anchor")
            .unwrap()
            .input_schema;
        let good = json!({"path": "a", "edits": [{"anchor": "1:ab", "newText": "x"}]});
        assert!(shaped(&good, schema).is_ok());
        let e = shaped(
            &json!({"path": "a", "edits": [{"anchor": 1, "newText": "x"}]}),
            schema,
        );
        assert_eq!(
            e.unwrap_err(),
            "`edits`: [0] `anchor`: expected string, got a number"
        );
        assert!(
            shaped(&json!({"path": "a"}), schema)
                .unwrap_err()
                .contains("`edits`")
        );
        assert!(shaped(&json!(3.0), &json!({"type": "integer"})).is_ok());
        assert!(shaped(&json!(3.5), &json!({"type": "integer"})).is_err());
    }

    fn reply(calls: &[(&str, &str)]) -> ChatResponse {
        ChatResponse {
            text: String::new(),
            tool_calls: calls
                .iter()
                .enumerate()
                .map(|(i, (n, a))| ToolCall {
                    id: format!("c{i}"),
                    name: n.to_string(),
                    arguments: a.to_string(),
                })
                .collect(),
            usage: Usage::default(),
            finish: "tool_calls".into(),
            ttft_ms: 0,
            reasoning: String::new(),
        }
    }

    #[tokio::test]
    async fn outcomes_score_the_deciding_call() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.py"), "x = 1\n").unwrap();
        let local = Local::new("/orig", dir.path());
        let d = design(json!({"builtins": {"edit": "lines"}}));
        let good = r#"{"path": "a.py", "start": 1, "end": 1, "newText": "x = 2"}"#;
        let o = evaluate(
            &reply(&[("read", r#"{"path":"a.py"}"#), ("edit_lines", good)]),
            &d.tools,
            &d.specs,
            &local,
        )
        .await;
        assert_eq!(o.tool.as_deref(), Some("edit_lines"));
        assert!(o.args_valid && o.applied, "{o:?}");
        assert_eq!((o.calls, o.file_calls), (2, 1));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.py")).unwrap(),
            "x = 2\n"
        );
        let o = evaluate(
            &reply(&[("edit", r#"{"path": "a.py"}"#)]),
            &d.tools,
            &d.specs,
            &local,
        )
        .await;
        assert!(!o.args_valid && !o.applied);
        assert!(o.error.unwrap().contains("isn't a tool"));
        let o = evaluate(
            &reply(&[("bash", r#"{"command": "ls"}"#)]),
            &d.tools,
            &d.specs,
            &local,
        )
        .await;
        assert!(o.args_valid && !o.applied);
        let bad = r#"{"path": "a.py", "start": 9, "end": 9, "newText": "y"}"#;
        let o = evaluate(&reply(&[("edit_lines", bad)]), &d.tools, &d.specs, &local).await;
        assert!(o.args_valid && !o.applied && o.error.unwrap().contains("past the end"));
        let o = evaluate(&reply(&[]), &d.tools, &d.specs, &local).await;
        assert_eq!(o.tool, None);
    }
}
