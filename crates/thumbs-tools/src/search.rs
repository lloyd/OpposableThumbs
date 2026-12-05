//! Pi's read-only tools, `grep`, `find` and `ls`, in Rust: the `ignore`
//! crate walks like ripgrep and fd do (respecting .gitignore, showing dotfiles,
//! skipping .git), so no external binary has to be installed.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;
use tokio_util::sync::CancellationToken;

use crate::truncate::{self, MAX_BYTES, MAX_LINE_CHARS};
use crate::{Args, builtin, finish, resolve};

const GREP_LIMIT: usize = 100;
const FIND_LIMIT: usize = 1000;
const LS_LIMIT: usize = 500;

/// A glob as ripgrep's `--glob` reads it: with a `/` it matches the path
/// below the search root, without one it matches a name at any depth, and a
/// leading `!` excludes.
struct PathGlob {
    matcher: GlobMatcher,
    whole_path: bool,
    negate: bool,
}

impl PathGlob {
    fn new(pattern: &str, case_insensitive: bool) -> Result<Self, String> {
        let (negate, mut p) = match pattern.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, pattern),
        };
        while let Some(rest) = p.strip_prefix("./") {
            p = rest;
        }
        let p = p.strip_prefix('/').unwrap_or(p);
        let matcher = GlobBuilder::new(p)
            .literal_separator(true)
            .case_insensitive(case_insensitive)
            .build()
            .map_err(|e| format!("Invalid glob `{pattern}`: {e}"))?
            .compile_matcher();
        Ok(PathGlob {
            matcher,
            whole_path: p.contains('/'),
            negate,
        })
    }

    fn matches(&self, rel: &str) -> bool {
        let target = if self.whole_path {
            rel
        } else {
            rel.rsplit('/').next().unwrap_or(rel)
        };
        self.matcher.is_match(target) != self.negate
    }
}

pub(crate) fn walk(root: &Path) -> ignore::Walk {
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|e| e.file_name() != ".git")
        .build()
}

pub(crate) fn relative(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Joins result lines under the byte cap and appends any notices, Pi style.
fn report(lines: &[String], mut notices: Vec<String>) -> String {
    let t = truncate::head(&lines.join("\n"), usize::MAX, MAX_BYTES);
    if t.by.is_some() {
        notices.push(format!("{} limit reached", truncate::size(MAX_BYTES)));
    }
    if notices.is_empty() {
        t.content
    } else {
        format!("{}\n\n[{}]", t.content, notices.join(". "))
    }
}

async fn blocking<F>(f: F) -> Result<String, String>
where
    F: FnOnce() -> Result<String, String> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| format!("Search failed: {e}"))?
}

const ABORTED: &str = "Operation aborted";

pub struct Grep;

