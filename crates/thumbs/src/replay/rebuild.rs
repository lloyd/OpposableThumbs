//! Rebuilding the files a session had at a decision point: its starting
//! files, then every earlier successful write and edit, in order.  The file
//! tools are deterministic, so this is the state the model saw, unless a
//! command changed files too (the point is flagged `impure` then).

use std::collections::HashMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use async_trait::async_trait;
use serde_json::Value;
use thumbs_core::{EditMode, Host, Tool, ToolCx, ToolResult};
use thumbs_proto::{EventKind, Seq, SessionId, SessionInfo, ToolSource, ToolSpec};
use thumbs_tools::design::FILE_TOOLS;
use thumbs_trace::Trace;
use tokio_util::sync::CancellationToken;

use super::scan;

/// A session's starting files, and the test files the bench puts back
/// before each retry.
#[derive(Clone, Debug)]
pub struct Stub {
    pub dir: PathBuf,
    pub tests: Vec<String>,
}

/// Where a session's starting files are.  `root` is a JSON file mapping
/// session ids to directories, a directory with one subdirectory per
/// session, or a Polyglot checkout, where a session named
/// `...-<lang>-<exercise>` starts from `<lang>/exercises/practice/<exercise>`.
pub fn find_stub(root: &Path, session: &str) -> anyhow::Result<Stub> {
    let dir = if root.is_file() {
        let text = std::fs::read_to_string(root)?;
        let map: HashMap<String, String> = serde_json::from_str(&text)
            .with_context(|| format!("{} isn't a JSON map of session to dir", root.display()))?;
        let Some(d) = map.get(session) else {
            bail!("{} has no entry for {session}", root.display());
        };
        root.parent().unwrap_or(Path::new(".")).join(d)
    } else if root.join(session).is_dir() {
        root.join(session)
    } else {
        polyglot(root, session)
            .with_context(|| format!("no starting files for {session} under {}", root.display()))?
    };
    let tests = std::fs::read_to_string(dir.join(".meta/config.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| {
            let list = v["files"]["test"].as_array()?.clone();
            Some(
                list.iter()
                    .filter_map(|t| t.as_str().map(String::from))
                    .collect(),
            )
        })
        .unwrap_or_default();
    Ok(Stub { dir, tests })
}

fn polyglot(root: &Path, session: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let lang = entry.file_name().to_string_lossy().into_owned();
        let Some(at) = session.rfind(&format!("-{lang}-")) else {
            continue;
        };
        let task = &session[at + lang.len() + 2..];
        let dir = entry.path().join("exercises/practice").join(task);
        if dir.is_dir() {
            return Some(dir);
        }
    }
    None
}

