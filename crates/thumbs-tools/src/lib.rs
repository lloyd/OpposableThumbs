//! The built-in tools.  `read`, `write`, `edit` and `bash` follow Pi's
//! coding agent closely, parameter names and output caps included, because
//! the first experiment compares harnesses and not toolsets.  `grep`, `find`
//! and `ls` are Pi's read-only tools, done in Rust so nothing needs rg or fd.
//! The agent tools and `tool_put` reach the node through `ToolCx::host`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use thumbs_core::{Builtins, Tool, ToolResult};
use thumbs_proto::ToolSpec;

mod agent;
mod bash;
mod command;
pub mod design;
mod edit;
mod edit_anchor;
mod edit_lines;
mod files;
mod numbered;
mod patch;
mod search;
mod shell;
pub mod truncate;

#[cfg(test)]
mod testing;

pub use agent::{AgentList, AgentSend, AgentSpawn, ToolPut};
pub use bash::Bash;
pub use command::CommandTool;
pub use edit::Edit;
pub use edit_anchor::EditAnchor;
pub use edit_lines::EditLines;
pub use files::{Read, Write};
pub use numbered::{LineStyle, NumberedRead};
pub use patch::{ApplyPatch, patch_paths};
pub use search::{Find, Grep, Ls};

/// Pi's four: read, write, edit and bash.  The E1 baseline.
pub fn pi_tools() -> Vec<Arc<dyn Tool>> {
    pi_tools_with(&Builtins::default())
}

/// Pi's four, edit and bash behaving as `b` says, and the edit design's
/// own read and edit tools in place of Pi's when it has them.
pub fn pi_tools_with(b: &Builtins) -> Vec<Arc<dyn Tool>> {
    vec![
        design::read_for(b.edit).unwrap_or_else(|| Arc::new(Read)),
        Arc::new(Write),
        design::edit_for(b.edit).unwrap_or_else(|| Arc::new(Edit { mode: b.edit })),
        Arc::new(Bash {
            output: b.bash_output,
            ..Default::default()
        }),
    ]
}

/// Pi's read-only tools: grep, find and ls.
pub fn readonly_tools() -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(Grep), Arc::new(Find), Arc::new(Ls)]
}

/// Subagents and live tool edits: agent_spawn, agent_list, agent_send and tool_put.
pub fn agent_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(AgentSpawn),
        Arc::new(AgentList),
        Arc::new(AgentSend),
        Arc::new(ToolPut),
    ]
}

pub fn all() -> Vec<Arc<dyn Tool>> {
    all_with(&Builtins::default())
}

pub fn all_with(b: &Builtins) -> Vec<Arc<dyn Tool>> {
    let mut tools = pi_tools_with(b);
    tools.extend(readonly_tools());
    tools.extend(agent_tools());
    tools
}

pub(crate) fn builtin(name: &str, description: &str, input_schema: Value) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        input_schema,
        version: 1,
        source: "builtin".into(),
        domains: Vec::new(),
        chest: None,
    }
}

pub(crate) fn finish(result: Result<String, String>) -> ToolResult {
    match result {
        Ok(text) => ToolResult::ok(text),
        Err(text) => ToolResult::err(text),
    }
}

