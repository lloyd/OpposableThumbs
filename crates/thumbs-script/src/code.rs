//! Code mode (E6): the agent writes one Lua script that calls several tools,
//! instead of calling them a turn at a time.  `tools.call(name, args)`, or
//! `tools.<name>{...}`, calls any registered tool as a traced child of the
//! run (rule 7), and `parallel` runs calls at once.  A script that works can
//! be saved with `code_save` and becomes a tool like any other, kept as
//! `<name>.lua` in the scripts dir, its spec on the first line, so the next
//! node loads it too.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::{ToolSource, ToolSpec};

use crate::connect::Event;
use crate::learn::{spec, word};
use crate::tool::{step, traced};
use crate::{Budget, HostFns};

/// The Lua every code-mode script runs after the prelude.
const TOOLS: &str = r#"tools = setmetatable({
  call = function(name, a) return host_call("tools.call", {name = name, args = a or {}}) end,
}, {__index = function(_, name)
  return function(a) return host_call("tools.call", {name = name, args = a or {}}) end
end})
"#;

/// A code-mode run calls tools, which may be agents, so it gets longer than
/// an adapter script and as many calls as an agent would make in a task.
fn budget() -> Budget {
    Budget {
        wall: Duration::from_secs(300),
        requests: 200,
        ..Budget::default()
    }
}

const ABOUT: &str = "Lua scripts read as straight-line code. tools.call(name, args) calls \
any tool by name and returns its result, decoded from JSON when it is JSON; tools.<name>{...} \
is the same. A failed call raises an error, which pcall catches. parallel{f, g} runs functions \
at once and returns their results in order. Also json.encode/decode, log(level, msg), now(). \
The input is the global `args`; return the answer, and keep it small.";

/// `code_run` and `code_save`, which keeps scripts in `dir` when it's given.
pub fn tools(dir: Option<PathBuf>) -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(CodeRun), Arc::new(CodeSave { dir })]
}

/// Where a spec line starts.
const HEAD: &str = "-- tool: ";

/// The scripts saved in `dir`, as tools.  One that won't read is skipped.
pub fn load(dir: &Path) -> Vec<Arc<dyn Tool>> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "lua"))
        .collect();
    paths.sort();
    let mut out = Vec::new();
    for p in paths {
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        let Some((head, source)) = text.split_once('\n') else {
            continue;
        };
        let Some(head) = head.strip_prefix(HEAD) else {
            continue;
        };
        let Ok(mut spec) = serde_json::from_str::<ToolSpec>(head) else {
            eprintln!("skipping {}: its first line isn't a tool spec", p.display());
            continue;
        };
        spec.source = "script".into();
        out.push(saved(spec, source.to_string(), Some(p.clone())));
    }
    out
}

/// A script as `load` reads it back.
fn file_text(spec: &ToolSpec, source: &str) -> String {
    format!(
        "{HEAD}{}\n{source}",
        serde_json::to_string(spec).unwrap_or_default()
    )
}

/// The tool `ToolSource::Code` makes, kept in `file` if it has one.
pub fn saved(mut spec: ToolSpec, source: String, file: Option<PathBuf>) -> Arc<dyn Tool> {
    if spec.source.is_empty() {
        spec.source = "script".into();
    }
    if !spec.input_schema.is_object() {
        spec.input_schema = json!({"type": "object"});
    }
    Arc::new(CodeTool { spec, source, file })
}

/// Runs `src` in code mode under `cx`'s call.
pub async fn run_code(cx: &ToolCx, src: &str, args: Json) -> ToolResult {
    let host = Arc::new(CodeHost { cx: cx.clone() });
    traced(cx, host, &format!("{TOOLS}{src}"), args, budget()).await
}

struct CodeHost {
    cx: ToolCx,
}

