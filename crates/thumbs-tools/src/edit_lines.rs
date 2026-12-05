//! `edit_lines`: replace a numbered line range.  The model names the lines
//! `read` numbered instead of quoting them, so a misremembered space can't
//! make the edit miss; the cost is that a stale number edits the wrong
//! lines, which is what `edit_anchor` adds a hash for.

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;

use crate::numbered::{self, LineStyle};
use crate::{Args, builtin, finish_change};

pub struct EditLines;

#[async_trait]
impl Tool for EditLines {
    fn spec(&self) -> ToolSpec {
        builtin(
            "edit_lines",
            "Replace lines start through end of a file (1-based and inclusive, as read numbers \
             them) with newText. newText is the complete new lines, without line numbers. An \
             empty newText deletes the lines. To insert without replacing anything, set end to \
             start - 1: the new lines go before line start, and start can be one past the last \
             line to append. Line numbers after the change shift, so take them from this tool's \
             reply, which shows the changed lines numbered, or read the file again.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File to edit, relative to the working directory or absolute"},
                    "start": {"type": "integer", "description": "First line to replace, counting from 1"},
                    "end": {"type": "integer", "description": "Last line to replace, inclusive"},
                    "newText": {"type": "string", "description": "The lines that replace them, without line numbers"}
                },
                "required": ["path", "start", "end", "newText"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        finish_change(edit_lines(&cx, input).await)
    }
}

async fn edit_lines(cx: &ToolCx, input: Value) -> Result<String, String> {
    let args = Args::new(input)?;
    let shown = args.str("path")?;
    let start = args
        .opt_usize("start")?
        .ok_or("Missing required parameter `start` (a line number)")?;
    let end = args.opt_usize("end")?.unwrap_or(start);
    let new_text = match args.opt_str("newText")? {
        Some(t) => t,
        None => args.str("new_text")?,
    };
    let (path, mut text) = numbered::load(cx, shown).await?;
    let total = text.lines.len();
    let around = |text: &numbered::Text, n: usize| {
        text.region(n.saturating_sub(3), n + 3, LineStyle::Numbers)
    };
    if start == 0 {
        return Err("Line numbers start at 1.".into());
    }
    if start > total + 1 {
        return Err(format!(
            "{shown} has {total} lines, so start {start} is past the end. Its last lines:\n{}",
            around(&text, total)
        ));
    }
    if end > total {
        return Err(format!(
            "{shown} has {total} lines, so end {end} is past the end. Its last lines:\n{}",
            around(&text, total)
        ));
    }
    if end + 1 < start {
        return Err(format!(
            "end ({end}) is before start ({start}). Use end = start - 1 only to insert before start."
        ));
    }
    let (lines, unlabelled) = numbered::new_lines(new_text);
    if text.lines[start - 1..end] == lines[..] {
        return Err(format!(
            "No changes made to {shown}: lines {start}-{end} already read exactly newText."
        ));
    }
    let added = lines.len();
    if total == 0 {
        text.newline_at_end = true;
    }
    text.lines.splice(start - 1..end, lines);
    numbered::save(&path, shown, &text).await?;
    let what = if end < start {
        format!("Inserted {added} lines before line {start}")
    } else {
        format!("Replaced lines {start}-{end} with {added} lines")
    };
    let note = if unlabelled {
        " (line numbers copied into newText were left out)"
    } else {
        ""
    };
    Ok(format!(
        "{what} in {shown}{note}. It now has {} lines; around the change:\n{}",
        text.lines.len(),
        text.region(
            start.saturating_sub(2),
            start + added + 1,
            LineStyle::Numbers
        )
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::cx;

    async fn run(file: &str, input: Value) -> (ToolResult, String) {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f.py"), file).unwrap();
        let r = EditLines.call(cx(d.path()), input).await;
        (r, std::fs::read_to_string(d.path().join("f.py")).unwrap())
    }

    #[tokio::test]
    async fn replaces_inserts_appends_and_deletes() {
        let f = "a\nb\nc\n";
        let (r, out) = run(
            f,
            json!({"path": "f.py", "start": 2, "end": 2, "newText": "B1\nB2\n"}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(out, "a\nB1\nB2\nc\n");
        assert!(r.content.contains("2|B1\n3|B2\n4|c"), "{}", r.content);
        let (_, out) = run(
            f,
            json!({"path": "f.py", "start": 1, "end": 0, "newText": "z"}),
        )
        .await;
        assert_eq!(out, "z\na\nb\nc\n");
        let (_, out) = run(
            f,
            json!({"path": "f.py", "start": 4, "end": 3, "newText": "d"}),
        )
        .await;
        assert_eq!(out, "a\nb\nc\nd\n");
        let (_, out) = run(
            f,
            json!({"path": "f.py", "start": "1", "end": "2", "newText": ""}),
        )
        .await;
        assert_eq!(out, "c\n");
        let (_, out) = run(
            "",
            json!({"path": "f.py", "start": 1, "end": 0, "newText": "x"}),
        )
        .await;
        assert_eq!(out, "x\n");
    }

    #[tokio::test]
    async fn copied_numbers_come_off_and_crlf_stays() {
        let (r, out) = run(
            "a\r\nb\r\n",
            json!({"path": "f.py", "start": 2, "end": 2, "newText": "2|  b2"}),
        )
        .await;
        assert_eq!(out, "a\r\n  b2\r\n");
        assert!(r.content.contains("left out"));
    }

    #[tokio::test]
    async fn bad_ranges_say_what_the_file_has() {
        let f = "a\nb\n";
        let (r, out) = run(
            f,
            json!({"path": "f.py", "start": 2, "end": 5, "newText": "x"}),
        )
        .await;
        assert!(!r.ok && r.content.contains("has 2 lines") && r.content.contains("2|b"));
        assert_eq!(out, f);
        let (r, _) = run(
            f,
            json!({"path": "f.py", "start": 2, "end": 0, "newText": "x"}),
        )
        .await;
        assert!(!r.ok && r.content.contains("before start"));
        let (r, _) = run(
            f,
            json!({"path": "f.py", "start": 0, "end": 1, "newText": "x"}),
        )
        .await;
        assert!(!r.ok);
        let (r, _) = run(
            f,
            json!({"path": "f.py", "start": 1, "end": 1, "newText": "a"}),
        )
        .await;
        assert!(!r.ok && r.content.contains("No changes"));
        let (r, _) = run(f, json!({"path": "f.py", "end": 1, "newText": "a"})).await;
        assert!(!r.ok && r.content.contains("`start`"));
    }
}
