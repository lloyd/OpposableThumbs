//! The whole-file edit (`builtins.edit_whole`): in lenient mode, an edit
//! whose one change is newText alone replaces the file.  Small models send
//! that shape when they rewrite a file, often with no path, and told to call
//! write instead they spend a model call doing just that.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde_json::Value;
use thumbs_core::ToolCx;

use crate::edit::path_in;
use crate::resolve;

/// The tools whose `path` is a file the session looked at or changed.
const PATH_TOOLS: [&str; 5] = ["read", "write", "edit", "edit_lines", "edit_anchor"];

/// How a missing path was filled in, for the result text.
#[derive(Debug, PartialEq)]
enum Inferred {
    /// The one file the session's trace shows it reading or writing.
    Touched,
    /// The one file in the working directory.
    Only,
}

/// Writes `new` over the file at `given`, or at the path inferred when the
/// call has none.  `no_path` is the error for when nothing can be inferred.
pub(crate) async fn replace(
    cx: &ToolCx,
    given: Option<String>,
    new: &str,
    no_path: String,
) -> Result<(String, bool), String> {
    let (shown, inferred) = match given {
        Some(p) => (p, None),
        None => {
            let root = cx.cwd.clone();
            let trace = trace_of(cx);
            let (p, why) = tokio::task::spawn_blocking(move || infer(&root, trace))
                .await
                .ok()
                .flatten()
                .ok_or(no_path)?;
            (p, Some(why))
        }
    };
    if cx.cancel.is_cancelled() {
        return Err("Operation aborted".into());
    }
    let path = resolve(&shown, &cx.cwd);
    if path.is_dir() {
        return Err(format!(
            "{shown} is a directory, so it can't be written as a file"
        ));
    }
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| format!("Could not create directory {}: {e}", dir.display()))?;
    }
    tokio::fs::write(&path, new)
        .await
        .map_err(|e| format!("Could not write {shown}: {e}"))?;
    let n = new.lines().count();
    let lines = if n == 1 { "line" } else { "lines" };
    let mut msg = format!("Replaced the whole of {shown} with newText ({n} {lines}).");
    match inferred {
        Some(Inferred::Touched) => msg.push_str(&format!(
            " No path was given, and {shown} is the one file this session has read or written."
        )),
        Some(Inferred::Only) => msg.push_str(&format!(
            " No path was given, and {shown} is the one file in the working directory that \
             isn't a test."
        )),
        None => {}
    }
    Ok((msg, true))
}

/// The session's trace dir and id, when it has a trace.  A host with no
/// trace dir (a replay) gets none, not a file named after the session in
/// whatever directory the process runs in.
fn trace_of(cx: &ToolCx) -> Option<(PathBuf, String)> {
    let dir = cx.host.trace_dir();
    (!dir.as_os_str().is_empty()).then(|| (dir, cx.session.clone()))
}

/// The file a pathless whole-file edit means.  What the session has read or
/// written comes first, since that's the file the model has in mind: one
/// such file is the answer, and more than one is ambiguous.  Only a session
/// that hasn't touched a file yet falls back to the working directory, and
/// only when it holds exactly one file.
fn infer(root: &Path, trace: Option<(PathBuf, String)>) -> Option<(String, Inferred)> {
    let touched = trace.map_or_else(BTreeSet::new, |(dir, s)| touched(&dir, &s, root));
    let mut it = touched.into_iter();
    match (it.next(), it.next()) {
        (Some(one), None) => Some((one, Inferred::Touched)),
        (Some(_), Some(_)) => None,
        (None, _) => only_file(root).map(|p| (p, Inferred::Only)),
    }
}