#[async_trait]
impl Tool for Grep {
    fn spec(&self) -> ToolSpec {
        builtin(
            "grep",
            &format!(
                "Search file contents for a regex or literal text. Returns matching lines as \
                 path:line: text, skipping files ignored by .gitignore. Stops at {GREP_LIMIT} \
                 matches or {}KB by default; lines longer than {MAX_LINE_CHARS} characters are cut.",
                MAX_BYTES / 1024
            ),
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Regular expression, or plain text with literal set"},
                    "path": {"type": "string", "description": "File or directory to search (default: the working directory)"},
                    "glob": {"type": "string", "description": "Only search files matching this glob, such as *.rs (any depth) or src/**/*.rs"},
                    "ignoreCase": {"type": "boolean", "description": "Match regardless of case (default false)"},
                    "literal": {"type": "boolean", "description": "Treat pattern as plain text, not a regex (default false)"},
                    "context": {"type": "integer", "description": "Lines to show before and after each match (default 0)"},
                    "limit": {"type": "integer", "description": format!("Most matches to return (default {GREP_LIMIT})")}
                },
                "required": ["pattern"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        finish(grep(&cx, input).await)
    }
}

struct GrepJob {
    root: PathBuf,
    is_dir: bool,
    re: Regex,
    glob: Option<PathGlob>,
    context: usize,
    limit: usize,
    cancel: CancellationToken,
}

async fn grep(cx: &ToolCx, input: Value) -> Result<String, String> {
    let args = Args::new(input)?;
    let pattern = args.str("pattern")?;
    let shown = args.opt_str("path")?.unwrap_or(".");
    let literal = args.opt_bool("literal")?.unwrap_or(false);
    let source = if literal {
        regex::escape(pattern)
    } else {
        pattern.to_string()
    };
    let re = RegexBuilder::new(&source)
        .case_insensitive(args.opt_bool("ignoreCase")?.unwrap_or(false))
        .build()
        .map_err(|e| {
            format!("Invalid regex `{pattern}`: {e}\nSet literal to true to search for the text as written.")
        })?;
    let glob = args
        .opt_str("glob")?
        .map(|g| PathGlob::new(g, false))
        .transpose()?;
    let root = resolve(shown, &cx.cwd);
    let meta = std::fs::metadata(&root).map_err(|_| format!("Path not found: {shown}"))?;
    let job = GrepJob {
        root,
        is_dir: meta.is_dir(),
        re,
        glob,
        context: args.opt_usize("context")?.unwrap_or(0),
        limit: args.opt_usize("limit")?.unwrap_or(GREP_LIMIT).max(1),
        cancel: cx.cancel.clone(),
    };
    blocking(move || job.run()).await
}

impl GrepJob {
    fn run(self) -> Result<String, String> {
        let files: Vec<PathBuf> = if self.is_dir {
            walk(&self.root)
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .map(ignore::DirEntry::into_path)
                .collect()
        } else {
            vec![self.root.clone()]
        };
        let mut out: Vec<String> = Vec::new();
        let mut bytes = 0;
        let mut found = 0;
        let mut limit_hit = false;
        let mut cut_lines = false;
        for file in files {
            if self.cancel.is_cancelled() {
                return Err(ABORTED.into());
            }
            let rel = if self.is_dir {
                relative(&self.root, &file)
            } else {
                file.file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
            };
            if self.is_dir && self.glob.as_ref().is_some_and(|g| !g.matches(&rel)) {
                continue;
            }
            let Ok(data) = std::fs::read(&file) else {
                continue;
            };
            if data[..data.len().min(8192)].contains(&0) {
                continue;
            }
            let text = String::from_utf8_lossy(&data);
            if found == self.limit {
                // Only to say whether the limit cut anything off.
                if text.lines().any(|l| self.re.is_match(l)) {
                    limit_hit = true;
                    break;
                }
                continue;
            }
            let lines: Vec<&str> = text.lines().collect();
            let room = self.limit - found;
            let mut hits = lines
                .iter()
                .enumerate()
                .filter(|(_, l)| self.re.is_match(l))
                .map(|(i, _)| i);
            let chosen: Vec<usize> = hits.by_ref().take(room).collect();
            if hits.next().is_some() {
                limit_hit = true;
            }
            let chosen_set: HashSet<usize> = chosen.iter().copied().collect();
            let mut next = 0;
            for &m in &chosen {
                let from = m.saturating_sub(self.context).max(next);
                let to = (m + self.context).min(lines.len() - 1);
                for (i, line) in lines.iter().enumerate().take(to + 1).skip(from) {
                    let (cut, was_cut) = truncate::line(line, MAX_LINE_CHARS);
                    cut_lines |= was_cut;
                    let entry = if chosen_set.contains(&i) {
                        format!("{rel}:{}: {cut}", i + 1)
                    } else {
                        format!("{rel}-{}- {cut}", i + 1)
                    };
                    if bytes <= MAX_BYTES {
                        bytes += entry.len() + 1;
                        out.push(entry);
                    }
                }
                next = to + 1;
            }
            found += chosen.len();
            if limit_hit {
                break;
            }
        }
        if found == 0 {
            return Ok("No matches found".into());
        }
        let mut notices = Vec::new();
        if limit_hit {
            notices.push(format!(
                "{} matches limit reached. Use limit={} for more, or refine pattern",
                self.limit,
                self.limit * 2
            ));
        }
        if cut_lines {
            notices.push(format!(
                "Some lines truncated to {MAX_LINE_CHARS} chars. Use read to see full lines"
            ));
        }
        Ok(report(&out, notices))
    }
}

pub struct Find;

#[async_trait]
impl Tool for Find {
    fn spec(&self) -> ToolSpec {
        builtin(
            "find",
            &format!(
                "Find files and directories by glob, such as *.rs (names at any depth) or \
                 src/**/*.rs (paths). Returns paths relative to the search directory, \
                 directories ending in /, skipping what .gitignore ignores. Stops at {FIND_LIMIT} \
                 results or {}KB by default.",
                MAX_BYTES / 1024
            ),
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Glob to match, such as *.rs or src/**/test_*.py"},
                    "path": {"type": "string", "description": "Directory to search (default: the working directory)"},
                    "limit": {"type": "integer", "description": format!("Most results to return (default {FIND_LIMIT})")}
                },
                "required": ["pattern"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        finish(find(&cx, input).await)
    }
}

async fn find(cx: &ToolCx, input: Value) -> Result<String, String> {
    let args = Args::new(input)?;
    let pattern = args.str("pattern")?;
    let shown = args.opt_str("path")?.unwrap_or(".");
    let limit = args.opt_usize("limit")?.unwrap_or(FIND_LIMIT).max(1);
    // Like fd, an all-lowercase pattern ignores case and any capital makes it exact.
    let glob = PathGlob::new(pattern, pattern == pattern.to_lowercase())?;
    let root = resolve(shown, &cx.cwd);
    match std::fs::metadata(&root) {
        Err(_) => return Err(format!("Path not found: {shown}")),
        Ok(m) if !m.is_dir() => return Err(format!("Not a directory: {shown}")),
        Ok(_) => {}
    }
    let cancel = cx.cancel.clone();
    blocking(move || {
        let mut out = Vec::new();
        let mut limit_hit = false;
        for entry in walk(&root).filter_map(Result::ok).filter(|e| e.depth() > 0) {
            if cancel.is_cancelled() {
                return Err(ABORTED.into());
            }
            let rel = relative(&root, entry.path());
            if !glob.matches(&rel) {
                continue;
            }
            if out.len() == limit {
                limit_hit = true;
                break;
            }
            let dir = entry.file_type().is_some_and(|t| t.is_dir());
            out.push(if dir { format!("{rel}/") } else { rel });
        }
        if out.is_empty() {
            return Ok("No files found matching pattern".into());
        }
        let notices = if limit_hit {
            vec![format!(
                "{limit} results limit reached. Use limit={} for more, or refine pattern",
                limit * 2
            )]
        } else {
            Vec::new()
        };
        Ok(report(&out, notices))
    })
    .await
}

pub struct Ls;

#[async_trait]
impl Tool for Ls {
    fn spec(&self) -> ToolSpec {
        builtin(
            "ls",
            &format!(
                "List a directory, sorted by name, dotfiles included, with / after directories. \
                 Stops at {LS_LIMIT} entries or {}KB by default.",
                MAX_BYTES / 1024
            ),
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Directory to list (default: the working directory)"},
                    "limit": {"type": "integer", "description": format!("Most entries to return (default {LS_LIMIT})")}
                }
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        finish(ls(&cx, input).await)
    }
}

async fn ls(cx: &ToolCx, input: Value) -> Result<String, String> {
    let args = Args::new(input)?;
    let shown = args.opt_str("path")?.unwrap_or(".").to_string();
    let limit = args.opt_usize("limit")?.unwrap_or(LS_LIMIT).max(1);
    let dir = resolve(&shown, &cx.cwd);
    blocking(move || {
        match std::fs::metadata(&dir) {
            Err(_) => return Err(format!("Path not found: {shown}")),
            Ok(m) if !m.is_dir() => {
                return Err(format!("Not a directory: {shown}. Use read to see a file."));
            }
            Ok(_) => {}
        }
        let entries =
            std::fs::read_dir(&dir).map_err(|e| format!("Cannot read directory {shown}: {e}"))?;
        let mut names: Vec<String> = entries
            .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
            .collect();
        if names.is_empty() {
            return Ok("(empty directory)".into());
        }
        names.sort_by_key(|n| (n.to_lowercase(), n.clone()));
        let limit_hit = names.len() > limit;
        let out: Vec<String> = names
            .into_iter()
            .take(limit)
            .map(|n| {
                if dir.join(&n).is_dir() {
                    format!("{n}/")
                } else {
                    n
                }
            })
            .collect();
        let notices = if limit_hit {
            vec![format!(
                "{limit} entries limit reached. Use limit={} for more",
                limit * 2
            )]
        } else {
            Vec::new()
        };
        Ok(report(&out, notices))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::cx;
    use std::fs;

    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        fs::create_dir_all(p.join("src/deep")).unwrap();
        fs::create_dir_all(p.join(".git")).unwrap();
        fs::create_dir_all(p.join("target")).unwrap();
        fs::write(p.join(".gitignore"), "target/\n").unwrap();
        fs::write(p.join(".env"), "SECRET=needle\n").unwrap();
        fs::write(p.join(".git/config"), "needle\n").unwrap();
        fs::write(p.join("target/out.rs"), "needle\n").unwrap();
        fs::write(p.join("README.md"), "A needle here\nnothing\n").unwrap();
        fs::write(
            p.join("src/lib.rs"),
            "fn a() {}\n// Needle\nfn b() {}\nlet needle = 1;\nend\n",
        )
        .unwrap();
        fs::write(p.join("src/deep/x.rs"), "needle.(x)\n").unwrap();
        fs::write(p.join("src/blob.bin"), [b'n', b'e', 0, b'e']).unwrap();
        d
    }

    async fn call(tool: &dyn Tool, dir: &Path, input: Value) -> ToolResult {
        tool.call(cx(dir), input).await
    }

    #[tokio::test]
    async fn grep_respects_gitignore_and_shows_dotfiles() {
        let d = tree();
        let r = call(&Grep, d.path(), json!({"pattern": "needle"})).await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(
            r.content,
            ".env:1: SECRET=needle\nREADME.md:1: A needle here\nsrc/deep/x.rs:1: needle.(x)\nsrc/lib.rs:4: let needle = 1;"
        );
    }

    #[tokio::test]
    async fn grep_options() {
        let d = tree();
        let r = call(
            &Grep,
            d.path(),
            json!({"pattern": "needle", "ignoreCase": true, "glob": "*.rs"}),
        )
        .await;
        assert_eq!(
            r.content,
            "src/deep/x.rs:1: needle.(x)\nsrc/lib.rs:2: // Needle\nsrc/lib.rs:4: let needle = 1;"
        );
        let r = call(
            &Grep,
            d.path(),
            json!({"pattern": "needle.(x", "literal": true}),
        )
        .await;
        assert_eq!(r.content, "src/deep/x.rs:1: needle.(x)");
        let r = call(
            &Grep,
            d.path(),
            json!({"pattern": "Needle", "path": "src/lib.rs", "context": 1}),
        )
        .await;
        assert_eq!(
            r.content,
            "lib.rs-1- fn a() {}\nlib.rs:2: // Needle\nlib.rs-3- fn b() {}"
        );
        let r = call(
            &Grep,
            d.path(),
            json!({"pattern": "needle", "glob": "src/**/*.rs", "limit": 1}),
        )
        .await;
        assert_eq!(
            r.content,
            "src/deep/x.rs:1: needle.(x)\n\n[1 matches limit reached. Use limit=2 for more, or refine pattern]"
        );
        let r = call(&Grep, d.path(), json!({"pattern": "zzz"})).await;
        assert_eq!((r.ok, r.content.as_str()), (true, "No matches found"));
    }

    #[tokio::test]
    async fn grep_merges_context_and_marks_matches() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("f"), "a\nhit\nb\nhit\nc\nd\ne\n").unwrap();
        let r = call(&Grep, d.path(), json!({"pattern": "hit", "context": 1})).await;
        assert_eq!(r.content, "f-1- a\nf:2: hit\nf-3- b\nf:4: hit\nf-5- c");
    }

