//! `read` with numbered or anchored lines, and the line-level file model the
//! edit designs share.  Quoting text back is where small models fail an
//! edit (a space off, a line misremembered), so these designs have the model
//! name lines instead, and `read` has to show it the names.

use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;

use crate::truncate::{self, MAX_BYTES, MAX_LINES};
use crate::{Args, builtin, finish, resolve};

/// How `read` labels each line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineStyle {
    /// `12|text`, for `edit_lines`.
    Numbers,
    /// `12:kq|text`, for `edit_anchor`.
    Anchors,
}

impl LineStyle {
    pub fn label(self, n: usize, line: &str) -> String {
        match self {
            LineStyle::Numbers => format!("{n}|{line}"),
            LineStyle::Anchors => format!("{n}:{}|{line}", hash(line)),
        }
    }
}

/// Two letters from a line's text.  It only has to catch a line that changed
/// under a remembered line number, so two letters (676 values) are enough,
/// and they cost the model one token or two per line.  Trailing whitespace
/// is left out, so an editor's or a model's stray space doesn't stale it.
pub fn hash(line: &str) -> String {
    let mut h: u32 = 0x811c_9dc5;
    for b in line.trim_end().bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    let a = (b'a' + (h % 26) as u8) as char;
    let b = (b'a' + ((h / 26) % 26) as u8) as char;
    format!("{a}{b}")
}

/// A text file as lines, remembering what joins them so a write puts back
/// the same line endings and final newline.
#[derive(Clone, Debug, PartialEq)]
pub struct Text {
    pub lines: Vec<String>,
    pub newline_at_end: bool,
    pub crlf: bool,
    pub bom: bool,
}

impl Text {
    pub fn parse(s: &str) -> Text {
        let bom = s.starts_with('\u{feff}');
        let s = s.strip_prefix('\u{feff}').unwrap_or(s);
        let crlf = s.contains("\r\n");
        let newline_at_end = s.ends_with('\n');
        let body = s.strip_suffix('\n').unwrap_or(s);
        let lines = if s.is_empty() {
            Vec::new()
        } else {
            body.split('\n')
                .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
                .collect()
        };
        Text {
            lines,
            newline_at_end,
            crlf,
            bom,
        }
    }

    pub fn render(&self) -> String {
        let eol = if self.crlf { "\r\n" } else { "\n" };
        let mut out = String::new();
        if self.bom {
            out.push('\u{feff}');
        }
        out.push_str(&self.lines.join(eol));
        if self.newline_at_end && !self.lines.is_empty() {
            out.push_str(eol);
        }
        out
    }

    /// Lines `from..=to` (1-based, clamped), labelled, for errors and replies.
    pub fn region(&self, from: usize, to: usize, style: LineStyle) -> String {
        let from = from.max(1);
        let to = to.min(self.lines.len());
        if from > to {
            return "(no lines)".into();
        }
        (from..=to)
            .map(|n| style.label(n, &self.lines[n - 1]))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Reads `shown` as a text file, with errors a model can act on.
pub async fn load(cx: &ToolCx, shown: &str) -> Result<(PathBuf, Text), String> {
    let path = resolve(shown, &cx.cwd);
    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(_) if path.is_dir() => {
            return Err(format!("{shown} is a directory, not a file."));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("File not found: {shown}"));
        }
        Err(e) => return Err(format!("Could not read {shown}: {e}")),
    };
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Err(format!("{shown} looks like a binary file."));
    }
    Ok((path, Text::parse(&String::from_utf8_lossy(&bytes))))
}

pub async fn save(path: &PathBuf, shown: &str, text: &Text) -> Result<(), String> {
    tokio::fs::write(path, text.render())
        .await
        .map_err(|e| format!("Could not write {shown}: {e}"))
}

