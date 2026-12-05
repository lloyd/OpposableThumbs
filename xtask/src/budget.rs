//! Rule 2: `thumbs-core` stays under 5,000 lines with tests excluded.  A line
//! is any non-blank line outside a `#[cfg(test)]` item or a file such an item
//! pulls in with `mod name;`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const CORE_SRC: &str = "crates/thumbs-core/src";
pub const BUDGET: usize = 5000;

pub fn core_lines(root: &Path) -> io::Result<usize> {
    let mut files = Vec::new();
    rust_files(&root.join(CORE_SRC), &mut files)?;
    files.sort();
    let mut counted = Vec::new();
    let mut excluded: Vec<PathBuf> = Vec::new();
    for f in &files {
        let (lines, test_mods) = strip_tests(&fs::read_to_string(f)?);
        let dir = module_dir(f);
        for m in test_mods {
            excluded.push(dir.join(format!("{m}.rs")));
            excluded.push(dir.join(m));
        }
        counted.push((f, lines));
    }
    Ok(counted
        .into_iter()
        .filter(|(f, _)| !excluded.iter().any(|e| f.starts_with(e)))
        .map(|(_, n)| n)
        .sum())
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let path = e?.path();
        if path.is_dir() {
            rust_files(&path, out)?;
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

/// Where `mod name;` in this file looks for `name.rs`.
fn module_dir(file: &Path) -> PathBuf {
    let parent = file.parent().unwrap_or(Path::new("")).to_path_buf();
    match file.file_name().and_then(|n| n.to_str()) {
        Some("lib.rs" | "main.rs" | "mod.rs") => parent,
        _ => parent.join(file.file_stem().unwrap_or_default()),
    }
}

/// Counts the non-blank lines outside `#[cfg(test)]` items, and returns the
/// names of test modules that live in their own files.
pub fn strip_tests(text: &str) -> (usize, Vec<String>) {
    const ATTR: &str = "#[cfg(test)]";
    let raw: Vec<&str> = text.split('\n').collect();
    let code = significant(text);
    let mut kept = 0;
    let mut mods = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let line = code[i].trim_start();
        let Some(rest) = line.strip_prefix(ATTR) else {
            if !raw[i].trim().is_empty() {
                kept += 1;
            }
            i += 1;
            continue;
        };
        let (mut depth, mut opened, mut header) = (0usize, false, String::new());
        let mut j = i;
        let mut s = rest;
        'item: loop {
            for c in s.chars() {
                match c {
                    '{' => {
                        depth += 1;
                        opened = true;
                    }
                    '}' => depth = depth.saturating_sub(1),
                    ';' if !opened => break 'item,
                    _ if !opened => header.push(c),
                    _ => {}
                }
                if opened && depth == 0 {
                    break 'item;
                }
            }
            header.push(' ');
            if j + 1 >= raw.len() {
                break;
            }
            j += 1;
            s = &code[j];
        }
        if !opened && let Some(name) = mod_name(&header) {
            mods.push(name);
        }
        i = j + 1;
    }
    (kept, mods)
}

fn mod_name(header: &str) -> Option<String> {
    let mut words = header.split_whitespace();
    words.find(|w| *w == "mod")?;
    let name: String = words
        .next()?
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    (!name.is_empty()).then_some(name)
}