    #[tokio::test]
    async fn grep_cuts_long_lines_and_explains_errors() {
        let d = tempfile::tempdir().unwrap();
        fs::write(
            d.path().join("min.js"),
            format!("{}needle\n", "x".repeat(600)),
        )
        .unwrap();
        let r = call(&Grep, d.path(), json!({"pattern": "x+"})).await;
        assert!(
            r.content.contains("... [truncated]") && r.content.contains("truncated to 500 chars"),
            "{}",
            r.content
        );
        let r = call(&Grep, d.path(), json!({"pattern": "foo("})).await;
        assert!(
            !r.ok && r.content.contains("Invalid regex") && r.content.contains("literal"),
            "{}",
            r.content
        );
        let r = call(&Grep, d.path(), json!({"pattern": "x", "path": "missing"})).await;
        assert_eq!(
            (r.ok, r.content.as_str()),
            (false, "Path not found: missing")
        );
    }

    #[tokio::test]
    async fn find_matches_names_or_paths() {
        let d = tree();
        let r = call(&Find, d.path(), json!({"pattern": "*.rs"})).await;
        assert_eq!(r.content, "src/deep/x.rs\nsrc/lib.rs");
        let r = call(&Find, d.path(), json!({"pattern": "src/*"})).await;
        assert_eq!(r.content, "src/blob.bin\nsrc/deep/\nsrc/lib.rs");
        let r = call(
            &Find,
            d.path(),
            json!({"pattern": "./src/**/*.rs", "limit": 1}),
        )
        .await;
        assert_eq!(
            r.content,
            "src/deep/x.rs\n\n[1 results limit reached. Use limit=2 for more, or refine pattern]"
        );
        let r = call(&Find, d.path(), json!({"pattern": "readme*"})).await;
        assert_eq!(r.content, "README.md");
        let r = call(&Find, d.path(), json!({"pattern": "Readme*"})).await;
        assert_eq!(r.content, "No files found matching pattern");
        let r = call(
            &Find,
            d.path(),
            json!({"pattern": "*.rs", "path": "src/deep"}),
        )
        .await;
        assert_eq!(r.content, "x.rs");
        let r = call(
            &Find,
            d.path(),
            json!({"pattern": "*", "path": "README.md"}),
        )
        .await;
        assert!(!r.ok && r.content.contains("Not a directory"));
    }