/// New lines from a model's `newText`: one trailing newline is the end of
/// the last line, not an empty line after it, and labels copied from `read`
/// (every line `12|` or `12:kq|`) come off, since they were never text.
pub fn new_lines(text: &str) -> (Vec<String>, bool) {
    if text.is_empty() {
        return (Vec::new(), false);
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    let lines: Vec<&str> = body
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let labelled = lines.iter().all(|l| l.is_empty() || label_len(l).is_some())
        && lines.iter().any(|l| !l.is_empty());
    if labelled {
        let out = lines
            .iter()
            .map(|l| label_len(l).map_or(*l, |i| &l[i..]).to_string())
            .collect();
        return (out, true);
    }
    (lines.iter().map(|l| l.to_string()).collect(), false)
}

/// The length of a `12|` or `12:kq|` label at the start of `l`.
fn label_len(l: &str) -> Option<usize> {
    let digits = l.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    match &l.as_bytes()[digits..] {
        [b'|', ..] => Some(digits + 1),
        [b':', a, b, b'|', ..] if a.is_ascii_lowercase() && b.is_ascii_lowercase() => {
            Some(digits + 4)
        }
        _ => None,
    }
}

/// `read`, labelling every line, with Pi's caps and continuation notes.
pub struct NumberedRead {
    pub style: LineStyle,
}

#[async_trait]
impl Tool for NumberedRead {
    fn spec(&self) -> ToolSpec {
        let (shape, use_it) = match self.style {
            LineStyle::Numbers => (
                "`<line number>|<text>`",
                "Give these numbers to edit_lines.",
            ),
            LineStyle::Anchors => (
                "`<line>:<hash>|<text>`",
                "`<line>:<hash>` (such as `12:kq`) is the line's anchor for edit_anchor.",
            ),
        };
        builtin(
            "read",
            &format!(
                "Read a text file. Each line is shown as {shape}: the label and the bar are not \
                 part of the file. {use_it} Output stops at {MAX_LINES} lines or {}KB, whichever \
                 comes first, and then ends with the offset to continue from. Use offset and \
                 limit to read part of a large file.",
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
        finish(read(&cx, input, self.style).await)
    }
}

async fn read(cx: &ToolCx, input: Value, style: LineStyle) -> Result<String, String> {
    let args = Args::new(input)?;
    let shown = args.str("path")?;
    let offset = args.opt_usize("offset")?;
    let limit = args.opt_usize("limit")?;
    let (_, text) = load(cx, shown).await?;
    let total = text.lines.len();
    if total == 0 {
        return Ok("(empty file)".into());
    }
    let start = offset.map_or(0, |o| o.saturating_sub(1));
    if start >= total {
        return Err(format!(
            "Offset {} is beyond the end of {shown} ({total} lines in total)",
            offset.unwrap_or(0)
        ));
    }
    let end = limit.map_or(total, |l| (start + l).min(total));
    let labelled = text.region(start + 1, end, style);
    let t = truncate::head(&labelled, MAX_LINES, MAX_BYTES);
    let first = start + 1;
    if t.first_line_too_long {
        return Ok(format!(
            "[Line {first} is over the {} limit. Use bash: sed -n '{first}p' {shown} | head -c {MAX_BYTES}]",
            truncate::size(MAX_BYTES)
        ));
    }
    if t.by.is_some() {
        let last = first + t.output_lines - 1;
        return Ok(format!(
            "{}\n\n[Showing lines {first}-{last} of {total}. Use offset={} to continue.]",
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::cx;

    #[test]
    fn text_round_trips_endings() {
        for s in ["", "a", "a\n", "a\nb\n", "\n", "a\r\nb\r\n", "\u{feff}x\n"] {
            assert_eq!(Text::parse(s).render(), s, "{s:?}");
        }
        assert_eq!(Text::parse("a\n\nb").lines, ["a", "", "b"]);
        assert!(Text::parse("").lines.is_empty());
    }

    #[test]
    fn hashes_are_two_letters_and_ignore_trailing_space() {
        let h = hash("    return x");
        assert_eq!(h.len(), 2);
        assert!(h.bytes().all(|b| b.is_ascii_lowercase()));
        assert_eq!(h, hash("    return x  "));
        assert_ne!(hash("a"), hash("b"));
    }

    #[test]
    fn new_lines_drop_one_newline_and_copied_labels() {
        assert_eq!(new_lines("a\nb\n"), (vec!["a".into(), "b".into()], false));
        assert_eq!(new_lines("a\n\n"), (vec!["a".into(), "".into()], false));
        assert_eq!(new_lines(""), (vec![], false));
        assert_eq!(
            new_lines("3|x = 1\n\n4:kq|  y"),
            (vec!["x = 1".into(), "".into(), "  y".into()], true)
        );
        assert!(!new_lines("3|x\nplain").1);
        assert!(!new_lines("x | y").1);
    }

    #[tokio::test]
    async fn read_labels_lines_and_pages() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f.py"), "def f():\n    pass\n").unwrap();
        let numbers = NumberedRead {
            style: LineStyle::Numbers,
        };
        let r = numbers.call(cx(d.path()), json!({"path": "f.py"})).await;
        assert!(r.ok);
        assert_eq!(r.content, "1|def f():\n2|    pass");
        let anchors = NumberedRead {
            style: LineStyle::Anchors,
        };
        let r = anchors
            .call(cx(d.path()), json!({"path": "f.py", "offset": 2}))
            .await;
        assert_eq!(r.content, format!("2:{}|    pass", hash("    pass")));
        let r = anchors
            .call(cx(d.path()), json!({"path": "f.py", "limit": 1}))
            .await;
        assert!(
            r.content.ends_with("Use offset=2 to continue.]"),
            "{}",
            r.content
        );
        let r = numbers.call(cx(d.path()), json!({"path": "nope.py"})).await;
        assert!(!r.ok && r.content.contains("not found"));
        assert_eq!(numbers.spec().name, "read");
        assert!(anchors.spec().description.contains("edit_anchor"));
    }
}
