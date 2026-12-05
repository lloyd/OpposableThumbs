//! `read` and `write`.

use std::io::ErrorKind;
use std::path::Path;

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Effect, Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;

use crate::truncate::{self, MAX_BYTES, MAX_LINES};
use crate::{Args, builtin, finish, resolve};

pub struct Read;

#[async_trait]
impl Tool for Read {
    fn spec(&self) -> ToolSpec {
        builtin(
            "read",
            &format!(
                "Read a text file. Output stops at {MAX_LINES} lines or {}KB, whichever comes \
                 first, and then ends with the offset to continue from. Use offset and limit \
                 to read part of a large file.",
                MAX_BYTES / 1024
            ),
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File to read, relative to the working directory or absolute"},
                    "offset": {"type": "integer", "description": "Line to start at, counting from 1"},
                    "limit": {"type": "integer", "description": "Most lines to return"}
                },
                "required": ["path"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        finish(read(&cx, input).await)
    }
}

const IMAGE_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "bmp"];

pub(crate) fn image_error(shown: &str, len: usize) -> String {
    format!(
        "{shown} is an image ({}). This harness reads text only.",
        truncate::size(len)
    )
}

async fn read(cx: &ToolCx, input: Value) -> Result<String, String> {
    let args = Args::new(input)?;
    let shown = args.str("path")?;
    let offset = args.opt_usize("offset")?;
    let limit = args.opt_usize("limit")?;
    if cx.cancel.is_cancelled() {
        return Err("Operation aborted".into());
    }
    let path = resolve(shown, &cx.cwd);
    let meta = tokio::fs::metadata(&path)
        .await
        .map_err(|e| io_error(shown, &path, e))?;
    if meta.is_dir() {
        return Err(format!(
            "{shown} is a directory. Use ls to list it, or read a file inside it."
        ));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        return Err(image_error(shown, meta.len() as usize));
    }
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|e| io_error(shown, &path, e))?;
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Err(format!(
            "{shown} looks like a binary file ({}). Use bash with file, xxd or strings to inspect it.",
            truncate::size(bytes.len())
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    if text.is_empty() {
        return Ok("(empty file)".into());
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    let lines: Vec<&str> = body.split('\n').collect();
    let total = lines.len();
    let start = offset.map_or(0, |o| o.saturating_sub(1));
    if start >= total {
        return Err(format!(
            "Offset {} is beyond the end of {shown} ({total} lines in total)",
            offset.unwrap_or(0)
        ));
    }
    let end = limit.map_or(total, |l| (start + l).min(total));
    let first = start + 1;
    let t = truncate::head(&lines[start..end].join("\n"), MAX_LINES, MAX_BYTES);
    if t.first_line_too_long {
        return Ok(format!(
            "[Line {first} is {}, over the {} limit. Use bash: sed -n '{first}p' {shown} | head -c {MAX_BYTES}]",
            truncate::size(lines[start].len()),
            truncate::size(MAX_BYTES)
        ));
    }
    if let Some(by) = t.by {
        let last = first + t.output_lines - 1;
        let why = match by {
            truncate::By::Lines => String::new(),
            truncate::By::Bytes => format!(" ({} limit)", truncate::size(MAX_BYTES)),
        };
        return Ok(format!(
            "{}\n\n[Showing lines {first}-{last} of {total}{why}. Use offset={} to continue.]",
            t.content,
            last + 1
        ));
    }
    if end < total {
        return Ok(format!(
            "{}\n\n[{} more lines in the file. Use offset={} to continue.]",
            t.content,
            total - end,
            end + 1
        ));
    }
    Ok(t.content)
}

/// Says what went wrong in words a model can act on, and for a missing file
/// names any near misses beside it (wrong case, wrong extension).
fn io_error(shown: &str, path: &Path, e: std::io::Error) -> String {
    match e.kind() {
        ErrorKind::NotFound => {
            let Some(dir) = path.parent() else {
                return format!("File not found: {shown}");
            };
            let Ok(entries) = std::fs::read_dir(dir) else {
                return format!(
                    "File not found: {shown} (its directory {} doesn't exist)",
                    dir.display()
                );
            };
            let want = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_lowercase();
            let want_stem = want.split('.').next().unwrap_or("").to_string();
            let mut near: Vec<String> = entries
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .filter(|n| {
                    let n = n.to_lowercase();
                    n == want || (!want_stem.is_empty() && n.split('.').next() == Some(&want_stem))
                })
                .collect();
            near.sort();
            near.truncate(5);
            if near.is_empty() {
                format!("File not found: {shown}")
            } else {
                format!(
                    "File not found: {shown}. Similar names in {}: {}",
                    dir.display(),
                    near.join(", ")
                )
            }
        }
        ErrorKind::PermissionDenied => format!("Permission denied: {shown}"),
        _ => format!("Could not read {shown}: {e}"),
    }
}

pub struct Write;

#[async_trait]
impl Tool for Write {
    fn spec(&self) -> ToolSpec {
        builtin(
            "write",
            "Write a whole file, creating it and any missing parent directories, or replacing \
             it if it exists. Use edit to change part of an existing file.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File to write, relative to the working directory or absolute"},
                    "content": {"type": "string", "description": "The complete new contents of the file"}
                },
                "required": ["path", "content"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let r = finish(write(&cx, input).await);
        if r.ok { r.with(Effect::Changed) } else { r }
    }
}

async fn write(cx: &ToolCx, input: Value) -> Result<String, String> {
    let args = Args::new(input)?;
    let shown = args.str("path")?;
    let content = args.str("content")?;
    if cx.cancel.is_cancelled() {
        return Err("Operation aborted".into());
    }
    let path = resolve(shown, &cx.cwd);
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
    tokio::fs::write(&path, content)
        .await
        .map_err(|e| format!("Could not write {shown}: {e}"))?;
    Ok(format!(
        "Successfully wrote {} bytes to {shown}",
        content.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::cx;
    use std::fs;

    async fn read_ok(dir: &Path, input: Value) -> String {
        let r = Read.call(cx(dir), input).await;
        assert!(r.ok, "{}", r.content);
        r.content
    }

    async fn read_err(dir: &Path, input: Value) -> String {
        let r = Read.call(cx(dir), input).await;
        assert!(!r.ok, "{}", r.content);
        r.content
    }

    #[tokio::test]
    async fn reads_relative_to_cwd() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("a.txt"), "one\ntwo\n").unwrap();
        assert_eq!(
            read_ok(d.path(), json!({"path": "a.txt"})).await,
            "one\ntwo"
        );
        let abs = d.path().join("a.txt");
        assert_eq!(
            read_ok(Path::new("/"), json!({"path": abs})).await,
            "one\ntwo"
        );
    }

    #[tokio::test]
    async fn offset_and_limit_select_lines_and_say_what_is_left() {
        let d = tempfile::tempdir().unwrap();
        let text: String = (1..=10).map(|i| format!("line{i}\n")).collect();
        fs::write(d.path().join("f"), text).unwrap();
        let out = read_ok(d.path(), json!({"path": "f", "offset": 3, "limit": 2})).await;
        assert_eq!(
            out,
            "line3\nline4\n\n[6 more lines in the file. Use offset=5 to continue.]"
        );
        let out = read_ok(d.path(), json!({"path": "f", "offset": "9"})).await;
        assert_eq!(out, "line9\nline10");
        let err = read_err(d.path(), json!({"path": "f", "offset": 11})).await;
        assert!(
            err.contains("beyond the end") && err.contains("10 lines"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn long_files_stop_at_the_line_cap() {
        let d = tempfile::tempdir().unwrap();
        let text: String = (1..=2500).map(|i| format!("{i}\n")).collect();
        fs::write(d.path().join("big"), text).unwrap();
        let out = read_ok(d.path(), json!({"path": "big"})).await;
        assert!(
            out.ends_with("[Showing lines 1-2000 of 2500. Use offset=2001 to continue.]"),
            "{out}"
        );
        assert!(out.starts_with("1\n2\n"));
    }

    #[tokio::test]
    async fn wide_files_stop_at_the_byte_cap() {
        let d = tempfile::tempdir().unwrap();
        let line = "x".repeat(1000);
        let text: String = (0..100).map(|_| format!("{line}\n")).collect();
        fs::write(d.path().join("wide"), text).unwrap();
        let out = read_ok(d.path(), json!({"path": "wide", "offset": 2})).await;
        assert!(
            out.ends_with("[Showing lines 2-52 of 100 (50.0KB limit). Use offset=53 to continue.]"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_giant_line_points_at_bash() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("min.js"), "y".repeat(60_000)).unwrap();
        let out = read_ok(d.path(), json!({"path": "min.js"})).await;
        assert!(
            out.starts_with("[Line 1 is 58.6KB") && out.contains("sed -n '1p' min.js"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn clear_errors() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("Main.rs"), "fn main() {}").unwrap();
        fs::write(d.path().join("bin"), [0u8, 1, 2, 3]).unwrap();
        fs::write(d.path().join("pic.png"), [1u8, 2]).unwrap();
        fs::create_dir(d.path().join("sub")).unwrap();
        let err = read_err(d.path(), json!({"path": "main.py"})).await;
        assert!(
            err.starts_with("File not found: main.py") && err.contains("Main.rs"),
            "{err}"
        );
        let err = read_err(d.path(), json!({"path": "nope/x.rs"})).await;
        assert!(err.contains("doesn't exist"), "{err}");
        assert!(
            read_err(d.path(), json!({"path": "bin"}))
                .await
                .contains("binary")
        );
        assert!(
            read_err(d.path(), json!({"path": "pic.png"}))
                .await
                .contains("image")
        );
        assert!(
            read_err(d.path(), json!({"path": "sub"}))
                .await
                .contains("directory")
        );
        assert!(read_err(d.path(), json!({})).await.contains("`path`"));
    }

    #[tokio::test]
    async fn empty_files_say_so() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("e"), "").unwrap();
        assert_eq!(
            read_ok(d.path(), json!({"path": "e"})).await,
            "(empty file)"
        );
    }

    #[tokio::test]
    async fn write_creates_parents_and_overwrites() {
        let d = tempfile::tempdir().unwrap();
        let r = Write
            .call(cx(d.path()), json!({"path": "a/b/c.txt", "content": "hi"}))
            .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(r.content, "Successfully wrote 2 bytes to a/b/c.txt");
        assert_eq!(r.effect, Effect::Changed);
        assert_eq!(
            fs::read_to_string(d.path().join("a/b/c.txt")).unwrap(),
            "hi"
        );
        let r = Write
            .call(cx(d.path()), json!({"path": "a/b/c.txt", "content": ""}))
            .await;
        assert!(r.ok);
        assert_eq!(fs::read_to_string(d.path().join("a/b/c.txt")).unwrap(), "");
    }

    #[tokio::test]
    async fn write_refuses_directories_and_missing_content() {
        let d = tempfile::tempdir().unwrap();
        let r = Write
            .call(cx(d.path()), json!({"path": ".", "content": "x"}))
            .await;
        assert!(!r.ok && r.content.contains("directory"), "{}", r.content);
        let r = Write.call(cx(d.path()), json!({"path": "x"})).await;
        assert!(!r.ok && r.content.contains("`content`"));
        assert_eq!(r.effect, Effect::None);
    }
}
