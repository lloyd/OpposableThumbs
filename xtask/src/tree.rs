//! Checks that look at every file in the tree: stray docs (rule 20), non-Rust
//! code (rule 1), leftover-work markers (rule 21) and binaries or big files (rule 19).

use std::fs;
use std::path::Path;
use std::process::Command;

/// Split so the gate's own source never matches what it bans.
pub const MARKERS: [&str; 3] = [
    concat!("TO", "DO"),
    concat!("FIX", "ME"),
    concat!("X", "XX"),
];

pub const MAX_BYTES: u64 = 1 << 20;

const DOC_EXTS: &[&str] = &["md", "markdown", "mdx", "rst", "adoc", "asciidoc", "org"];

const CODE_EXTS: &[&str] = &[
    "py", "pyw", "pyi", "ipynb", "js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx", "sh",
    "bash", "zsh", "fish", "ps1", "bat", "cmd", "swift", "m", "mm", "c", "h", "cc", "cpp", "cxx",
    "hpp", "hh", "go", "java", "kt", "kts", "scala", "rb", "pl", "pm", "php", "lua", "cs", "fs",
    "zig", "nim", "dart", "ex", "exs", "erl", "hs", "ml", "jl", "html", "htm", "xhtml", "css",
    "scss", "sass", "less", "vue", "svelte",
];

#[derive(Default)]
pub struct Scan {
    pub docs: Vec<String>,
    pub foreign: Vec<String>,
    pub markers: Vec<String>,
    pub heavy: Vec<String>,
    pub network: Vec<String>,
}

/// The files a commit could pick up: tracked plus untracked-but-not-ignored.
/// Without git there's no ignore list, so the walk skips only the build output.
pub fn files(root: &Path) -> Vec<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output();
    let mut rels: Vec<String> = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .split('\0')
            .filter(|r| !r.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => {
            let mut v = Vec::new();
            walk(root, root, &mut v);
            v
        }
    };
    rels.retain(|r| root.join(r).is_file());
    rels.sort();
    rels.dedup();
    rels
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        let name = e.file_name();
        if name == ".git" || name == "target" {
            continue;
        }
        if path.is_dir() {
            walk(root, &path, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

pub fn scan(root: &Path, rels: &[String]) -> Scan {
    let mut s = Scan::default();
    for rel in rels {
        let path = root.join(rel);
        if stray_doc(rel) {
            s.docs.push(rel.clone());
        }
        let len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if len > MAX_BYTES {
            s.heavy
                .push(format!("{rel} ({:.1} MB)", len as f64 / 1_048_576.0));
            continue;
        }
        let Ok(bytes) = fs::read(&path) else { continue };
        if is_binary(&bytes) {
            s.heavy.push(format!("{rel} (binary)"));
            continue;
        }
        if foreign_code(rel, &bytes) {
            s.foreign.push(rel.clone());
        }
        if rel == "CLAUDE.md" && String::from_utf8_lossy(&bytes).trim() != "Read README.md." {
            s.docs
                .push("CLAUDE.md (must say only `Read README.md.`)".into());
        }
        if own_network(rel, &String::from_utf8_lossy(&bytes)) {
            s.network.push(rel.clone());
        }
        if !is_doc(rel) && rel != "Cargo.lock" {
            let text = String::from_utf8_lossy(&bytes);
            for (n, line) in marker_lines(&text) {
                s.markers.push(format!("{rel}:{n}: {line}"));
            }
        }
    }
    s
}

fn ext(rel: &str) -> Option<String> {
    let name = rel.rsplit('/').next()?;
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty()).then(|| ext.to_ascii_lowercase())
}

fn is_doc(rel: &str) -> bool {
    ext(rel).is_some_and(|e| DOC_EXTS.contains(&e.as_str()))
}

/// Rule 20: the README, CLAUDE.md and one SOW per change in `wip/`.
pub fn stray_doc(rel: &str) -> bool {
    if !is_doc(rel) {
        return false;
    }
    let sow = rel
        .strip_prefix("wip/")
        .is_some_and(|f| !f.contains('/') && f.ends_with(".md"));
    !(rel == "README.md" || rel == "CLAUDE.md" || sow)
}

/// Rule 1: only `bench/` may hold another language, and `adapters/` may hold
/// Lua, the one language extensions are written in.  A shebang catches
/// scripts with no extension.
pub fn foreign_code(rel: &str, bytes: &[u8]) -> bool {
    if rel.starts_with("bench/") {
        return false;
    }
    let e = ext(rel);
    let lua = e.as_deref() == Some("lua");
    if lua && rel.starts_with("adapters/") && !bytes.starts_with(b"#!") {
        return false;
    }
    // The teaching extension: a browser runs only JavaScript and HTML.
    let web = matches!(e.as_deref(), Some("js" | "html"));
    if web && rel.starts_with("extension/") && !bytes.starts_with(b"#!") {
        return false;
    }
    match ext(rel) {
        Some(e) if CODE_EXTS.contains(&e.as_str()) => true,
        Some(e) if e == "rs" => false,
        _ => bytes.starts_with(b"#!"),
    }
}

/// Rule 34: the only code with an HTTP client is what connectors go out on,
/// the models, MCP and a ChatGPT sign-in.
const NETWORK: &[&str] = &[
    "crates/thumbs-script/src/net.rs",
    "crates/thumbs-model/src/",
    "crates/thumbs-mcp/src/",
    "crates/thumbs/src/accounts.rs",
];

pub fn own_network(rel: &str, text: &str) -> bool {
    let code = rel.starts_with("crates/")
        && rel.ends_with(".rs")
        && !rel.contains("/tests/")
        && !rel.ends_with("/tests.rs");
    let client = ["reqwest::Client", "reqwest::get", "reqwest::blocking"];
    let imported = text.lines().any(|l| {
        l.trim_start().starts_with("use reqwest") && (l.contains("Client") || l.contains("get"))
    });
    code && !NETWORK.iter().any(|n| rel.starts_with(n))
        && (imported || client.iter().any(|c| text.contains(c)))
}

pub fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|&b| b == 0)
}

