//! Lua in the tree is in Lantern's one layout (rule 26), so a connector
//! reads the same whoever wrote it, and the layout the harness gives a
//! saved script is the one its checked-in neighbours already have.

use std::path::Path;

fn lua(files: &[String]) -> impl Iterator<Item = &String> {
    files.iter().filter(|f| f.ends_with(".lua"))
}

fn formatted(src: &[u8]) -> Result<String, String> {
    lantern_fmt::format(src, &lantern_fmt::Style::default())
        .map_err(|e| format!("line {}: {}", e.span.line, e.message))
}

/// Lua files that would change, or that the formatter can't read.
pub fn unformatted(root: &Path, files: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for rel in lua(files) {
        let Ok(src) = std::fs::read(root.join(rel)) else {
            continue;
        };
        match formatted(&src) {
            Ok(f) if f.as_bytes() == src => {}
            Ok(_) => out.push(rel.clone()),
            Err(e) => out.push(format!("{rel}: {e}")),
        }
    }
    out
}

/// Rewrites every Lua file in the layout, returning how many changed.
pub fn format_all(root: &Path, files: &[String]) -> Result<usize, String> {
    let mut n = 0;
    for rel in lua(files) {
        let path = root.join(rel);
        let src = std::fs::read(&path).map_err(|e| format!("{rel}: {e}"))?;
        let f = formatted(&src).map_err(|e| format!("{rel}: {e}"))?;
        if f.as_bytes() != src {
            std::fs::write(&path, f).map_err(|e| format!("{rel}: {e}"))?;
            n += 1;
        }
    }
    Ok(n)
}
