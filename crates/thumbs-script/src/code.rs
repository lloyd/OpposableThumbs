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

/// Scripts that ran without an error on this node, tidied, so `code_save`
/// can tell a script that worked from one the model only wrote.
type Worked = Arc<std::sync::Mutex<std::collections::HashSet<String>>>;

/// `code_run` and `code_save`, which keeps scripts in `dir` when it's given.
pub fn tools(dir: Option<PathBuf>) -> Vec<Arc<dyn Tool>> {
    let worked = Worked::default();
    vec![
        Arc::new(CodeRun {
            worked: worked.clone(),
        }),
        Arc::new(CodeSave { dir, worked }),
    ]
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
        // A saved tool that mostly fails costs every session its spec and
        // a wrong turn, so it is retired until it is saved again.
        let (ok, failed) = record(&p);
        if failed >= RETIRE_AFTER && failed > ok {
            eprintln!(
                "skipping {}: it failed {failed} of {} runs",
                p.display(),
                ok + failed
            );
            continue;
        }
        if failed > 0 {
            spec.description = format!(
                "{} (Worked in {ok} of {} runs.)",
                spec.description.trim_end(),
                ok + failed
            );
        }
        // What a run costs, so a one-record question doesn't reach for a
        // script that reads everything.
        let (_, _, calls) = record_calls(&p);
        if ok + failed > 0 && calls > 0 {
            let each = (calls as f64 / (ok + failed) as f64).round() as u32;
            spec.description = format!(
                "{} (Makes about {each} tool call{} a run.)",
                spec.description.trim_end(),
                if each == 1 { "" } else { "s" }
            );
        }
        spec.source = "script".into();
        out.push(saved(spec, source.to_string(), Some(p.clone())));
    }
    out
}

/// Failed runs, more than worked ones, after which `load` skips a script.
const RETIRE_AFTER: u32 = 3;

/// Where a saved script's run record lives, beside it.
fn record_path(script: &Path) -> PathBuf {
    script.with_extension("runs.json")
}

/// A saved script's runs so far: worked and failed.
fn record(script: &Path) -> (u32, u32) {
    let (ok, failed, _) = record_calls(script);
    (ok, failed)
}

/// Runs that worked, runs that failed, and the tool calls they made in all.
fn record_calls(script: &Path) -> (u32, u32, u32) {
    let Ok(text) = std::fs::read_to_string(record_path(script)) else {
        return (0, 0, 0);
    };
    let v: Json = serde_json::from_str(&text).unwrap_or_default();
    let n = |k: &str| v[k].as_u64().unwrap_or(0) as u32;
    (n("ok"), n("failed"), n("calls"))
}

#[cfg(test)]
fn note_run(script: &Path, worked: bool) {
    note_run_calls(script, worked, 0);
}

fn note_run_calls(script: &Path, worked: bool, made: u32) {
    let (ok, failed, calls) = record_calls(script);
    let (ok, failed) = if worked {
        (ok + 1, failed)
    } else {
        (ok, failed + 1)
    };
    let v = json!({"ok": ok, "failed": failed, "calls": calls + made});
    let _ = std::fs::write(record_path(script), v.to_string());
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
    modern_schema(&mut spec.input_schema);
    declare_args(&source, &mut spec.input_schema);
    Arc::new(CodeTool { spec, source, file })
}