#[async_trait]
impl HostFns for CodeHost {
    async fn call(&self, name: &str, args: Json) -> Result<Json, String> {
        match name {
            "tools.call" => {
                let tool = args["name"].as_str().unwrap_or("");
                if tool.is_empty() {
                    return Err("tools.call needs a tool name".into());
                }
                if tool == "code_run" {
                    return Err("a script can't start another script".into());
                }
                let input = match &args["args"] {
                    Json::Array(a) if a.is_empty() => json!({}),
                    Json::Null => json!({}),
                    v => v.clone(),
                };
                let r = self.cx.invoke(tool, input).await;
                if r.ok {
                    Ok(serde_json::from_str(&r.content).unwrap_or(Json::String(r.content)))
                } else {
                    Err(format!("{tool}: {}", r.content))
                }
            }
            "log" => {
                let level = args["level"].as_str().unwrap_or("info").to_string();
                let msg = args["msg"].as_str().unwrap_or("").to_string();
                step(&self.cx, Event::Log { level, msg });
                Ok(Json::Null)
            }
            "now" => Ok(json!(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0)
            )),
            "sleep" => {
                let ms = args["ms"].as_u64().unwrap_or(0).min(10_000);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok(Json::Null)
            }
            _ => Err(format!(
                "code mode has no {name}; call tools with tools.call"
            )),
        }
    }
}

struct CodeRun;

#[async_trait]
impl Tool for CodeRun {
    fn spec(&self) -> ToolSpec {
        spec(
            "code_run",
            &format!(
                "Run a Lua script that calls tools, when a job takes several calls: one script \
                 instead of a turn per call. {ABOUT} Find tools with tool_search first; a script \
                 can call any tool, loaded or not."
            ),
            json!({
                "type": "object",
                "properties": {
                    "source": {"type": "string", "description": "The Lua script"},
                    "args": {"type": "object"}
                },
                "required": ["source"]
            }),
        )
    }
    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let Some(src) = input["source"].as_str() else {
            return ToolResult::err("code_run needs a Lua `source`");
        };
        let args = input.get("args").cloned().unwrap_or(Json::Null);
        run_code(&cx, src, args).await
    }
}

struct CodeSave {
    dir: Option<PathBuf>,
}

#[async_trait]
impl Tool for CodeSave {
    fn spec(&self) -> ToolSpec {
        spec(
            "code_save",
            "Save a code_run script that worked as a tool, so it can be found and called by \
             name. Its input becomes the script's `args`.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "letters, digits and _"},
                    "description": {"type": "string", "description": "what it does and returns"},
                    "source": {"type": "string"},
                    "input": {"type": "object", "description": "JSON schema of args"},
                    "site": {"type": "string", "description": "the domain of the site it works with, like strava.com, if it has one"}
                },
                "required": ["name", "description", "source"]
            }),
        )
    }
    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let name = input["name"].as_str().unwrap_or("");
        if !word(name) {
            return ToolResult::err("a tool's name is letters, digits and _, up to 64");
        }
        let Some(source) = input["source"].as_str() else {
            return ToolResult::err("code_save needs the script's `source`");
        };
        let source = &crate::tidy(source);
        let mut s = spec(
            name,
            input["description"].as_str().unwrap_or(""),
            input
                .get("input")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or(json!({"type": "object"})),
        );
        s.source = "script".into();
        if let Some(site) = input["site"].as_str().filter(|d| !d.trim().is_empty()) {
            s.domains = vec![site.trim().to_lowercase()];
        }
        if let Some(dir) = &self.dir {
            let written = std::fs::create_dir_all(dir).and_then(|_| {
                std::fs::write(dir.join(format!("{name}.lua")), file_text(&s, source))
            });
            if let Err(e) = written {
                return ToolResult::err(format!("can't keep {name} in {}: {e}", dir.display()));
            }
        }
        match cx
            .host
            .put_tool(
                s,
                ToolSource::Code {
                    source: source.to_string(),
                },
            )
            .await
        {
            Ok(v) => ToolResult::ok(format!("saved {name} (version {v})")),
            Err(e) => ToolResult::err(e.to_string()),
        }
    }
}

struct CodeTool {
    spec: ToolSpec,
    source: String,
    file: Option<PathBuf>,
}

#[async_trait]
impl Tool for CodeTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn source(&self) -> Option<(String, String)> {
        // Shown as every script is kept, whenever this one was saved.
        Some(("lua".into(), crate::tidy(&self.source)))
    }
    fn forget(&self) -> Result<(), String> {
        match &self.file {
            Some(f) => match std::fs::remove_file(f) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(format!("{}: {e}", f.display()))
                }
                _ => Ok(()),
            },
            None => Ok(()),
        }
    }
    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        run_code(&cx, &self.source, input).await
    }
}