/// Copies a tree, leaving out what the agent never saw: `.meta` holds the
/// reference solution, and build output and git state aren't files it edits.
pub fn copy_dir(src: &Path, dst: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if [".meta", "target", ".git", "__pycache__", ".pytest_cache"]
            .iter()
            .any(|n| name == *n)
        {
            continue;
        }
        let to = dst.join(&name);
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

/// A host for tools run outside a node.  The file tools never reach it.
pub struct NullHost;

#[async_trait]
impl Host for NullHost {
    async fn invoke(&self, _: &ToolCx, name: &str, _: Value) -> ToolResult {
        ToolResult::err(format!("{name} can't be called during a replay"))
    }
    fn emit(&self, _: &SessionId, _: Option<Seq>, _: EventKind) -> Seq {
        0
    }
    async fn spawn_agent(
        &self,
        _: &SessionId,
        _: &str,
        _: &str,
        _: Option<Value>,
    ) -> anyhow::Result<SessionId> {
        bail!("no subagents during a replay")
    }
    async fn send(&self, _: &SessionId, _: &str, _: &str) -> anyhow::Result<()> {
        bail!("no messages during a replay")
    }
    fn sessions(&self) -> Vec<SessionInfo> {
        Vec::new()
    }
    fn tools(&self) -> Vec<ToolSpec> {
        Vec::new()
    }
    async fn put_tool(&self, _: ToolSpec, _: ToolSource) -> anyhow::Result<u32> {
        bail!("no tool changes during a replay")
    }
    fn trace_dir(&self) -> PathBuf {
        PathBuf::new()
    }
}

/// The tools that made a session's recorded changes, edit in the mode its
/// config recorded.  Only file tools: a replay never runs a command.
pub fn recorded_tools(config: &Value) -> HashMap<String, Arc<dyn Tool>> {
    let mode: EditMode =
        serde_json::from_value(config["builtins"]["edit"].clone()).unwrap_or(EditMode::Lenient);
    // Pi's edit leaves a loose match's lines in their loose form, so a
    // session that ran it is rebuilt with it.
    let text = serde_json::from_value(config["builtins"]["text"].clone()).unwrap_or_default();
    let b = thumbs_core::Builtins {
        edit: if mode == EditMode::Strict {
            mode
        } else {
            EditMode::Lenient
        },
        text,
        edit_whole: config["builtins"]["edit_whole"].as_bool().unwrap_or(false),
        ..Default::default()
    };
    let mut tools = thumbs_tools::pi_tools_with(&b);
    tools.push(Arc::new(thumbs_tools::EditLines));
    tools.push(Arc::new(thumbs_tools::EditAnchor));
    tools.push(Arc::new(thumbs_tools::ApplyPatch));
    tools
        .into_iter()
        .map(|t| (t.spec().name, t))
        .filter(|(n, _)| FILE_TOOLS.contains(&n.as_str()))
        .collect()
}

/// Moves paths under the recorded session's working directory into the
/// replay's, so a call naming an absolute path lands in the copy.
pub struct Local {
    from: Vec<String>,
    to: String,
    dir: PathBuf,
}

impl Local {
    pub fn new(cwd: &str, dir: &Path) -> Local {
        let mut from = vec![cwd.to_string()];
        if let Some(short) = cwd.strip_prefix("/private") {
            from.push(short.to_string());
        }
        Local {
            from,
            to: dir.display().to_string(),
            dir: dir.to_path_buf(),
        }
    }

    pub fn fix(&self, v: &mut Value) {
        match v {
            Value::String(s) => {
                for f in &self.from {
                    if !f.is_empty() && s.contains(f.as_str()) {
                        *s = s.replace(f.as_str(), &self.to);
                    }
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|x| self.fix(x)),
            Value::Object(o) => o.values_mut().for_each(|x| self.fix(x)),
            _ => {}
        }
    }

    /// Refuses a call that would touch a file outside the copy, so a replay
    /// can never write where the original session ran.
    fn confined(&self, tool: &str, input: &Value) -> Result<(), String> {
        let paths = match tool {
            "apply_patch" => scan::call_path(tool, input)
                .split(',')
                .filter(|p| !p.is_empty())
                .map(String::from)
                .collect(),
            _ => vec![scan::call_path(tool, input)],
        };
        for p in paths {
            let path = Path::new(p.trim());
            let inside = if path.is_absolute() {
                path.starts_with(&self.dir)
            } else {
                !p.trim().starts_with('~')
            };
            if !inside || path.components().any(|c| c == Component::ParentDir) {
                return Err(format!("{p} is outside the replay's copy of the work dir"));
            }
        }
        Ok(())
    }

    /// Runs one call on the copy.  `raw` is the arguments as the model sent them.
    pub async fn apply(&self, tool: &Arc<dyn Tool>, name: &str, raw: &str) -> ToolResult {
        let mut input = match serde_json::from_str::<Value>(raw) {
            Ok(Value::String(s)) => serde_json::from_str(&s).unwrap_or(Value::String(s)),
            Ok(v) => v,
            Err(_) => Value::String(raw.to_string()),
        };
        self.fix(&mut input);
        if let Err(e) = self.confined(name, &input) {
            return ToolResult::err(e);
        }
        let cx = ToolCx {
            session: "replay".into(),
            cwd: self.dir.clone(),
            call_seq: 0,
            host: Arc::new(NullHost),
            cancel: CancellationToken::new(),
        };
        tool.call(cx, input).await
    }
}

/// What a rebuild found besides the files.
#[derive(Default, Debug)]
pub struct Rebuilt {
    /// Recorded changes that didn't apply the same way again.
    pub drift: Vec<String>,
    /// For each recorded `read`, by call id, what each design's own `read`
    /// shows of the file at that moment (`None` where it's the plain read).
    pub reads: HashMap<String, Vec<Option<String>>>,
    /// The recorded output of each of those reads, to find it in the history.
    pub outputs: HashMap<String, String>,
}

/// Puts the files at `point` into `dir`, which holds the starting files.
pub async fn rebuild(
    trace: &Trace,
    trace_dir: &Path,
    point: Seq,
    stub: &Stub,
    dir: &Path,
    reads: &[Option<Arc<dyn Tool>>],
) -> anyhow::Result<Rebuilt> {
    let mut out = Rebuilt::default();
    let mut tools = HashMap::new();
    let mut local = Local::new("", dir);
    let mut calls: HashMap<String, (String, Value)> = HashMap::new();
    let mut turns = 0;
    for e in trace.events.iter().take_while(|e| e.seq < point) {
        match &e.kind {
            EventKind::SessionOpened { cwd, config, .. } => {
                tools = recorded_tools(config);
                local = Local::new(cwd, dir);
            }
            EventKind::TurnStarted {} => {
                turns += 1;
                if turns > 1 {
                    for t in &stub.tests {
                        let _ = std::fs::copy(stub.dir.join(t), dir.join(t));
                    }
                }
            }
            EventKind::ToolCalled {
                call_id,
                tool,
                input,
                ..
            } => {
                calls.insert(
                    call_id.clone(),
                    (tool.clone(), scan::input(trace_dir, input)),
                );
            }
            EventKind::ToolReturned {
                call_id,
                tool,
                ok: true,
                output,
                ..
            } => {
                let Some((_, input)) = calls.get(call_id) else {
                    continue;
                };
                let raw = input.to_string();
                if tool == "read" && reads.iter().any(Option::is_some) {
                    let mut seen = Vec::new();
                    for r in reads {
                        seen.push(match r {
                            Some(r) => Some(local.apply(r, "read", &raw).await)
                                .filter(|res| res.ok)
                                .map(|res| res.content),
                            None => None,
                        });
                    }
                    out.reads.insert(call_id.clone(), seen);
                    let recorded = thumbs_trace::blob(trace_dir, output).unwrap_or_default();
                    out.outputs.insert(call_id.clone(), recorded);
                } else if let Some(t) = tools.get(tool) {
                    let r = local.apply(t, tool, &raw).await;
                    if !r.ok {
                        out.drift.push(format!(
                            "seq {}: the recorded {tool} worked but fails on replay: {}",
                            e.seq,
                            thumbs_core::preview(&r.content)
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stubs_come_from_a_map_a_dir_or_a_polyglot_checkout() {
        let d = tempfile::tempdir().unwrap();
        let ex = d.path().join("python/exercises/practice/two-fer");
        std::fs::create_dir_all(ex.join(".meta")).unwrap();
        std::fs::write(
            ex.join(".meta/config.json"),
            r#"{"files": {"solution": ["two_fer.py"], "test": ["two_fer_test.py"]}}"#,
        )
        .unwrap();
        let s = find_stub(d.path(), "ot-20261205-python-two-fer").unwrap();
        assert_eq!(s.dir, ex);
        assert_eq!(s.tests, ["two_fer_test.py"]);
        std::fs::create_dir_all(d.path().join("sess")).unwrap();
        assert_eq!(
            find_stub(d.path(), "sess").unwrap().dir,
            d.path().join("sess")
        );
        let map = d.path().join("map.json");
        std::fs::write(&map, r#"{"x": "python/exercises/practice/two-fer"}"#).unwrap();
        assert_eq!(find_stub(&map, "x").unwrap().tests, ["two_fer_test.py"]);
        assert!(find_stub(d.path(), "ot-rust-nope").is_err());
    }

    #[test]
    fn copies_leave_out_the_reference_solution() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src");
        std::fs::create_dir_all(src.join(".meta")).unwrap();
        std::fs::create_dir_all(src.join("tests")).unwrap();
        std::fs::write(src.join(".meta/example.py"), "answer").unwrap();
        std::fs::write(src.join("tests/t.rs"), "t").unwrap();
        copy_dir(&src, &d.path().join("dst")).unwrap();
        assert!(d.path().join("dst/tests/t.rs").exists());
        assert!(!d.path().join("dst/.meta").exists());
    }

    #[tokio::test]
    async fn calls_land_in_the_copy_and_never_outside_it() {
        let d = tempfile::tempdir().unwrap();
        let local = Local::new("/private/var/tmp/ot-x", d.path());
        let write = recorded_tools(&json!({}))["write"].clone();
        let r = local
            .apply(
                &write,
                "write",
                r#"{"path": "/var/tmp/ot-x/a.py", "content": "x"}"#,
            )
            .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(std::fs::read_to_string(d.path().join("a.py")).unwrap(), "x");
        for bad in [
            r#"{"path": "/etc/x", "content": "x"}"#,
            r#"{"path": "../x", "content": "x"}"#,
            r#"{"path": "~/x", "content": "x"}"#,
        ] {
            let r = local.apply(&write, "write", bad).await;
            assert!(!r.ok && r.content.contains("outside"), "{bad}");
        }
        let wrapped = serde_json::to_string(r#"{"path": "b.py", "content": "y"}"#).unwrap();
        assert!(local.apply(&write, "write", &wrapped).await.ok);
        let mut v = json!({"path": "a.py"});
        Local::new("", d.path()).fix(&mut v);
        assert_eq!(v, json!({"path": "a.py"}), "no cwd moves nothing");
    }

    #[tokio::test]
    async fn a_session_that_ran_pis_words_is_rebuilt_with_them() {
        let d = tempfile::tempdir().unwrap();
        let local = &Local::new("/w", d.path());
        let words = |config: Value| async move {
            let tools = recorded_tools(&config);
            let edit = local.apply(&tools["edit"], "edit", r#"{"path": "a.py"}"#);
            let write = local.apply(
                &tools["write"],
                "write",
                r#"{"path": "a.py", "content": ""}"#,
            );
            (edit.await.content, write.await.content)
        };
        let (edit, write) = words(json!({"builtins": {"edit": "strict", "text": "pi"}})).await;
        assert!(edit.contains("\n  - edits: missing\n"), "{edit}");
        assert_eq!(write, "Successfully wrote to a.py");
        let (edit, write) = words(json!({"builtins": {"edit": "strict"}})).await;
        assert!(!edit.contains(": missing"), "{edit}");
        assert_ne!(
            write, "Successfully wrote to a.py",
            "an older session is thumbs'"
        );
    }
}