/// Rewrites the older JSON Schema forms a model writes into draft 2020-12,
/// which providers check every tool against: one tool's schema they refuse
/// fails every request it's sent in.  A tuple `items: [..]` becomes
/// `prefixItems`, a `type` that isn't a name or a list of names and a
/// `required` that isn't a list of names are dropped.
pub fn modern_schema(v: &mut Json) {
    match v {
        Json::Object(m) => {
            if let Some(Json::Array(tuple)) = m.get("items").cloned() {
                m.remove("items");
                m.insert("prefixItems".into(), Json::Array(tuple));
                if let Some(extra) = m.remove("additionalItems") {
                    m.insert("items".into(), extra);
                }
            }
            let names = |x: &Json| x.as_array().is_some_and(|a| a.iter().all(Json::is_string));
            if m.get("type").is_some_and(|t| !t.is_string() && !names(t)) {
                m.remove("type");
            }
            if m.get("required").is_some_and(|r| !names(r)) {
                m.remove("required");
            }
            for (_, x) in m.iter_mut() {
                modern_schema(x);
            }
        }
        Json::Array(a) => a.iter_mut().for_each(modern_schema),
        _ => {}
    }
}

/// Runs `src` in code mode under `cx`'s call.
pub async fn run_code(cx: &ToolCx, src: &str, args: Json) -> ToolResult {
    run_counted(cx, src, args).await.0
}

/// Runs `src` and says how many tool calls it made.
async fn run_counted(cx: &ToolCx, src: &str, args: Json) -> (ToolResult, u32) {
    let host = Arc::new(CodeHost {
        cx: cx.clone(),
        calls: Default::default(),
        each: Default::default(),
    });
    let mut r = traced(cx, host.clone(), &format!("{TOOLS}{src}"), args, budget()).await;
    if let Some(note) = fanned(&host.each.lock().unwrap()) {
        r.content = format!("{}\n{note}", r.content);
    }
    (r, host.calls.load(std::sync::atomic::Ordering::SeqCst))
}

/// A run that fetched this many records one by one from a get tool hears
/// that a list or search may fetch them in one call.
const FANNED: u32 = 5;

/// The note for a run that called a get tool `FANNED` times or more.
fn fanned(each: &std::collections::HashMap<String, u32>) -> Option<String> {
    let mut many: Vec<(&String, &u32)> = each
        .iter()
        .filter(|(n, c)| **c >= FANNED && thumbs_core::node::is_get(n))
        .collect();
    many.sort();
    let (name, n) = many.first()?;
    Some(format!(
        "[This run called {name} {n} times, a record each. A list or search tool may return \
         them all in one call: look for one with tool_search, and use it in the script, \
         especially in one you save.]"
    ))
}

struct CodeHost {
    cx: ToolCx,
    calls: std::sync::atomic::AtomicU32,
    /// Calls by tool.
    each: std::sync::Mutex<std::collections::HashMap<String, u32>>,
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
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                *self
                    .each
                    .lock()
                    .unwrap()
                    .entry(tool.to_string())
                    .or_default() += 1;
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

struct CodeRun {
    worked: Worked,
}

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
        let mut args = input.get("args").cloned().unwrap_or(Json::Null);
        // Results the model saw only the start of, which the script names.
        let mut kept = serde_json::Map::new();
        for (i, _) in src.match_indices("results.r") {
            let id: String = src[i + 8..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            if let Some(text) = cx.host.kept(&cx.session, &id) {
                let v = serde_json::from_str(&text).unwrap_or(Json::String(text));
                kept.insert(id, v);
            }
        }
        let run_src;
        let src_for_run = if kept.is_empty() {
            src
        } else {
            if !args.is_object() {
                args = json!({});
            }
            args["_results"] = Json::Object(kept);
            run_src = format!("local results = args._results\nargs._results = nil\n{src}");
            &run_src
        };
        let mut r = run_code(&cx, src_for_run, args).await;
        if !r.ok && r.content.starts_with("script:") && looks_like_js(src) {
            r.content += "\n[code_run runs Lua, not JavaScript: `local x = ...`, tables `{1, 2}` and \
                          `{k = v}`, `for i, v in ipairs(t) do ... end`, `function f(a) ... end`, \
                          `~=` for not equal, `..` to join strings.]";
        }
        if r.ok {
            self.worked
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(crate::tidy(src));
        }
        r
    }
}

struct CodeSave {
    dir: Option<PathBuf>,
    worked: Worked,
}