/// Lines holding a marker as a whole word, so `TODOS` or `XXXX` don't count.
pub fn marker_lines(text: &str) -> Vec<(usize, String)> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut hits = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let found = MARKERS.iter().any(|m| {
            line.match_indices(m).any(|(at, _)| {
                let before = line[..at].chars().next_back();
                let after = line[at + m.len()..].chars().next();
                !before.is_some_and(word) && !after.is_some_and(word)
            })
        });
        if found {
            let t: String = line.trim().chars().take(100).collect();
            hits.push((i + 1, t));
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docs_allowed_only_in_readme_claude_and_wip() {
        assert!(!stray_doc("README.md"));
        assert!(!stray_doc("CLAUDE.md"));
        assert!(!stray_doc("wip/20261204-first-node.md"));
        assert!(!stray_doc("crates/thumbs/src/main.rs"));
        assert!(!stray_doc("Cargo.toml"));
        assert!(stray_doc("docs/design.md"));
        assert!(stray_doc("crates/thumbs-core/README.md"));
        assert!(stray_doc("wip/old/notes.md"));
        assert!(stray_doc("bench/README.md"));
        assert!(stray_doc("NOTES.rst"));
        assert!(stray_doc("CHANGELOG.MD"));
    }

    #[test]
    fn foreign_code_outside_bench() {
        assert!(foreign_code("scripts/build.sh", b""));
        assert!(foreign_code("crates/thumbs-web/static/app.js", b""));
        assert!(foreign_code("ui/index.html", b""));
        assert!(foreign_code("mac/App.swift", b""));
        assert!(foreign_code("tools/gen", b"#!/usr/bin/env python3\n"));
        assert!(!foreign_code("bench/proxy.py", b""));
        assert!(!foreign_code("bench/adapter/run.sh", b""));
        assert!(!foreign_code(
            "crates/thumbs/src/main.rs",
            b"#![allow(dead_code)]"
        ));
        assert!(!foreign_code("Cargo.toml", b""));
        assert!(!foreign_code(".gitignore", b"/target\n"));
        assert!(!foreign_code(".claude/settings.json", b"{}"));
    }

    #[test]
    fn javascript_only_in_extension() {
        assert!(!foreign_code("extension/background.js", b""));
        assert!(!foreign_code("extension/popup.html", b""));
        assert!(foreign_code("extension/build.sh", b""));
        assert!(foreign_code("extension/x.ts", b""));
        assert!(foreign_code("extension/run.js", b"#!/usr/bin/env node\n"));
        assert!(foreign_code("crates/thumbs-web/static/app.js", b""));
        assert!(foreign_code("adapters/x/helper.js", b""));
    }

    #[test]
    fn lua_only_in_adapters() {
        assert!(!foreign_code("adapters/strava/adapter.lua", b"return {}"));
        assert!(!foreign_code("adapters/strava/tools/streak.lua", b""));
        assert!(foreign_code("crates/thumbs-script/src/prelude.lua", b""));
        assert!(foreign_code("lua/init.lua", b""));
        assert!(foreign_code("adapters/strava/run.sh", b""));
        assert!(foreign_code("adapters/x/main.lua", b"#!/usr/bin/env lua\n"));
    }

    #[test]
    fn only_a_few_places_reach_the_network() {
        let client = "let c = reqwest::Client::new();";
        assert!(own_network("crates/thumbs-tools/src/lib.rs", client));
        assert!(own_network(
            "crates/thumbs-web/src/lib.rs",
            "use reqwest::{Client, Url};"
        ));
        assert!(!own_network("crates/thumbs-script/src/net.rs", client));
        assert!(!own_network("crates/thumbs/tests/e2e.rs", client));
        assert!(!own_network(
            "crates/thumbs-script/src/connect.rs",
            "use reqwest::Url;"
        ));
    }

    #[test]
    fn markers_match_whole_words_only() {
        let [todo, fixme, xxx] = MARKERS;
        let text = format!(
            "fn a() {{}}\n// {todo}: later\nlet todos = 1;\n/* {fixme} */\n{todo}S\n{xxx}X\nx = \"{xxx}\";\nmy_{todo}\n"
        );
        let lines: Vec<usize> = marker_lines(&text).into_iter().map(|(n, _)| n).collect();
        assert_eq!(lines, vec![2, 4, 7]);
    }

    #[test]
    fn binary_means_a_nul_byte() {
        assert!(is_binary(b"\x89PNG\r\n\x1a\n\0\0"));
        assert!(!is_binary("plain text, even ünïcode".as_bytes()));
    }

    #[test]
    fn scan_flags_each_kind() {
        let dir = std::env::temp_dir().join(format!("xtask-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("README.md"),
            format!("{} is fine here\n", MARKERS[0]),
        )
        .unwrap();
        fs::write(dir.join("CLAUDE.md"), "Read the code.\n").unwrap();
        fs::write(dir.join("docs/x.md"), "x").unwrap();
        fs::write(dir.join("src/a.rs"), format!("// {} x\n", MARKERS[1])).unwrap();
        fs::write(dir.join("run.sh"), "echo").unwrap();
        fs::write(dir.join("logo.png"), b"\x89PNG\0").unwrap();
        fs::write(dir.join("big.txt"), vec![b'a'; MAX_BYTES as usize + 1]).unwrap();
        let mut rels = Vec::new();
        walk(&dir, &dir, &mut rels);
        rels.sort();
        let s = scan(&dir, &rels);
        assert_eq!(s.docs.len(), 2, "{:?}", s.docs);
        assert!(s.docs.iter().any(|d| d.starts_with("CLAUDE.md")));
        assert_eq!(s.foreign, vec!["run.sh"]);
        assert_eq!(s.markers.len(), 1);
        assert!(s.markers[0].starts_with("src/a.rs:1:"));
        assert_eq!(s.heavy.len(), 2, "{:?}", s.heavy);
        fs::remove_dir_all(&dir).unwrap();
    }
}