/// The text of each line with comments, strings and char literals removed,
/// so braces inside them don't throw off the item's extent.
fn significant(text: &str) -> Vec<String> {
    let c: Vec<char> = text.chars().collect();
    let at = |i: usize| c.get(i).copied().unwrap_or('\0');
    let ident = |ch: char| ch.is_alphanumeric() || ch == '_';
    let mut lines = vec![String::new()];
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch == '\n' {
            lines.push(String::new());
            i += 1;
        } else if ch == '/' && at(i + 1) == '/' {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && at(i + 1) == '*' {
            let mut depth = 0;
            loop {
                if i >= c.len() {
                    break;
                }
                if c[i] == '/' && at(i + 1) == '*' {
                    depth += 1;
                    i += 2;
                } else if c[i] == '*' && at(i + 1) == '/' {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    if c[i] == '\n' {
                        lines.push(String::new());
                    }
                    i += 1;
                }
            }
        } else if ch == 'r'
            && (i == 0 || !ident(c[i - 1]) || (c[i - 1] == 'b' && (i == 1 || !ident(c[i - 2]))))
            && matches!(at(i + 1), '"' | '#')
        {
            let mut j = i + 1;
            while at(j) == '#' {
                j += 1;
            }
            if at(j) != '"' {
                lines.last_mut().unwrap().push(ch);
                i += 1;
                continue;
            }
            let hashes = j - i - 1;
            i = j + 1;
            while i < c.len() {
                if c[i] == '"' && (1..=hashes).all(|k| at(i + k) == '#') {
                    i += 1 + hashes;
                    break;
                }
                if c[i] == '\n' {
                    lines.push(String::new());
                }
                i += 1;
            }
        } else if ch == '"' {
            i += 1;
            while i < c.len() && c[i] != '"' {
                if c[i] == '\\' {
                    i += 1;
                }
                if at(i) == '\n' {
                    lines.push(String::new());
                }
                i += 1;
            }
            i += 1;
        } else if ch == '\'' && at(i + 1) == '\\' {
            i += 2;
            while i < c.len() && c[i] != '\'' {
                i += 1;
            }
            i += 1;
        } else if ch == '\'' && at(i + 2) == '\'' {
            i += 3;
        } else {
            lines.last_mut().unwrap().push(ch);
            i += 1;
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_test_module_is_excluded() {
        let src = "fn a() {}\n\nfn b() {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        let s = \"}\";\n        let c = '}';\n    }\n}\n";
        assert_eq!(strip_tests(src), (4, vec![]));
    }

    #[test]
    fn braces_in_strings_comments_and_raw_strings_do_not_count() {
        let src = concat!(
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    // }\n",
            "    /* } /* { */ } */\n",
            "    const J: &str = r#\"{\"a\": \"}\"}\"#;\n",
            "    const B: &[u8] = br\"}\";\n",
            "    fn f<'a>(x: &'a str) -> char { '\\'' }\n",
            "    const E: &str = \"\\\"}\";\n",
            "}\n",
            "fn after() {}\n",
        );
        assert_eq!(strip_tests(src), (1, vec![]));
    }

    #[test]
    fn out_of_line_test_module_is_named() {
        let src = "pub mod loop_;\n#[cfg(test)]\nmod tests;\n#[cfg(test)]\n#[path = \"x.rs\"]\npub(crate) mod helpers;\n";
        assert_eq!(
            strip_tests(src),
            (1, vec!["tests".into(), "helpers".into()])
        );
    }

    #[test]
    fn other_test_items_are_excluded() {
        let src = "#[cfg(test)]\nuse std::fmt;\n#[cfg(test)]\nfn helper() {\n}\n#[cfg(test)] impl X { fn y() {} }\nfn real() {}\n";
        assert_eq!(strip_tests(src), (1, vec![]));
    }

    #[test]
    fn core_lines_skips_test_files() {
        let root = std::env::temp_dir().join(format!("xtask-budget-{}", std::process::id()));
        let src = root.join(CORE_SRC);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(src.join("registry/tests")).unwrap();
        fs::write(
            src.join("lib.rs"),
            "mod registry;\n#[cfg(test)]\nmod tests;\nfn a() {}\n",
        )
        .unwrap();
        fs::write(src.join("tests.rs"), "fn t() {}\nfn u() {}\n").unwrap();
        fs::write(
            src.join("registry.rs"),
            "fn r() {}\n#[cfg(test)]\nmod tests;\n",
        )
        .unwrap();
        fs::write(src.join("registry/tests.rs"), "mod more;\nfn t() {}\n").unwrap();
        fs::write(src.join("registry/tests/more.rs"), "fn m() {}\n").unwrap();
        assert_eq!(core_lines(&root).unwrap(), 3);
        fs::remove_dir_all(&root).unwrap();
    }
}