#[async_trait]
impl Tool for CodeSave {
    fn spec(&self) -> ToolSpec {
        spec(
            "code_save",
            "Save a code_run script that worked as a tool, so it can be found and called by \
             name. Its input becomes the script's `args`. A source that hasn't run without an \
             error is tried on `example` first and saved only if it works.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "letters, digits and _"},
                    "description": {"type": "string", "description": "what it does and returns"},
                    "source": {"type": "string"},
                    "input": {"type": "object", "description": "JSON schema of args"},
                    "example": {"type": "object", "description": "args to try the script on before it is saved, needed when this exact source hasn't run; keep the run small"},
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
        if source.contains("results.r") {
            return ToolResult::err(
                "not saved: the script reads a result kept for this turn (`results.r…`), which a \
                 later turn won't have. Have it call the tool that gives that data instead",
            );
        }
        if let Some(tool) = guessed_ids(source) {
            return ToolResult::err(format!(
                "not saved: the script counts through ids and calls {tool} for each, a call a \
                 record, and an id it guesses may not exist. Have it get the records from a list \
                 or search tool (tool_search finds one), then save it"
            ));
        }
        if let Some(arg) = baked_default(source) {
            return ToolResult::err(format!(
                "not saved: `args.{arg}` falls back to a value from this request, which a later \
                 request would get without asking for it. Make `{arg}` required in the input \
                 schema, or default it to nothing (0, empty, nil)"
            ));
        }
        // A saved tool every later session trusts, so one that never ran is
        // a bug waiting in every one of them.
        let ran = self
            .worked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(source);
        if !ran {
            // A script made general after it ran is tried once on the
            // example, so what gets kept has worked as kept.
            let Some(example) = input.get("example").filter(|v| v.is_object()) else {
                return ToolResult::err(
                    "code_save keeps only a script that has run without an error: run this exact \
                     source with code_run first, or give `example` args to try it on",
                );
            };
            let r = run_code(&cx, source, example.clone()).await;
            if !r.ok {
                return ToolResult::err(format!(
                    "not saved: the script failed on the example args: {}",
                    r.content
                ));
            }
        }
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
        modern_schema(&mut s.input_schema);
        declare_args(source, &mut s.input_schema);
        if let Some(site) = input["site"].as_str().filter(|d| !d.trim().is_empty()) {
            s.domains = vec![site.trim().to_lowercase()];
        }
        if let Some(dir) = &self.dir {
            let written = std::fs::create_dir_all(dir).and_then(|_| {
                let file = dir.join(format!("{name}.lua"));
                let _ = std::fs::remove_file(record_path(&file));
                std::fs::write(file, file_text(&s, source))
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
        let (r, made) = run_counted(&cx, &self.source, input).await;
        if let Some(f) = &self.file {
            note_run_calls(f, r.ok, made);
        }
        r
    }
}

/// Whether a script that failed to run was written as JavaScript.
fn looks_like_js(src: &str) -> bool {
    [
        "const ", "let ", "=>", "===", "!==", "console.", ".push(", ".map(", ".length", "};",
    ]
    .iter()
    .any(|w| src.contains(w))
}

/// An arg the script defaults to a request's own value, as in
/// `args.penalty or 277`: the bug a saved solver most often carries, since the
/// request that made it always gave the value and a later one may not.
/// Defaults of nothing (0, 1, nil, false, true, `{}`, `""`) are fine.
/// The get tool a script calls inside a numeric `for` loop with the loop's
/// counter, probing ids one by one, when it does.
fn guessed_ids(source: &str) -> Option<String> {
    let mut i = 0;
    while let Some(at) = source[i..].find("for ") {
        let start = i + at + 4;
        i = start;
        let head = &source[start..];
        let var: String = head
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let rest = head[var.len()..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        if var.is_empty() || !rest.trim_start().starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        let body: String = rest.chars().take(600).collect();
        let mut j = 0;
        while let Some(c) = body[j..].find("tools.call") {
            j += c + 10;
            let call = body[j..].trim_start_matches(['(', ',', ' ']);
            let Some(q) = call.chars().next().filter(|q| *q == '"' || *q == '\'') else {
                continue;
            };
            let Some(e) = call[1..].find(q) else { continue };
            let tool = &call[1..1 + e];
            let line = call.lines().next().unwrap_or("");
            // The counter itself is the id: `{roomId = id}`, not `xs[i]`.
            let uses = line.match_indices(&var).any(|(k, _)| {
                let before = line[..k].trim_end();
                let after = line[k + var.len()..].chars().next();
                before.ends_with('=')
                    && !after.is_some_and(|c| {
                        c.is_ascii_alphanumeric() || c == '_' || c == '[' || c == '.'
                    })
            });
            if uses && thumbs_core::node::is_get(tool) {
                return Some(tool.to_string());
            }
        }
    }
    None
}

/// The names a script reads from `args` (`args.x`, `args["x"]`), in the
/// order it first reads them.
fn args_read(source: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (pre, stop) in [
        ("args.", None),
        ("args[\"", Some('"')),
        ("args['", Some('\'')),
    ] {
        let mut rest = source;
        while let Some(at) = rest.find(pre) {
            let before = rest[..at].chars().next_back();
            rest = &rest[at + pre.len()..];
            if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.') {
                continue;
            }
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            let closed = stop.is_none_or(|q| rest[name.len()..].starts_with(q));
            if !name.is_empty() && closed && !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// Adds to a saved tool's schema every arg the script reads that the
/// schema leaves out, so a later session sees what to pass: a tool saved
/// with no properties gets called with names the model guesses.
fn declare_args(source: &str, schema: &mut Json) {
    let Some(m) = schema.as_object_mut() else {
        return;
    };
    let props = m
        .entry("properties")
        .or_insert_with(|| json!({}))
        .as_object_mut();
    let Some(props) = props else { return };
    for name in args_read(source) {
        props
            .entry(name)
            .or_insert_with(|| json!({"description": "read by the script"}));
    }
}

fn baked_default(source: &str) -> Option<String> {
    let b = source.as_bytes();
    let mut i = 0;
    while let Some(at) = source[i..].find("args.") {
        let start = i + at + 5;
        let mut end = start;
        while end < b.len() && (b[end].is_ascii_alphanumeric() || b[end] == b'_') {
            end += 1;
        }
        let name = &source[start..end];
        let rest = source[end..].trim_start();
        if let Some(after) = rest.strip_prefix("or ") {
            let v = after.trim_start();
            let lit: String = if v.starts_with('"') || v.starts_with('\'') {
                let q = v.as_bytes()[0] as char;
                v[1..]
                    .find(q)
                    .map_or(String::new(), |e| v[..e + 2].to_string())
            } else {
                v.chars()
                    .take_while(|c| {
                        c.is_ascii_alphanumeric() || *c == '.' || *c == '-' || *c == '_'
                    })
                    .collect()
            };
            let empty = matches!(
                lit.as_str(),
                "0" | "1" | "nil" | "false" | "true" | "\"\"" | "''"
            ) || v.starts_with('{');
            let literal =
                lit.starts_with('"') || lit.starts_with('\'') || lit.parse::<f64>().is_ok();
            if literal && !empty && !name.is_empty() {
                return Some(name.to_string());
            }
        }
        i = end.max(start);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_script_that_mostly_fails_is_retired_and_others_say_how_they_did() {
        let dir = std::env::temp_dir().join(format!("thumbs-code-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let spec = |n: &str| spec(n, "does a job", json!({"type": "object"}));
        for name in ["shaky", "broken", "fresh"] {
            std::fs::write(
                dir.join(format!("{name}.lua")),
                file_text(&spec(name), "return 1"),
            )
            .unwrap();
        }
        let runs = |name: &str, ok: u32, failed: u32| {
            std::fs::write(
                record_path(&dir.join(format!("{name}.lua"))),
                json!({"ok": ok, "failed": failed}).to_string(),
            )
            .unwrap()
        };
        runs("shaky", 2, 1);
        runs("broken", 1, 3);
        let tools: Vec<ToolSpec> = load(&dir).iter().map(|t| t.spec()).collect();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["fresh", "shaky"]);
        assert!(tools[1].description.ends_with("(Worked in 2 of 3 runs.)"));
        assert_eq!(tools[0].description, "does a job");
        note_run(&dir.join("fresh.lua"), false);
        assert_eq!(record(&dir.join("fresh.lua")), (0, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod baked_tests {
    use super::{baked_default, guessed_ids};

    #[test]
    fn a_request_value_baked_in_as_a_default_is_caught_and_empty_defaults_are_not() {
        assert_eq!(
            baked_default("local pen = args.penalty or 277"),
            Some("penalty".into())
        );
        assert_eq!(
            guessed_ids(
                "for id = 1, 30 do\n  local ok, r = pcall(tools.call, \"workspace__getRoom\", {roomId = id})\nend"
            ),
            Some("workspace__getRoom".into()),
        );
        assert_eq!(
            guessed_ids(
                "for id = 1, 30 do\n  local r = tools.call(\"workspace__getRoom\", {roomId = id})\nend"
            ),
            Some("workspace__getRoom".into()),
        );
        assert_eq!(
            guessed_ids(
                "for i = 1, #xs do\n  tools.call(\"tracker__get_user\", {id = xs[i]})\nend"
            ),
            None
        );
        assert_eq!(
            guessed_ids("for p = 1, 5 do\n  tools.call(\"x__list_events\", {page = p})\nend"),
            None
        );
        assert_eq!(
            baked_default("local r = args.room or \"Maple\""),
            Some("room".into())
        );
        assert_eq!(
            baked_default("local p = args.page or 1\nlocal g = args.gap or 0"),
            None
        );
        assert_eq!(
            baked_default("local xs = args.ids or {}\nlocal s = args.state or nil"),
            None
        );
        assert_eq!(baked_default("local n = args.n or #args.xs"), None);
    }
}

#[cfg(test)]
mod schema_tests {
    use super::modern_schema;
    use serde_json::json;

    #[test]
    fn older_schema_forms_become_draft_2020_12() {
        let mut s = json!({"type": "object", "properties": {
            "pair": {"type": "array", "items": [{"type": "string"}, {"type": "integer"}], "additionalItems": false},
            "x": {"type": "string", "required": true}
        }});
        modern_schema(&mut s);
        assert_eq!(
            s["properties"]["pair"],
            json!({"type": "array", "prefixItems": [{"type": "string"}, {"type": "integer"}], "items": false})
        );
        assert_eq!(s["properties"]["x"], json!({"type": "string"}));
    }

    #[test]
    fn args_the_script_reads_are_declared() {
        let src = "local p = args.name\nlocal d = args['delay'] or 0\nlocal x = myargs.no\nreturn args.name";
        let mut s = json!({"type": "object", "properties": {"delay": {"type": "integer"}}});
        super::declare_args(src, &mut s);
        assert_eq!(
            s["properties"],
            json!({"delay": {"type": "integer"}, "name": {"description": "read by the script"}})
        );
        let mut bare = json!({"type": "object"});
        super::declare_args("return 1", &mut bare);
        assert_eq!(bare, json!({"type": "object", "properties": {}}));
    }
}

#[cfg(test)]
mod js_tests {
    #[test]
    fn javascript_is_told_apart_from_lua() {
        assert!(super::looks_like_js("const ids = [1, 2];\nids.map(x => x)"));
        assert!(!super::looks_like_js(
            "local ids = {1, 2}\nfor _, x in ipairs(ids) do end"
        ));
    }
}