/// Resolves a path the way Pi does: `~` is home, a leading `@` (how people
/// mention files in chat) is dropped, and relative paths start at `cwd`.
pub(crate) fn resolve(path: &str, cwd: &Path) -> PathBuf {
    let path = path.trim();
    let path = path.strip_prefix('@').unwrap_or(path);
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    if path == "~"
        && let Some(h) = home()
    {
        return h;
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(h) = home()
    {
        return h.join(rest);
    }
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

/// A tool's input, read leniently.  Small models send numbers as strings and
/// sometimes the whole object as a JSON string, and a wrong type should cost
/// them one clear sentence, not a failed turn.
pub(crate) struct Args(Value);

impl Args {
    pub fn new(input: Value) -> Result<Self, String> {
        let v = match input {
            Value::String(s) => serde_json::from_str(&s)
                .map_err(|_| "Input must be a JSON object of parameters".to_string())?,
            Value::Null => Value::Object(Default::default()),
            v => v,
        };
        if v.is_object() {
            Ok(Args(v))
        } else {
            Err("Input must be a JSON object of parameters".into())
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).filter(|v| !v.is_null())
    }

    pub fn str(&self, key: &str) -> Result<&str, String> {
        self.opt_str(key)?
            .ok_or_else(|| format!("Missing required parameter `{key}` (a string)"))
    }

    pub fn opt_str(&self, key: &str) -> Result<Option<&str>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(other) => Err(format!("Parameter `{key}` must be a string, got {other}")),
        }
    }

    pub fn opt_f64(&self, key: &str) -> Result<Option<f64>, String> {
        let bad = || format!("Parameter `{key}` must be a number");
        match self.get(key) {
            None => Ok(None),
            Some(Value::Number(n)) => n.as_f64().map(Some).ok_or_else(bad),
            Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
            Some(Value::String(s)) => s.trim().parse().map(Some).map_err(|_| bad()),
            Some(_) => Err(bad()),
        }
    }

    pub fn opt_usize(&self, key: &str) -> Result<Option<usize>, String> {
        match self.opt_f64(key)? {
            None => Ok(None),
            Some(n) if n.is_finite() && n >= 0.0 => Ok(Some(n.floor() as usize)),
            Some(_) => Err(format!(
                "Parameter `{key}` must be a whole number, 0 or more"
            )),
        }
    }

    pub fn opt_bool(&self, key: &str) -> Result<Option<bool>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(Value::String(s)) if s.eq_ignore_ascii_case("true") => Ok(Some(true)),
            Some(Value::String(s)) if s.eq_ignore_ascii_case("false") => Ok(Some(false)),
            Some(_) => Err(format!("Parameter `{key}` must be true or false")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_sets_have_the_expected_names() {
        let names = |v: Vec<Arc<dyn Tool>>| v.iter().map(|t| t.spec().name).collect::<Vec<_>>();
        assert_eq!(names(pi_tools()), ["read", "write", "edit", "bash"]);
        assert_eq!(names(readonly_tools()), ["grep", "find", "ls"]);
        assert_eq!(
            names(agent_tools()),
            ["agent_spawn", "agent_list", "agent_send", "tool_put"]
        );
        assert_eq!(all().len(), 11);
    }

    #[test]
    fn every_spec_is_a_described_object_schema() {
        for tool in all() {
            let spec = tool.spec();
            assert_eq!(spec.source, "builtin");
            assert!(
                spec.description.len() > 20,
                "{} needs a description",
                spec.name
            );
            assert_eq!(spec.input_schema["type"], "object", "{}", spec.name);
            for req in spec.input_schema["required"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let key = req.as_str().unwrap();
                assert!(
                    spec.input_schema["properties"].get(key).is_some(),
                    "{}: {key}",
                    spec.name
                );
            }
        }
    }

    #[test]
    fn resolve_handles_relative_absolute_home_and_at() {
        let cwd = Path::new("/work");
        assert_eq!(resolve("a/b.rs", cwd), PathBuf::from("/work/a/b.rs"));
        assert_eq!(resolve("/etc/hosts", cwd), PathBuf::from("/etc/hosts"));
        assert_eq!(resolve("@src/x", cwd), PathBuf::from("/work/src/x"));
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(resolve("~/x", cwd), home.join("x"));
    }

    #[test]
    fn args_are_lenient_about_types() {
        let a = Args::new(json!({"n": "12", "f": 2.7, "b": "TRUE", "s": "x", "z": null})).unwrap();
        assert_eq!(a.opt_usize("n").unwrap(), Some(12));
        assert_eq!(a.opt_usize("f").unwrap(), Some(2));
        assert_eq!(a.opt_bool("b").unwrap(), Some(true));
        assert_eq!(a.str("s").unwrap(), "x");
        assert_eq!(a.opt_str("z").unwrap(), None);
        assert!(a.str("missing").unwrap_err().contains("`missing`"));
        assert!(a.opt_usize("s").is_err());
        let s = Args::new(json!("{\"path\":\"a\"}")).unwrap();
        assert_eq!(s.str("path").unwrap(), "a");
        assert!(Args::new(json!([1])).is_err());
    }
}
