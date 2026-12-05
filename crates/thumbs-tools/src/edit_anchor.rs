//! `edit_anchor`: replace lines named by `<line>:<hash>` anchors, the
//! "hashline" idea.  Like `edit_lines` the model never quotes the text it
//! replaces, and the hash catches what plain numbers can't: a line that
//! moved or changed since the model last read it.  A stale anchor is
//! refused with the current lines around it, so the retry needs no read.

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;

use crate::numbered::{self, LineStyle, Text, hash};
use crate::{Args, builtin, finish_change};

pub struct EditAnchor;

#[async_trait]
impl Tool for EditAnchor {
    fn spec(&self) -> ToolSpec {
        builtin(
            "edit_anchor",
            "Replace whole lines of a file, named by the anchors read shows (`<line>:<hash>`, \
             such as `12:kq`). Each edit replaces the lines from anchor through endAnchor \
             (inclusive; endAnchor defaults to anchor) with newText: the complete new lines, \
             without anchors. An empty newText deletes the lines. To insert, repeat the anchored \
             line in newText with the new lines before or after it. Anchors must match the file \
             as it is now: if a line changed since you read it, the edit is refused and the \
             current lines are shown. Edits in one call use anchors from the same read and must \
             not overlap. The reply shows fresh anchors around each change.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File to edit, relative to the working directory or absolute"},
                    "edits": {
                        "type": "array",
                        "description": "One or more line replacements, anchored to the file as read",
                        "items": {
                            "type": "object",
                            "properties": {
                                "anchor": {"type": "string", "description": "First line to replace, as `<line>:<hash>` from read"},
                                "endAnchor": {"type": "string", "description": "Last line to replace, inclusive. Without it, only the anchored line is replaced"},
                                "newText": {"type": "string", "description": "The lines that replace them, without anchors"}
                            },
                            "required": ["anchor", "newText"]
                        }
                    }
                },
                "required": ["path", "edits"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        finish_change(edit_anchor(&cx, input).await)
    }
}

struct Change {
    first: usize,
    last: usize,
    lines: Vec<String>,
    unlabelled: bool,
}

/// `12:kq` to (12, "kq").  Forgives what models do to a copied anchor: the
/// rest of the line after `|`, spaces, an `L` in front.
fn parse_anchor(raw: &str) -> Result<(usize, String), String> {
    let s = raw.split('|').next().unwrap_or("").trim();
    let s = s.trim_start_matches(['L', 'l']).trim();
    let (n, h) = s.split_once(':').unwrap_or((s, ""));
    let n: usize = n.trim().parse().map_err(|_| {
        format!("`{raw}` isn't an anchor: anchors look like `12:kq`, copied from read")
    })?;
    let h = h.trim();
    if h.is_empty() {
        return Err(format!(
            "Anchor `{raw}` has no hash: anchors look like `12:kq`, copied from read"
        ));
    }
    Ok((n, h.to_string()))
}

/// The line an anchor names, if it is still what the model saw.
fn locate(text: &Text, raw: &str, shown: &str) -> Result<usize, String> {
    let (n, h) = parse_anchor(raw)?;
    let total = text.lines.len();
    let around = |n: usize| text.region(n.saturating_sub(3), n + 3, LineStyle::Anchors);
    if n == 0 || n > total {
        return Err(format!(
            "Anchor {raw} is past the end of {shown}, which has {total} lines. Its last lines:\n{}",
            around(total)
        ));
    }
    let now = hash(&text.lines[n - 1]);
    if now != h {
        return Err(format!(
            "Anchor {n}:{h} is stale: line {n} of {shown} has changed since it was read (it is \
             {n}:{now} now). Nothing was edited. The current lines around it:\n{}",
            around(n)
        ));
    }
    Ok(n)
}

/// An edit under another name.  Small models rename the list (gemma-4-e4b
/// sent `{"edit_anchor": {anchor, newText}}`), and an object or list of
/// objects with an `anchor` can only mean one thing.
fn renamed(args: &Args) -> Option<Vec<Value>> {
    let has_anchor = |v: &Value| v.get("anchor").is_some();
    args.0.as_object()?.values().find_map(|v| match v {
        Value::Object(_) if has_anchor(v) => Some(vec![v.clone()]),
        Value::Array(a) if !a.is_empty() && a.iter().all(has_anchor) => Some(a.clone()),
        _ => None,
    })
}

fn edits(args: &Args) -> Result<Vec<Value>, String> {
    if args.get("edits").is_none()
        && let Some(found) = renamed(args)
    {
        return Ok(found);
    }
    match args.get("edits") {
        Some(Value::Array(a)) if !a.is_empty() => Ok(a.clone()),
        Some(Value::Array(_)) => Err("`edits` is empty: give at least one edit".into()),
        Some(Value::String(s)) => match serde_json::from_str(s) {
            Ok(Value::Array(a)) => Ok(a),
            _ => Err("`edits` must be an array of {anchor, endAnchor, newText}".into()),
        },
        Some(Value::Object(o)) => Ok(vec![Value::Object(o.clone())]),
        Some(_) => Err("`edits` must be an array of {anchor, endAnchor, newText}".into()),
        None if args.get("anchor").is_some() => Ok(vec![args.0.clone()]),
        None => Err("Missing required parameter `edits` (an array of {anchor, newText})".into()),
    }
}