    #[tokio::test]
    async fn ls_lists_sorted_with_dir_marks() {
        let d = tree();
        let r = call(&Ls, d.path(), json!({})).await;
        assert_eq!(
            r.content,
            ".env\n.git/\n.gitignore\nREADME.md\nsrc/\ntarget/"
        );
        let r = call(&Ls, d.path(), json!({"path": "src", "limit": 2})).await;
        assert_eq!(
            r.content,
            "blob.bin\ndeep/\n\n[2 entries limit reached. Use limit=4 for more]"
        );
        fs::create_dir(d.path().join("empty")).unwrap();
        assert_eq!(
            call(&Ls, d.path(), json!({"path": "empty"})).await.content,
            "(empty directory)"
        );
        let r = call(&Ls, d.path(), json!({"path": "nope"})).await;
        assert_eq!((r.ok, r.content.as_str()), (false, "Path not found: nope"));
        let r = call(&Ls, d.path(), json!({"path": "README.md"})).await;
        assert!(!r.ok && r.content.contains("Not a directory"));
    }

    #[tokio::test]
    async fn searches_stop_when_cancelled() {
        let d = tree();
        let c = cx(d.path());
        c.cancel.cancel();
        let r = Grep.call(c.clone(), json!({"pattern": "needle"})).await;
        assert_eq!((r.ok, r.content.as_str()), (false, ABORTED));
        let r = Find.call(c, json!({"pattern": "*"})).await;
        assert_eq!((r.ok, r.content.as_str()), (false, ABORTED));
    }

    #[test]
    fn globs_follow_ripgrep() {
        let g = PathGlob::new("*.rs", false).unwrap();
        assert!(g.matches("a/b/c.rs") && !g.matches("a/b/c.ts"));
        let g = PathGlob::new("src/*.rs", false).unwrap();
        assert!(g.matches("src/a.rs") && !g.matches("src/x/a.rs") && !g.matches("a.rs"));
        let g = PathGlob::new("!*.md", false).unwrap();
        assert!(g.matches("a.rs") && !g.matches("README.md"));
    }
}
