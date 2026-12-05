//! `apply_patch`: a unified diff, or Codex's `*** Begin Patch` form, since
//! models trained on either harness send it.  Diffs are what models see
//! most of in training, but they get line counts and context whitespace
//! wrong, so headers' counts are ignored and context is matched exactly,
//! then ignoring trailing spaces, then ignoring all spacing.

use std::collections::BTreeMap;
use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;

use crate::numbered::{LineStyle, Text};
use crate::{Args, builtin, finish_change, resolve};

pub struct ApplyPatch;

#[async_trait]
impl Tool for ApplyPatch {
    fn spec(&self) -> ToolSpec {
        builtin(
            "apply_patch",
            "Change files with a patch in unified diff format. Each file starts with \
             `--- a/<path>` and `+++ b/<path>` lines, then one or more hunks: an `@@` line, then \
             lines starting with a space (unchanged context), `-` (removed) or `+` (added). Give \
             two or three lines of context around each change. Line numbers in `@@` lines are \
             only hints, and context is matched even if its spacing is a little off. Use \
             `--- /dev/null` to create a file and `+++ /dev/null` to delete one. One patch can \
             change several files, and nothing is written unless every hunk applies.",
            json!({
                "type": "object",
                "properties": {
                    "patch": {"type": "string", "description": "The patch, in unified diff format"}
                },
                "required": ["patch"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        finish_change(apply_patch(&cx, input).await)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Keep,
    Del,
    Add,
}

#[derive(Debug, Default)]
struct Hunk {
    /// The old start line from `@@ -l,c`, a hint.
    line: Option<usize>,
    /// Text after a Codex-style `@@`, naming a line the hunk comes after.
    after: Option<String>,
    ops: Vec<(Op, String)>,
}

#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Update,
    Add,
    Delete,
}

#[derive(Debug)]
struct FilePatch {
    path: String,
    kind: Kind,
    move_to: Option<String>,
    hunks: Vec<Hunk>,
}

fn clean_path(p: &str) -> String {
    let p = p.split('\t').next().unwrap_or(p).trim();
    let p = p.trim_matches('"');
    p.strip_prefix("a/")
        .or_else(|| p.strip_prefix("b/"))
        .unwrap_or(p)
        .to_string()
}

/// `@@ -12,3 +12,4 @@` to 12, and Codex's `@@ def f():` to its context line.
fn hunk_header(line: &str) -> Hunk {
    let rest = line.trim_start_matches('@').trim();
    let mut h = Hunk::default();
    if let Some(old) = rest.strip_prefix('-') {
        let n = old.split([',', ' ']).next().unwrap_or("");
        h.line = n.parse().ok();
    } else if !rest.is_empty() {
        h.after = Some(rest.trim_end_matches('@').trim().to_string());
    }
    h
}

fn parse(patch: &str) -> Result<Vec<FilePatch>, String> {
    let mut files: Vec<FilePatch> = Vec::new();
    let lines: Vec<&str> = patch
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let start = |files: &mut Vec<FilePatch>, path: String, kind: Kind| {
        files.push(FilePatch {
            path,
            kind,
            move_to: None,
            hunks: Vec::new(),
        });
    };
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let next = lines.get(i).copied().unwrap_or("");
        if let Some(p) = line.strip_prefix("*** Update File:") {
            start(&mut files, clean_path(p), Kind::Update);
        } else if let Some(p) = line.strip_prefix("*** Add File:") {
            start(&mut files, clean_path(p), Kind::Add);
        } else if let Some(p) = line.strip_prefix("*** Delete File:") {
            start(&mut files, clean_path(p), Kind::Delete);
        } else if let Some(p) = line.strip_prefix("*** Move to:") {
            if let Some(f) = files.last_mut() {
                f.move_to = Some(clean_path(p));
            }
        } else if line.starts_with("***") {
            continue;
        } else if let (Some(old), Some(new)) =
            (line.strip_prefix("--- "), next.strip_prefix("+++ "))
        {
            i += 1;
            let (old, new) = (clean_path(old), clean_path(new));
            match (old.as_str(), new.as_str()) {
                ("/dev/null", _) => start(&mut files, new, Kind::Add),
                (_, "/dev/null") => start(&mut files, old, Kind::Delete),
                _ => start(&mut files, new, Kind::Update),
            }
        } else if line.starts_with("@@") {
            let f = files.last_mut().ok_or(
                "The patch has an @@ hunk before any file header (--- a/path, +++ b/path)",
            )?;
            f.hunks.push(hunk_header(line));
        } else if [
            "diff ",
            "index ",
            "new file",
            "deleted file",
            "similarity",
            "rename ",
            "old mode",
            "new mode",
            "\\ ",
        ]
        .iter()
        .any(|p| line.starts_with(p))
        {
            continue;
        } else if let Some(f) = files.last_mut() {
            let (op, text) = match line.chars().next() {
                Some('+') => (Op::Add, &line[1..]),
                Some('-') => (Op::Del, &line[1..]),
                Some(' ') => (Op::Keep, &line[1..]),
                _ => (Op::Keep, line),
            };
            if f.hunks.is_empty() {
                f.hunks.push(Hunk::default());
            }
            f.hunks.last_mut().unwrap().ops.push((op, text.to_string()));
        }
    }
    if files.is_empty() {
        return Err(
            "No file in the patch: start each file with `--- a/<path>` and `+++ b/<path>`".into(),
        );
    }
    Ok(files)
}

/// The files a patch touches, for tools that list edits.
pub fn patch_paths(patch: &str) -> Vec<String> {
    parse(patch)
        .map(|fs| fs.into_iter().map(|f| f.path).collect())
        .unwrap_or_default()
}

fn squeeze(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// How loosely a line matched: exact, ignoring trailing space, ignoring all
/// spacing.
fn same(level: u8, a: &str, b: &str) -> bool {
    match level {
        0 => a == b,
        1 => a.trim_end() == b.trim_end(),
        _ => squeeze(a) == squeeze(b),
    }
}

/// Where `old` sits in `lines`, at the strictest level that finds it,
/// nearest `hint`, preferring places at or after `from`.
fn find(lines: &[String], old: &[&str], from: usize, hint: Option<usize>) -> Option<(usize, u8)> {
    if old.len() > lines.len() {
        return None;
    }
    for level in 0..3 {
        let hits: Vec<usize> = (0..=lines.len() - old.len())
            .filter(|&i| {
                old.iter()
                    .enumerate()
                    .all(|(k, o)| same(level, &lines[i + k], o))
            })
            .collect();
        let after: Vec<usize> = hits.iter().copied().filter(|&i| i >= from).collect();
        let pool = if after.is_empty() { &hits } else { &after };
        let best = match hint {
            Some(h) => pool.iter().copied().min_by_key(|&i| i.abs_diff(h)),
            None => pool.first().copied(),
        };
        if let Some(i) = best {
            return Some((i, level));
        }
    }
    None
}

fn not_found(text: &Text, old: &[&str], n: usize, shown: &str) -> String {
    let first = old.iter().find(|l| !l.trim().is_empty()).unwrap_or(&"");
    let near = text
        .lines
        .iter()
        .position(|l| !first.trim().is_empty() && squeeze(l).contains(&squeeze(first)));
    let tail = match near {
        Some(i) => format!(
            " The nearest match for its first line, with the file's lines numbered:\n{}",
            text.region(i.saturating_sub(2), i + old.len() + 2, LineStyle::Numbers)
        ),
        None => " Read the file and make the context lines match it.".into(),
    };
    format!(
        "Hunk {n} for {shown} doesn't match the file: its context and removed lines weren't \
         found, even ignoring spacing. Nothing was written.{tail}"
    )
}

/// Applies one file's hunks in order, returning how many matched loosely.
fn apply_hunks(text: &mut Text, hunks: &[Hunk], shown: &str) -> Result<usize, String> {
    let mut loose = 0;
    let mut cursor = 0;
    for (n, h) in hunks.iter().enumerate() {
        let old: Vec<&str> = h
            .ops
            .iter()
            .filter(|(op, _)| *op != Op::Add)
            .map(|(_, t)| t.as_str())
            .collect();
        let after = h.after.as_ref().and_then(|a| {
            let a = a.trim();
            text.lines[cursor.min(text.lines.len())..]
                .iter()
                .position(|l| l.trim() == a)
                .map(|i| cursor + i + 1)
        });
        let hint = h.line.map(|l| l.saturating_sub(1)).or(after);
        let at = if old.is_empty() {
            hint.unwrap_or(text.lines.len()).min(text.lines.len())
        } else {
            let (at, level) = find(&text.lines, &old, after.unwrap_or(cursor), hint)
                .ok_or_else(|| not_found(text, &old, n + 1, shown))?;
            loose += usize::from(level > 0);
            at
        };
        let mut new = Vec::new();
        let mut j = at;
        for (op, t) in &h.ops {
            match op {
                Op::Keep => {
                    new.push(text.lines[j].clone());
                    j += 1;
                }
                Op::Del => j += 1,
                Op::Add => new.push(t.clone()),
            }
        }
        cursor = at + new.len();
        text.lines.splice(at..j, new);
    }
    Ok(loose)
}

async fn apply_patch(cx: &ToolCx, input: Value) -> Result<String, String> {
    let args = Args::new(input)?;
    let patch = match args.opt_str("patch")? {
        Some(p) => p,
        None => args.str("input")?,
    };
    let files = parse(patch)?;
    let mut out: BTreeMap<PathBuf, Option<Text>> = BTreeMap::new();
    let mut said = Vec::new();
    for f in &files {
        let path = resolve(&f.path, &cx.cwd);
        let current = match out.get(&path) {
            Some(t) => t.clone(),
            None => match tokio::fs::read(&path).await {
                Ok(b) => Some(Text::parse(&String::from_utf8_lossy(&b))),
                Err(_) => None,
            },
        };
        match f.kind {
            Kind::Add => {
                let lines: Vec<String> = f
                    .hunks
                    .iter()
                    .flat_map(|h| &h.ops)
                    .filter(|(op, _)| *op != Op::Del)
                    .map(|(_, t)| t.clone())
                    .collect();
                let existed = current.is_some();
                out.insert(
                    path,
                    Some(Text {
                        lines,
                        newline_at_end: true,
                        crlf: false,
                        bom: false,
                    }),
                );
                said.push(if existed {
                    format!("replaced {}", f.path)
                } else {
                    format!("added {}", f.path)
                });
            }
            Kind::Delete => {
                if current.is_none() {
                    return Err(format!("Can't delete {}: it doesn't exist", f.path));
                }
                out.insert(path, None);
                said.push(format!("deleted {}", f.path));
            }
            Kind::Update => {
                let mut text = current.ok_or_else(|| {
                    format!(
                        "File not found: {}. To create it, use `--- /dev/null` and `+++ b/{}`",
                        f.path, f.path
                    )
                })?;
                let loose = apply_hunks(&mut text, &f.hunks, &f.path)?;
                let n = f.hunks.len();
                let mut what = format!(
                    "updated {} ({n} hunk{}",
                    f.path,
                    if n == 1 { "" } else { "s" }
                );
                if loose > 0 {
                    what.push_str(&format!(", {loose} matched ignoring spacing"));
                }
                what.push(')');
                match &f.move_to {
                    Some(to) => {
                        out.insert(path, None);
                        out.insert(resolve(to, &cx.cwd), Some(text));
                        what.push_str(&format!(" and moved it to {to}"));
                    }
                    None => {
                        out.insert(path, Some(text));
                    }
                }
                said.push(what);
            }
        }
    }
    for (path, text) in &out {
        let r = match text {
            Some(t) => {
                if let Some(dir) = path.parent() {
                    let _ = tokio::fs::create_dir_all(dir).await;
                }
                tokio::fs::write(path, t.render()).await
            }
            None => tokio::fs::remove_file(path).await,
        };
        r.map_err(|e| format!("Could not write {}: {e}", path.display()))?;
    }
    Ok(format!("Applied the patch: {}.", said.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::cx;

    async fn run(files: &[(&str, &str)], patch: &str) -> (ToolResult, tempfile::TempDir) {
        let d = tempfile::tempdir().unwrap();
        for (p, t) in files {
            std::fs::write(d.path().join(p), t).unwrap();
        }
        let r = ApplyPatch.call(cx(d.path()), json!({"patch": patch})).await;
        (r, d)
    }

    fn read(d: &tempfile::TempDir, p: &str) -> String {
        std::fs::read_to_string(d.path().join(p)).unwrap()
    }

    const FILE: &str = "def f():\n    return 1\n\n\ndef g():\n    return 2\n";

    #[tokio::test]
    async fn applies_a_unified_diff_with_wrong_counts() {
        let patch =
            "--- a/f.py\n+++ b/f.py\n@@ -5,9 +5,9 @@\n def g():\n-    return 2\n+    return 3\n";
        let (r, d) = run(&[("f.py", FILE)], patch).await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(read(&d, "f.py"), FILE.replace("return 2", "return 3"));
    }

    #[tokio::test]
    async fn context_matches_loosely_and_keeps_the_files_spacing() {
        let patch = "--- f.py\n+++ f.py\n@@\n def f():\n-  return 1\n+    return 10\n";
        let (r, d) = run(&[("f.py", FILE)], patch).await;
        assert!(r.ok, "{}", r.content);
        assert!(r.content.contains("matched ignoring spacing"));
        assert!(read(&d, "f.py").starts_with("def f():\n    return 10\n"));
    }

    #[tokio::test]
    async fn codex_form_adds_updates_and_deletes() {
        let patch = "*** Begin Patch\n*** Update File: f.py\n@@ def g():\n-    return 2\n+    return 4\n*** Add File: new.py\n+x = 1\n*** Delete File: old.py\n*** End Patch";
        let (r, d) = run(&[("f.py", FILE), ("old.py", "")], patch).await;
        assert!(r.ok, "{}", r.content);
        assert!(read(&d, "f.py").ends_with("    return 4\n"));
        assert_eq!(read(&d, "new.py"), "x = 1\n");
        assert!(!d.path().join("old.py").exists());
    }

    #[tokio::test]
    async fn dev_null_creates_and_a_bad_hunk_writes_nothing() {
        let patch = "--- /dev/null\n+++ b/n.py\n@@ -0,0 +1,2 @@\n+a\n+b\n--- a/f.py\n+++ b/f.py\n@@ -1 +1 @@\n-def nope():\n+def yes():\n";
        let (r, d) = run(&[("f.py", FILE)], patch).await;
        assert!(!r.ok);
        assert!(r.content.contains("Hunk 1 for f.py"), "{}", r.content);
        assert!(!d.path().join("n.py").exists());
        let (r, d) = run(&[], "--- /dev/null\n+++ b/n.py\n@@ -0,0 +1,2 @@\n+a\n+b\n").await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(read(&d, "n.py"), "a\nb\n");
    }

    #[tokio::test]
    async fn hunks_apply_in_order_and_missing_prefixes_are_context() {
        let patch = "--- a/f.py\n+++ b/f.py\n@@ -1,2 +1,2 @@\n def f():\n-    return 1\n+    return 5\n@@ -5,2 +5,2 @@\ndef g():\n-    return 2\n+    return 6\n";
        let (r, d) = run(&[("f.py", FILE)], patch).await;
        assert!(r.ok, "{}", r.content);
        let out = read(&d, "f.py");
        assert!(
            out.contains("return 5") && out.contains("return 6"),
            "{out}"
        );
        assert_eq!(patch_paths(patch), ["f.py"]);
    }

    #[tokio::test]
    async fn a_patch_without_files_says_how() {
        let (r, _) = run(&[], "-a\n+b\n").await;
        assert!(!r.ok && r.content.contains("--- a/<path>"));
    }
}