async fn edit_anchor(cx: &ToolCx, input: Value) -> Result<String, String> {
    let args = Args::new(input)?;
    let shown = args.str("path")?;
    let raw = edits(&args)?;
    let (path, mut text) = numbered::load(cx, shown).await?;
    let mut changes = Vec::new();
    for (i, e) in raw.into_iter().enumerate() {
        let e = Args::new(e).map_err(|_| format!("edits[{i}] must be an object"))?;
        let first = locate(&text, e.str("anchor")?, shown)?;
        let last = match e.opt_str("endAnchor")? {
            Some(end) if !end.trim().is_empty() => locate(&text, end, shown)?,
            _ => first,
        };
        if last < first {
            return Err(format!(
                "edits[{i}]: endAnchor (line {last}) is before anchor (line {first})"
            ));
        }
        let (lines, unlabelled) = numbered::new_lines(e.str("newText")?);
        changes.push(Change {
            first,
            last,
            lines,
            unlabelled,
        });
    }
    changes.sort_by_key(|c| c.first);
    for w in changes.windows(2) {
        if w[1].first <= w[0].last {
            return Err(format!(
                "Two edits overlap at lines {}-{} and {}-{}. Merge them into one edit.",
                w[0].first, w[0].last, w[1].first, w[1].last
            ));
        }
    }
    if changes
        .iter()
        .all(|c| text.lines[c.first - 1..c.last] == c.lines[..])
    {
        return Err(format!(
            "No changes made to {shown}: newText is the same as the lines it replaces."
        ));
    }
    let unlabelled = changes.iter().any(|c| c.unlabelled);
    let mut spans = Vec::new();
    let mut shift: isize = 0;
    for c in &changes {
        let start = (c.first as isize + shift) as usize;
        spans.push((start, c.lines.len()));
        shift += c.lines.len() as isize - (c.last - c.first + 1) as isize;
    }
    for c in changes.iter().rev() {
        text.lines.splice(c.first - 1..c.last, c.lines.clone());
    }
    numbered::save(&path, shown, &text).await?;
    let regions: Vec<String> = spans
        .iter()
        .map(|&(start, n)| text.region(start.saturating_sub(1), start + n, LineStyle::Anchors))
        .collect();
    let note = if unlabelled {
        " (anchors copied into newText were left out)"
    } else {
        ""
    };
    Ok(format!(
        "Edited {shown}: {} change{}{note}. It now has {} lines. Fresh anchors around each \
         change:\n{}",
        spans.len(),
        if spans.len() == 1 { "" } else { "s" },
        text.lines.len(),
        regions.join("\n...\n")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::cx;

    fn a(n: usize, line: &str) -> String {
        format!("{n}:{}", hash(line))
    }

    async fn run(file: &str, input: Value) -> (ToolResult, String) {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f.py"), file).unwrap();
        let r = EditAnchor.call(cx(d.path()), input).await;
        (r, std::fs::read_to_string(d.path().join("f.py")).unwrap())
    }

    #[tokio::test]
    async fn replaces_ranges_and_shows_fresh_anchors() {
        let f = "def f():\n    pass\n\ndef g():\n    pass\n";
        let input = json!({"path": "f.py", "edits": [
            {"anchor": a(2, "    pass"), "newText": "    return 1\n    # done"},
            {"anchor": a(4, "def g():"), "endAnchor": a(5, "    pass"), "newText": ""}
        ]});
        let (r, out) = run(f, input).await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(out, "def f():\n    return 1\n    # done\n\n");
        assert!(
            r.content
                .contains(&format!("{}|    # done", a(3, "    # done"))),
            "{}",
            r.content
        );
    }

    #[tokio::test]
    async fn a_stale_anchor_is_refused_with_the_lines_around_it() {
        let f = "a\nb\nc\n";
        let (r, out) = run(
            f,
            json!({"path": "f.py", "edits": [{"anchor": a(2, "old b"), "newText": "x"}]}),
        )
        .await;
        assert!(!r.ok);
        assert!(r.content.contains("stale"), "{}", r.content);
        assert!(r.content.contains(&format!("{}|b", a(2, "b"))));
        assert_eq!(out, f);
        let (r, _) = run(
            f,
            json!({"path": "f.py", "edits": [{"anchor": "2", "newText": "x"}]}),
        )
        .await;
        assert!(!r.ok && r.content.contains("no hash"));
        let (r, _) = run(
            f,
            json!({"path": "f.py", "edits": [{"anchor": "9:aa", "newText": "x"}]}),
        )
        .await;
        assert!(!r.ok && r.content.contains("past the end"));
    }

    #[tokio::test]
    async fn copied_anchors_and_loose_shapes_are_forgiven() {
        let f = "a\nb\n";
        let copied = format!("{}|b", a(2, "b"));
        let input =
            json!({"path": "f.py", "anchor": copied, "newText": format!("{}|B", a(2, "b"))});
        let (r, out) = run(f, input).await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(out, "a\nB\n");
        let edits = json!([{"anchor": a(1, "a"), "newText": "A"}]).to_string();
        let (r, out) = run(f, json!({"path": "f.py", "edits": edits})).await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(out, "A\nb\n");
        let renamed = json!({"path": "f.py", "edit_anchor": {"anchor": a(1, "a"), "newText": "Z"}});
        let (r, out) = run(f, renamed).await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(out, "Z\nb\n");
    }

    #[tokio::test]
    async fn overlaps_and_no_ops_fail_and_change_nothing() {
        let f = "a\nb\nc\n";
        let input = json!({"path": "f.py", "edits": [
            {"anchor": a(1, "a"), "endAnchor": a(2, "b"), "newText": "x"},
            {"anchor": a(2, "b"), "newText": "y"}
        ]});
        let (r, out) = run(f, input).await;
        assert!(!r.ok && r.content.contains("overlap"));
        assert_eq!(out, f);
        let (r, _) = run(
            f,
            json!({"path": "f.py", "edits": [{"anchor": a(1, "a"), "newText": "a"}]}),
        )
        .await;
        assert!(!r.ok && r.content.contains("No changes"));
    }
}
