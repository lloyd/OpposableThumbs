//! Finding decision points in traces: model calls whose reply changed a
//! file, with what happened before them that a replay has to rebuild.

use std::collections::HashMap;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;
use thumbs_proto::EventKind;
use thumbs_trace::Trace;

/// One model call whose reply called a file-changing tool.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Point {
    /// `<session>-<seq>`, which names its directory in a run's output.
    pub id: String,
    pub session: String,
    /// The `model.called` event.
    pub seq: u64,
    /// Which turn of the session, from 1.  The bench's retry is turn 2.
    pub attempt: u32,
    pub tool: String,
    pub path: String,
    pub call_id: String,
    /// Whether the recorded call worked, if its result is in the trace.
    pub recorded_ok: Option<bool>,
    /// Successful file changes earlier in the session.
    pub earlier_changes: usize,
    /// File-changing calls earlier in the session, failed ones too.  0 means
    /// the history holds no edit call at all, the cleanest comparison across
    /// designs (`first_change`).
    pub earlier_calls: usize,
    /// Commands run before the point that might have changed files, which
    /// a rebuild from writes and edits alone would miss.
    pub impure: Vec<String>,
}

impl Point {
    pub fn first_change(&self) -> bool {
        self.earlier_calls == 0
    }
}

/// A tool call's input from its blob.  Lenient tools accept an object sent
/// as a JSON string, so this unwraps one too.
pub fn input(dir: &Path, blob: &str) -> Value {
    let text = thumbs_trace::blob(dir, blob).unwrap_or_default();
    match serde_json::from_str(&text).unwrap_or(Value::Null) {
        Value::String(s) => serde_json::from_str(&s).unwrap_or(Value::String(s)),
        v => v,
    }
}

/// The file a file-changing call names.
pub fn call_path(tool: &str, input: &Value) -> String {
    if tool == "apply_patch" {
        let patch = input.get("patch").and_then(Value::as_str).unwrap_or("");
        return thumbs_tools::patch_paths(patch).join(",");
    }
    ["path", "file_path", "file"]
        .iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

/// Every decision point in `trace` whose tool is in `tools`.
pub fn points(trace: &Trace, dir: &Path, tools: &[String]) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::new();
    let mut attempt = 0;
    let (mut changes, mut calls) = (0, 0);
    let mut impure: Vec<String> = Vec::new();
    let mut models: HashMap<u64, (u32, usize, usize, Vec<String>)> = HashMap::new();
    let mut ok: HashMap<String, bool> = HashMap::new();
    for e in &trace.events {
        match &e.kind {
            EventKind::TurnStarted {} => attempt += 1,
            EventKind::ModelCalled { .. } => {
                models.insert(e.seq, (attempt, changes, calls, impure.clone()));
            }
            EventKind::ToolCalled {
                call_id,
                tool,
                input: blob,
                ..
            } => {
                let args = input(dir, blob);
                if tool == "bash" {
                    let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
                    if !read_only(cmd) {
                        impure.push(cmd.to_string());
                    }
                }
                if thumbs_tools::design::FILE_TOOLS.contains(&tool.as_str()) {
                    calls += 1;
                }
                let Some((attempt, changes, calls, impure)) = e.parent.and_then(|p| models.get(&p))
                else {
                    continue;
                };
                let model = e.parent.unwrap_or_default();
                if tools.contains(tool) && !out.iter().any(|p| p.seq == model) {
                    out.push(Point {
                        id: format!("{}-{model}", trace.session),
                        session: trace.session.clone(),
                        seq: model,
                        attempt: *attempt,
                        tool: tool.clone(),
                        path: call_path(tool, &args),
                        call_id: call_id.clone(),
                        recorded_ok: None,
                        earlier_changes: *changes,
                        earlier_calls: *calls,
                        impure: impure.clone(),
                    });
                }
            }
            EventKind::ToolReturned {
                call_id,
                tool,
                ok: worked,
                ..
            } => {
                ok.insert(call_id.clone(), *worked);
                if *worked && thumbs_tools::design::FILE_TOOLS.contains(&tool.as_str()) {
                    changes += 1;
                }
            }
            _ => {}
        }
    }
    for p in &mut out {
        p.recorded_ok = ok.get(&p.call_id).copied();
    }
    out
}

/// Whether a shell command only looks.  Anything not known to be harmless
/// counts as a possible change, so a point is flagged rather than rebuilt
/// wrong in silence.
pub fn read_only(cmd: &str) -> bool {
    let mut bare = String::new();
    let mut quote: Option<char> = None;
    for c in cmd.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => quote = Some(c),
            None => bare.push(c),
        }
    }
    let bare = ["2>&1", "1>&2", "2>/dev/null", ">/dev/null", "&>/dev/null"]
        .iter()
        .fold(bare, |s, r| s.replace(r, " "));
    if bare.contains('>') || bare.contains("<<") || bare.contains('`') || bare.contains("$(") {
        return false;
    }
    bare.split(['|', ';', '&', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .all(segment_reads_only)
}

fn segment_reads_only(seg: &str) -> bool {
    let words: Vec<&str> = seg
        .split_whitespace()
        .skip_while(|w| w.contains('=') && !w.starts_with('-'))
        .collect();
    let Some(&first) = words.first() else {
        return true;
    };
    let has = |flag: &str| words.iter().any(|w| w.starts_with(flag));
    let sub = words.get(1).copied().unwrap_or("");
    match first.rsplit('/').next().unwrap_or(first) {
        "ls" | "cat" | "head" | "tail" | "grep" | "rg" | "wc" | "echo" | "printf" | "pwd"
        | "which" | "file" | "stat" | "tree" | "diff" | "cmp" | "sort" | "uniq" | "cut"
        | "true" | "false" | "cd" | "env" | "date" | "uname" | "whoami" | "type" | "nl"
        | "less" | "more" | "du" | "df" | "basename" | "dirname" | "realpath" | "pytest"
        | "sleep" | "test" | "[" => true,
        "find" => !has("-delete") && !has("-exec") && !has("-fprint") && !has("-ok"),
        "sed" => !has("-i") && !has("--in-place"),
        "awk" => true,
        "python" | "python3" => {
            (sub == "-m" && words.get(2) == Some(&"pytest")) || has("--version")
        }
        "cargo" => {
            matches!(sub, "test" | "build" | "check" | "run" | "clippy" | "tree")
                || (sub == "fmt" && has("--check"))
        }
        "git" => matches!(sub, "status" | "diff" | "log" | "show" | "ls-files"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looking_commands_are_read_only() {
        for c in [
            "ls -la",
            "cat a.py | head -5",
            "python3 -m pytest -q 2>&1 | tail -20",
            "cd /x && cargo test",
            "grep -n \"fn f() -> X\" src/lib.rs",
            "find . -name '*.rs'",
            "sed -n '1,20p' a.py",
            "PYTHONPATH=. pytest",
        ] {
            assert!(read_only(c), "{c}");
        }
    }

    #[test]
    fn changing_commands_are_not() {
        for c in [
            "echo x > a.py",
            "cat <<EOF > a.py\nx\nEOF",
            "sed -i 's/a/b/' a.py",
            "rm a.py",
            "python3 fix.py",
            "find . -name '*.pyc' -delete",
            "cargo fmt",
            "mv a b",
            "git checkout a.py",
            "echo $(touch x)",
        ] {
            assert!(!read_only(c), "{c}");
        }
    }
}
