//! The gate (rule 26).  `cargo xtask check [--quick]` checks the tree, and
//! `cargo xtask hook` runs it from a Claude Code PreToolUse hook before
//! `git commit` (quick) and `git push` (full).

mod budget;
mod commit;
mod hook;
mod lua;
mod tree;

use std::env;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const USAGE: &str = "usage: cargo xtask check [--quick] | cargo xtask lua | cargo xtask hook";

/// How much of a failing run the hook shows Claude.  Enough to act on, short
/// enough to read.
const HOOK_TAIL: usize = 60;
const CARGO_TAIL: usize = 30;
const MAX_ITEMS: usize = 20;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["check"] => exit(check(&mut io::stdout(), false, None)),
        ["check", "--quick"] => exit(check(&mut io::stdout(), true, None)),
        ["hook"] => run_hook(),
        ["lua"] => {
            let root = root();
            match lua::format_all(&root, &tree::files(&root)) {
                Ok(n) => {
                    println!("{n} Lua files rewritten");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn exit(ok: bool) -> ExitCode {
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn root() -> PathBuf {
    let xtask = Path::new(env!("CARGO_MANIFEST_DIR"));
    xtask.parent().unwrap_or(xtask).to_path_buf()
}

/// Exit 2 is how a PreToolUse hook blocks the call, and its stderr is what
/// Claude reads.  A command that neither commits nor pushes costs one parse.
fn run_hook() -> ExitCode {
    let mut input = String::new();
    if io::stdin().read_to_string(&mut input).is_err() {
        return ExitCode::SUCCESS;
    }
    let v: serde_json::Value = serde_json::from_str(&input).unwrap_or_default();
    let Some(command) = v.pointer("/tool_input/command").and_then(|c| c.as_str()) else {
        return ExitCode::SUCCESS;
    };
    let plan = hook::plan(command);
    if plan.commit.is_none() && !plan.push {
        return ExitCode::SUCCESS;
    }
    let mut out = Vec::new();
    let message = plan.commit.flatten();
    if check(&mut out, !plan.push, message.as_deref()) {
        return ExitCode::SUCCESS;
    }
    let text = String::from_utf8_lossy(&out);
    eprintln!(
        "The gate (README rule 26) blocked this command.\n{}",
        tail(&text, HOOK_TAIL)
    );
    ExitCode::from(2)
}

struct Gate<'a> {
    out: &'a mut dyn Write,
    failed: Vec<u8>,
}

impl Gate<'_> {
    fn report(&mut self, rule: u8, what: &str, items: &[String], next: &str) {
        let status = if items.is_empty() { "ok  " } else { "FAIL" };
        let mut text = format!("{status}  rule {rule:<2}  {what}\n");
        for item in items.iter().take(MAX_ITEMS) {
            text.push_str(&format!("        {item}\n"));
        }
        if items.len() > MAX_ITEMS {
            text.push_str(&format!(
                "        ... and {} more\n",
                items.len() - MAX_ITEMS
            ));
        }
        if !items.is_empty() {
            text.push_str(&format!("        next: {next}\n"));
            self.failed.push(rule);
        }
        let _ = self.out.write_all(text.as_bytes());
        let _ = self.out.flush();
    }
}

/// Runs the gate, writing one line per check and the details of each failure.
/// `message` is a commit message about to be written, checked against rule 23.
fn check(out: &mut dyn Write, quick: bool, message: Option<&str>) -> bool {
    let root = root();
    let mut g = Gate {
        out,
        failed: Vec::new(),
    };

    let files = tree::files(&root);
    let scan = tree::scan(&root, &files);
    g.report(
        20,
        "docs only in README.md, CLAUDE.md and wip/*.md",
        &scan.docs,
        "fold it into README.md, the SOW in wip/ or a comment in the code, then delete the file",
    );
    g.report(
        1,
        "no code in other languages outside bench/, Lua only in adapters/, JavaScript only in extension/",
        &scan.foreign,
        "port it to Rust in the workspace, move a benchmark adapter into bench/, or an extension into adapters/",
    );
    g.report(
        21,
        &format!("no {} in code", tree::MARKERS.join("/")),
        &scan.markers,
        "do it now, or write it in the SOW in wip/, then delete the marker",
    );
    g.report(
        19,
        &format!("no binaries or files over {} MB", tree::MAX_BYTES >> 20),
        &scan.heavy,
        "keep big data outside the tree, pinned by sha256, with the command that fetches it in the tree",
    );
    g.report(
        34,
        "other sites are reached only through connectors",
        &scan.network,
        "make the request from a Lua connector in adapters/",
    );
    g.report(
        26,
        "Lua in Lantern's layout",
        &lua::unformatted(&root, &files),
        "run `cargo xtask lua` and look over the diff",
    );
    let (what, items) = match budget::core_lines(&root) {
        Ok(n) if n < budget::BUDGET => (
            format!("thumbs-core is {n} of {} lines", budget::BUDGET),
            vec![],
        ),
        Ok(n) => (
            format!(
                "thumbs-core is {n} lines, the budget is under {}",
                budget::BUDGET
            ),
            vec![format!(
                "{n} non-blank, non-test lines in {}",
                budget::CORE_SRC
            )],
        ),
        Err(e) => (
            "thumbs-core line budget".into(),
            vec![format!("can't read {}: {e}", budget::CORE_SRC)],
        ),
    };
    g.report(
        2,
        &what,
        &items,
        "move a feature out of thumbs-core into a crate of its own, or cut it",
    );
    if let Some(m) = message {
        g.report(
            23,
            "the new commit's message",
            &commit::problems(m),
            "reword it: `[area] lowercase imperative`, no em dashes, no agent credit",
        );
    }

    if !quick {
        let steps: [(&str, &[&str], &str); 3] = [
            (
                "cargo fmt --all --check",
                &["fmt", "--all", "--check"],
                "run `cargo fmt --all` and look over the diff",
            ),
            (
                "cargo clippy --workspace --all-targets -- -D warnings",
                &[
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
                "fix what clippy says above; an allow needs a comment that says why",
            ),
            (
                "cargo test --workspace",
                &["test", "--workspace"],
                "fix the failures above",
            ),
        ];
        for (what, args, next) in steps {
            g.report(26, what, &cargo(&root, args), next);
        }
        let (what, items) = match head_message(&root) {
            Some(m) => ("HEAD's commit message", commit::problems(&m)),
            None => ("HEAD's commit message (no commits yet)", vec![]),
        };
        g.report(23, what, &items, "reword it with `git commit --amend`: `[area] lowercase imperative`, no em dashes, no agent credit");
    }

    let summary = if g.failed.is_empty() {
        "gate: every check passed\n".to_string()
    } else {
        let rules: Vec<String> = g.failed.iter().map(u8::to_string).collect();
        format!(
            "gate: {} failed (rules {}).  Fix them and run `cargo xtask check{}` again.\n",
            g.failed.len(),
            rules.join(", "),
            if quick { " --quick" } else { "" }
        )
    };
    let _ = g.out.write_all(summary.as_bytes());
    g.failed.is_empty()
}

/// Empty when the command succeeds, else the tail of what it printed.
fn cargo(root: &Path, args: &[&str]) -> Vec<String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    match Command::new(cargo).args(args).current_dir(root).output() {
        Ok(o) if o.status.success() => vec![],
        Ok(o) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            );
            tail(&text, CARGO_TAIL).lines().map(str::to_owned).collect()
        }
        Err(e) => vec![format!("can't run cargo: {e}")],
    }
}

fn head_message(root: &Path) -> Option<String> {
    let o = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["log", "-1", "--format=%B"])
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let start = lines.len().saturating_sub(n);
    let mut out = String::new();
    if start > 0 {
        out.push_str(&format!("... {start} lines above\n"));
    }
    out.push_str(&lines[start..].join("\n"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_the_last_lines() {
        assert_eq!(tail("a\nb\nc\n", 2), "... 1 lines above\nb\nc");
        assert_eq!(tail("a\nb", 5), "a\nb");
    }

    #[test]
    fn report_counts_failures_and_caps_items() {
        let mut buf = Vec::new();
        let mut g = Gate {
            out: &mut buf,
            failed: Vec::new(),
        };
        g.report(20, "docs", &[], "n/a");
        let items: Vec<String> = (0..MAX_ITEMS + 3).map(|i| format!("f{i}")).collect();
        g.report(21, "markers", &items, "delete them");
        assert_eq!(g.failed, vec![21]);
        let text = String::from_utf8(buf).unwrap();
        assert!(text.starts_with("ok    rule 20  docs\nFAIL  rule 21  markers\n"));
        assert!(text.contains("... and 3 more\n        next: delete them\n"));
    }
}