/// Files under `root` the session read or wrote with a call that worked,
/// relative to `root`, as its trace records them.
fn touched(dir: &Path, session: &str, root: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(text) = std::fs::read_to_string(dir.join(format!("{session}.jsonl"))) else {
        return out;
    };
    let real_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut calls: HashMap<String, String> = HashMap::new();
    for v in text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
    {
        let id = v["call_id"].as_str().unwrap_or_default().to_string();
        match v["kind"].as_str() {
            Some("tool.called") if PATH_TOOLS.contains(&v["tool"].as_str().unwrap_or("")) => {
                calls.insert(id, v["input"].as_str().unwrap_or("").to_string());
            }
            Some("tool.returned") if v["ok"] == true => {
                let Some(input) = calls.remove(&id) else {
                    continue;
                };
                let Some(p) =
                    blob_json(dir, &input).and_then(|i| path_in(&i, true).map(String::from))
                else {
                    continue;
                };
                let full = resolve(&p, root);
                let real = full.canonicalize().unwrap_or_else(|_| full.clone());
                let rel = real
                    .strip_prefix(&real_root)
                    .or_else(|_| full.strip_prefix(root));
                if let Ok(rel) = rel {
                    let rel = crate::search::relative(Path::new(""), rel);
                    if kept(&rel) {
                        out.insert(rel);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// A call's input from the blob store, unwrapped once more when the model
/// sent its arguments as a JSON string.
fn blob_json(dir: &Path, r: &str) -> Option<Value> {
    let hex = r.strip_prefix("blob:").unwrap_or(r);
    if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let text = std::fs::read_to_string(dir.join("blobs").join(hex)).ok()?;
    match serde_json::from_str(&text).ok()? {
        Value::String(s) => serde_json::from_str(&s).ok(),
        v => Some(v),
    }
}

/// The one file under `root` that `kept` allows, if there is exactly one.
/// A tree too big to finish walking has no answer.
fn only_file(root: &Path) -> Option<String> {
    const MAX_ENTRIES: usize = 2000;
    let mut found = None;
    for (n, e) in crate::search::walk(root).filter_map(Result::ok).enumerate() {
        if n >= MAX_ENTRIES {
            return None;
        }
        if !e.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = crate::search::relative(root, e.path());
        if kept(&rel) && found.replace(rel).is_some() {
            return None;
        }
    }
    found
}

/// Whether a path (relative, `/`-separated) can be the file a rewrite means:
/// not hidden, not build output and not a test.  A test the model read for
/// reference shouldn't make the file it's rewriting ambiguous.  A test is
/// any name with "test" in it or anything under `tests/`, which is rough
/// but covers how most languages lay them out.
fn kept(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let Some((name, dirs)) = parts.split_last() else {
        return false;
    };
    !name.to_lowercase().contains("test")
        && !dirs.contains(&"tests")
        && !parts
            .iter()
            .any(|p| p.starts_with('.') || *p == "target" || *p == "__pycache__")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Edit;
    use crate::testing::{MockHost, cx_with};
    use serde_json::json;
    use std::fs;
    use std::sync::Arc;
    use thumbs_core::{Builtins, Effect, Tool, ToolResult};
    use thumbs_proto::{Event, EventKind};

    fn whole() -> Edit {
        Edit::new(&Builtins {
            edit_whole: true,
            ..Builtins::default()
        })
    }

    /// A trace for session `s1` in `traces`, with one read or write per
    /// `(tool, path, ok)`.
    fn trace(traces: &Path, calls: &[(&str, &str, bool)]) {
        fs::create_dir_all(traces.join("blobs")).unwrap();
        let mut lines = String::new();
        let mut seq = 0;
        let mut line = |kind: EventKind| {
            seq += 1;
            let e = Event {
                seq,
                parent: None,
                session: "s1".into(),
                at: "2026-12-05T00:00:00.000Z".into(),
                kind,
            };
            lines.push_str(&thumbs_proto::to_line(&e));
            lines.push('\n');
        };
        for (i, (tool, path, ok)) in calls.iter().enumerate() {
            let hex = format!("b{i}");
            let input = json!({"path": path, "content": "x"}).to_string();
            fs::write(traces.join("blobs").join(&hex), input).unwrap();
            line(EventKind::ToolCalled {
                call_id: format!("c{i}"),
                tool: tool.to_string(),
                version: 1,
                args: String::new(),
                input: format!("blob:{hex}"),
            });
            line(EventKind::ToolReturned {
                call_id: format!("c{i}"),
                tool: tool.to_string(),
                ok: *ok,
                ms: 1,
                preview: String::new(),
                output: "blob:none".into(),
                bytes: 0,
                effect: String::new(),
            });
        }
        fs::write(traces.join("s1.jsonl"), lines).unwrap();
    }

    async fn call(dir: &Path, traces: Option<&Path>, input: Value) -> ToolResult {
        let host = MockHost {
            trace_dir: traces.map(Path::to_path_buf),
            ..MockHost::default()
        };
        whole().call(cx_with(dir, Arc::new(host)), input).await
    }

    #[tokio::test]
    async fn new_text_alone_with_a_path_replaces_the_file() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("a.py"), "old\n").unwrap();
        for input in [
            json!({"path": "a.py", "edits": [{"newText": "one\ntwo\n"}]}),
            json!({"path": "a.py", "newText": "one\ntwo\n"}),
            json!({"file_path": "a.py", "edits": {"output_text": "one\ntwo\n"}}),
            json!({"edits": [{"new_string": "one\ntwo\n", "path": "a.py"}]}),
            json!({"path": "a.py", "edits": "[{\"replacement\": \"one\\ntwo\\n\"}]"}),
        ] {
            fs::write(d.path().join("a.py"), "old\n").unwrap();
            let r = call(d.path(), None, input.clone()).await;
            assert!(
                r.ok && r.effect == Effect::Changed,
                "{input}: {}",
                r.content
            );
            assert_eq!(
                r.content,
                "Replaced the whole of a.py with newText (2 lines)."
            );
            assert_eq!(
                fs::read_to_string(d.path().join("a.py")).unwrap(),
                "one\ntwo\n"
            );
        }
    }

    #[tokio::test]
    async fn a_new_file_gets_its_directories() {
        let d = tempfile::tempdir().unwrap();
        let r = call(
            d.path(),
            None,
            json!({"path": "src/deep/lib.rs", "newText": "pub fn f() {}"}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert!(r.content.contains("(1 line)"), "{}", r.content);
        assert_eq!(
            fs::read_to_string(d.path().join("src/deep/lib.rs")).unwrap(),
            "pub fn f() {}"
        );
    }

    #[tokio::test]
    async fn several_changes_with_one_new_text_alone_stay_an_error() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("a.py"), "a b\n").unwrap();
        for input in [
            json!({"path": "a.py", "edits": [{"oldText": "a", "newText": "x"}, {"newText": "y"}]}),
            json!({"path": "a.py", "edits": [{"newText": "x"}, {"newText": "y"}]}),
            json!({"path": "a.py", "newText": "x", "edits": [{"newText": "y"}]}),
        ] {
            let r = call(d.path(), None, input.clone()).await;
            assert!(!r.ok, "{input}: {}", r.content);
            assert!(r.content.contains("call write"), "{}", r.content);
        }
        assert_eq!(fs::read_to_string(d.path().join("a.py")).unwrap(), "a b\n");
    }

    #[tokio::test]
    async fn off_or_strict_it_points_to_write_as_before() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("a.py"), "a\n").unwrap();
        let input = json!({"path": "a.py", "newText": "b\n"});
        let r = Edit::default()
            .call(crate::testing::cx(d.path()), input.clone())
            .await;
        assert!(!r.ok && r.content.contains("call write"), "{}", r.content);
        let strict = Edit::new(&Builtins {
            edit: thumbs_core::EditMode::Strict,
            edit_whole: true,
            ..Builtins::default()
        });
        let r = strict.call(crate::testing::cx(d.path()), input).await;
        assert!(r.content.starts_with("Validation failed"), "{}", r.content);
        assert_eq!(fs::read_to_string(d.path().join("a.py")).unwrap(), "a\n");
    }

    #[tokio::test]
    async fn a_missing_path_is_the_one_file_the_session_touched() {
        let d = tempfile::tempdir().unwrap();
        let t = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join("src")).unwrap();
        for f in ["Cargo.toml", "src/lib.rs", "x_test.rs"] {
            fs::write(d.path().join(f), "old\n").unwrap();
        }
        trace(
            t.path(),
            &[
                ("read", "src/lib.rs", true),
                ("read", "x_test.rs", true),
                ("read", "Cargo.toml", false),
                ("bash", "Cargo.toml", true),
                (
                    "read",
                    &d.path().join("src/lib.rs").display().to_string(),
                    true,
                ),
            ],
        );
        let r = call(
            d.path(),
            Some(t.path()),
            json!({"edits": [{"newText": "new\n"}]}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(
            r.content,
            "Replaced the whole of src/lib.rs with newText (1 line). No path was given, and \
             src/lib.rs is the one file this session has read or written."
        );
        assert_eq!(
            fs::read_to_string(d.path().join("src/lib.rs")).unwrap(),
            "new\n"
        );
        assert_eq!(
            fs::read_to_string(d.path().join("Cargo.toml")).unwrap(),
            "old\n"
        );
    }

    #[tokio::test]
    async fn two_files_touched_is_ambiguous_even_with_one_in_the_dir() {
        let d = tempfile::tempdir().unwrap();
        let t = tempfile::tempdir().unwrap();
        fs::write(d.path().join("a.py"), "old\n").unwrap();
        trace(
            t.path(),
            &[("read", "a.py", true), ("write", "notes/b.md", true)],
        );
        let r = call(d.path(), Some(t.path()), json!({"newText": "new\n"})).await;
        assert!(!r.ok, "{}", r.content);
        assert!(r.content.starts_with("Missing `path`"), "{}", r.content);
        assert_eq!(fs::read_to_string(d.path().join("a.py")).unwrap(), "old\n");
    }

    #[tokio::test]
    async fn untouched_falls_back_to_the_one_file_in_the_dir() {
        let d = tempfile::tempdir().unwrap();
        let t = tempfile::tempdir().unwrap();
        trace(t.path(), &[("read", "/etc/hosts", true)]);
        for f in [
            "two_bucket.py",
            "two_bucket_test.py",
            ".hidden",
            "tests/helper.py",
            "target/out.py",
            "__pycache__/two_bucket.pyc",
        ] {
            let p = d.path().join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "old\n").unwrap();
        }
        for traces in [None, Some(t.path())] {
            let r = call(d.path(), traces, json!({"edits": {"newText": "a\nb\nc"}})).await;
            assert!(r.ok, "{}", r.content);
            assert_eq!(
                r.content,
                "Replaced the whole of two_bucket.py with newText (3 lines). No path was given, \
                 and two_bucket.py is the one file in the working directory that isn't a test."
            );
        }
        fs::write(d.path().join("other.py"), "").unwrap();
        let r = call(d.path(), None, json!({"newText": "x"})).await;
        assert!(
            !r.ok && r.content.starts_with("Missing `path`"),
            "{}",
            r.content
        );
        assert_eq!(
            fs::read_to_string(d.path().join("two_bucket.py")).unwrap(),
            "a\nb\nc"
        );
    }

    #[tokio::test]
    async fn an_empty_dir_has_no_path_to_infer() {
        let d = tempfile::tempdir().unwrap();
        let r = call(d.path(), None, json!({"newText": "x"})).await;
        assert!(
            !r.ok && r.content.starts_with("Missing `path`"),
            "{}",
            r.content
        );
    }

    #[test]
    fn tests_hidden_files_and_build_output_are_not_kept() {
        for rel in [
            "a.py",
            "src/lib.rs",
            "src/main/java/Bowling.java",
            "Cargo.toml",
        ] {
            assert!(kept(rel), "{rel}");
        }
        for rel in [
            "a_test.py",
            "test_a.py",
            "tests/bowling.rs",
            "src/BowlingTest.java",
            ".eslintrc",
            ".meta/example.py",
            "target/debug/x",
            "__pycache__/a.pyc",
        ] {
            assert!(!kept(rel), "{rel}");
        }
    }
}
