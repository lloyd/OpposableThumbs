//! `edit`: exact text replacement, one block or several.  Most failed edits
//! from small models are an `oldText` that's slightly off, so the errors say
//! where the text nearly matched instead of only that it didn't.

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;

use crate::{Args, builtin, finish, resolve};

pub struct Edit;

#[async_trait]
impl Tool for Edit {
    fn spec(&self) -> ToolSpec {
        builtin(
            "edit",
            "Change part of a file by exact text replacement. oldText must match exactly one \
             place in the file, whitespace and newlines included; add surrounding lines until \
             it does. For several changes to one file, pass edits instead: each is matched \
             against the original file, and they must not overlap.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File to edit, relative to the working directory or absolute"},
                    "oldText": {"type": "string", "description": "The exact text to replace"},
                    "newText": {"type": "string", "description": "The text to put in its place"},
                    "edits": {
                        "type": "array",
                        "description": "Several replacements in one call, instead of oldText and newText",
                        "items": {
                            "type": "object",
                            "properties": {
                                "oldText": {"type": "string"},
                                "newText": {"type": "string"}
                            },
                            "required": ["oldText", "newText"]
                        }
                    }
                },
                "required": ["path"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        finish(edit(&cx, input).await)
    }
}

#[derive(Debug, PartialEq)]
struct Change {
    old: String,
    new: String,
}

/// The first of these key pairs a model used.  Pi's names come first; the
/// others are what models trained on other harnesses tend to send.
const KEYS: [(&str, &str); 3] = [
    ("oldText", "newText"),
    ("old_text", "new_text"),
    ("old_string", "new_string"),
];

fn one_change(v: &Value) -> Option<Result<Change, String>> {
    KEYS.iter().find_map(|(o, n)| {
        let old = v.get(*o)?;
        Some(match (old.as_str(), v.get(*n).and_then(Value::as_str)) {
            (Some(old), Some(new)) => Ok(Change {
                old: old.into(),
                new: new.into(),
            }),
            (Some(_), None) => Err(format!("`{o}` needs a matching `{n}` string")),
            _ => Err(format!("`{o}` must be a string")),
        })
    })
}

/// Accepts `edits` as an array, a single object or a JSON string of either,
/// plus a top-level oldText/newText pair, because models send all of them.
fn changes(args: &Args) -> Result<Vec<Change>, String> {
    let mut out = Vec::new();
    if let Some(edits) = args.get("edits") {
        let parsed;
        let edits = match edits {
            Value::String(s) => {
                parsed = serde_json::from_str::<Value>(s).map_err(|_| {
                    "`edits` must be a list of {oldText, newText} objects".to_string()
                })?;
                &parsed
            }
            v => v,
        };
        let list = match edits {
            Value::Array(a) => a.iter().collect(),
            v @ Value::Object(_) => vec![v],
            _ => return Err("`edits` must be a list of {oldText, newText} objects".into()),
        };
        for (i, e) in list.into_iter().enumerate() {
            match one_change(e) {
                Some(c) => out.push(c.map_err(|m| format!("edits[{i}]: {m}"))?),
                None => return Err(format!("edits[{i}] needs oldText and newText strings")),
            }
        }
    }
    if let Some(c) = one_change(&args.0) {
        out.push(c?);
    }
    if out.is_empty() {
        return Err("Give oldText and newText, or edits: a list of {oldText, newText}".into());
    }
    Ok(out)
}

async fn edit(cx: &ToolCx, input: Value) -> Result<String, String> {
    let args = Args::new(input)?;
    let shown = args.str("path")?;
    let changes = changes(&args)?;
    if cx.cancel.is_cancelled() {
        return Err("Operation aborted".into());
    }
    let path = resolve(shown, &cx.cwd);
    let raw = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                format!("File not found: {shown}. Use write to create a new file.")
            }
            std::io::ErrorKind::InvalidData => {
                format!("{shown} isn't UTF-8 text, so it can't be edited")
            }
            _ => format!("Could not read {shown}: {e}"),
        })?;
    let (bom, body) = match raw.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", raw.as_str()),
    };
    let crlf = body.contains("\r\n");
    let text = if crlf {
        body.replace("\r\n", "\n")
    } else {
        body.to_string()
    };
    let (new_text, lines) = apply(&text, &changes, shown)?;
    let new_text = if crlf {
        new_text.replace('\n', "\r\n")
    } else {
        new_text
    };
    tokio::fs::write(&path, format!("{bom}{new_text}"))
        .await
        .map_err(|e| format!("Could not write {shown}: {e}"))?;
    let at = lines.iter().map(|l| l.to_string()).collect::<Vec<_>>();
    let (blocks, lines_word) = if at.len() == 1 {
        ("block", "line")
    } else {
        ("blocks", "lines")
    };
    Ok(format!(
        "Successfully replaced {} {blocks} in {shown} (at {lines_word} {}).",
        at.len(),
        and_list(&at)
    ))
}

fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

fn line_of(text: &str, byte: usize) -> usize {
    text[..byte].matches('\n').count() + 1
}

/// Applies every change against the original text, returning the result and
/// the line each change starts on in the new text.
fn apply(text: &str, changes: &[Change], shown: &str) -> Result<(String, Vec<usize>), String> {
    let many = changes.len() > 1;
    let name = |i: usize| {
        if many {
            format!("edits[{i}].oldText")
        } else {
            "oldText".to_string()
        }
    };
    let mut loose: Option<Loose> = None;
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    for (i, c) in changes.iter().enumerate() {
        let old = c.old.replace("\r\n", "\n");
        if old.is_empty() {
            return Err(format!(
                "{} is empty. It must be text copied from {shown}.",
                name(i)
            ));
        }
        let exact: Vec<usize> = text.match_indices(&old).map(|(at, _)| at).collect();
        let span = match exact.as_slice() {
            [at] => (*at, at + old.len()),
            [] => {
                let l = loose.get_or_insert_with(|| Loose::new(text));
                let want = Loose::new(&old).text;
                let found: Vec<usize> = l.text.match_indices(&want).map(|(at, _)| at).collect();
                match found.as_slice() {
                    [at] => l.original_span(*at, want.len()),
                    [] => return Err(not_found(text, &old, &name(i), shown)),
                    many => {
                        let at: Vec<usize> =
                            many.iter().map(|&b| l.original_span(b, 1).0).collect();
                        return Err(duplicates(text, &at, &name(i), shown));
                    }
                }
            }
            many => return Err(duplicates(text, many, &name(i), shown)),
        };
        spans.push((span.0, span.1, i));
    }
    spans.sort();
    for w in spans.windows(2) {
        if w[0].1 > w[1].0 {
            return Err(format!(
                "edits[{}] and edits[{}] overlap in {shown}. Merge them into one edit, or make them cover separate text.",
                w[0].2, w[1].2
            ));
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut lines = Vec::new();
    let mut pos = 0;
    for &(start, end, i) in &spans {
        out.push_str(&text[pos..start]);
        lines.push(out.matches('\n').count() + 1);
        out.push_str(&changes[i].new.replace("\r\n", "\n"));
        pos = end;
    }
    out.push_str(&text[pos..]);
    if out == text {
        return Err(format!(
            "No changes made to {shown}: newText is the same as the text it replaces."
        ));
    }
    Ok((out, lines))
}

/// Text with trailing whitespace dropped from each line and typographic
/// quotes, dashes and spaces made plain, remembering where each byte came
/// from.  Pi falls back to the same kind of match when the exact one fails.
struct Loose {
    text: String,
    /// For each byte of `text`, the span of the original char it came from.
    from: Vec<(usize, usize)>,
}

impl Loose {
    fn new(original: &str) -> Self {
        let mut text = String::with_capacity(original.len());
        let mut from = Vec::with_capacity(original.len());
        let mut base = 0;
        for line in original.split_inclusive('\n') {
            let body = line.strip_suffix('\n').unwrap_or(line);
            for (at, ch) in body.trim_end().char_indices() {
                let plain = plain(ch);
                let span = (base + at, base + at + ch.len_utf8());
                for _ in 0..plain.len_utf8() {
                    from.push(span);
                }
                text.push(plain);
            }
            if line.ends_with('\n') {
                from.push((base + body.len(), base + line.len()));
                text.push('\n');
            }
            base += line.len();
        }
        Loose { text, from }
    }

    fn original_span(&self, at: usize, len: usize) -> (usize, usize) {
        (self.from[at].0, self.from[at + len - 1].1)
    }
}

fn plain(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        c => c,
    }
}

fn duplicates(text: &str, at: &[usize], name: &str, shown: &str) -> String {
    let mut lines: Vec<String> = at
        .iter()
        .take(10)
        .map(|&b| line_of(text, b).to_string())
        .collect();
    if at.len() > 10 {
        lines.push("more".into());
    }
    format!(
        "{name} matches {} places in {shown} (lines {}). It must match exactly one: include \
         more of the surrounding lines so it's unique.",
        at.len(),
        and_list(&lines)
    )
}

const SNIPPET_LINES: usize = 20;
const SNIPPET_BYTES: usize = 2048;

fn not_found(text: &str, old: &str, name: &str, shown: &str) -> String {
    let mut msg = format!(
        "{name} was not found in {shown}. It must match the file exactly, including whitespace, \
         indentation and newlines."
    );
    let file: Vec<&str> = text.lines().collect();
    let want: Vec<&str> = old.lines().collect();
    let Some((first_i, first)) = want.iter().enumerate().find(|(_, l)| !l.trim().is_empty()) else {
        return msg;
    };
    let first = first.trim();
    let same = file.iter().position(|l| l.trim() == first);
    let hint = match same {
        Some(n) => {
            let start = n.saturating_sub(first_i);
            let end = (start + want.len() + 2)
                .min(file.len())
                .min(start + SNIPPET_LINES);
            let snippet =
                crate::truncate::start_within(&file[start..end].join("\n"), SNIPPET_BYTES)
                    .to_string();
            format!(
                "\n\nIts first line matches line {} once whitespace is ignored, but what follows \
                 differs. Lines {}-{end} of the file are:\n```\n{snippet}\n```",
                n + 1,
                start + 1
            )
        }
        None => match closest(&file, first) {
            Some((n, line)) => format!(
                "\n\nThe closest line is {}:\n```\n{}\n```",
                n + 1,
                crate::truncate::start_within(line, 400)
            ),
            None => String::new(),
        },
    };
    msg.push_str(&hint);
    msg.push_str("\nRead the file again if you are unsure of its current text.");
    msg
}

/// The file line most like `want` by shared character pairs, if any is
/// close enough to be worth showing.
fn closest<'a>(file: &[&'a str], want: &str) -> Option<(usize, &'a str)> {
    let pairs = |s: &str| {
        let c: Vec<char> = s.trim().chars().collect();
        let mut v: Vec<(char, char)> = c.windows(2).map(|w| (w[0], w[1])).collect();
        v.sort();
        v
    };
    let a = pairs(want);
    if a.is_empty() {
        return None;
    }
    let mut best = (0.0, 0);
    for (n, line) in file.iter().enumerate() {
        let b = pairs(line);
        if b.is_empty() {
            continue;
        }
        let (mut i, mut j, mut shared) = (0, 0, 0);
        while i < a.len() && j < b.len() {
            match a[i].cmp(&b[j]) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    shared += 1;
                    i += 1;
                    j += 1;
                }
            }
        }
        let score = 2.0 * shared as f64 / (a.len() + b.len()) as f64;
        if score > best.0 {
            best = (score, n);
        }
    }
    (best.0 >= 0.6).then(|| (best.1, file[best.1]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::cx;
    use std::fs;
    use std::path::Path;

    async fn run(dir: &Path, input: Value) -> ToolResult {
        Edit.call(cx(dir), input).await
    }

    fn file(dir: &Path, text: &str) {
        fs::write(dir.join("f.rs"), text).unwrap();
    }

    fn read(dir: &Path) -> String {
        fs::read_to_string(dir.join("f.rs")).unwrap()
    }

    #[tokio::test]
    async fn replaces_a_unique_match() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "fn a() {}\nfn b() {}\n");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "fn b() {}", "newText": "fn c() {}"}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(
            r.content,
            "Successfully replaced 1 block in f.rs (at line 2)."
        );
        assert_eq!(read(d.path()), "fn a() {}\nfn c() {}\n");
    }

    #[tokio::test]
    async fn applies_several_edits_against_the_original() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "one\ntwo\nthree\nfour\n");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "edits": [
                {"oldText": "four", "newText": "4"},
                {"oldText": "one\n", "newText": "1\n1b\n"}
            ]}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(read(d.path()), "1\n1b\ntwo\nthree\n4\n");
        assert!(
            r.content.contains("2 blocks") && r.content.contains("lines 1 and 5"),
            "{}",
            r.content
        );
    }

    #[tokio::test]
    async fn accepts_edits_as_a_string_or_object_and_other_key_names() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "a b c");
        let s = json!({"path": "f.rs", "edits": "[{\"oldText\":\"a\",\"newText\":\"A\"}]"});
        assert!(run(d.path(), s).await.ok);
        let o = json!({"path": "f.rs", "edits": {"oldText": "b", "newText": "B"}});
        assert!(run(d.path(), o).await.ok);
        let cc = json!({"path": "f.rs", "old_string": "c", "new_string": "C"});
        assert!(run(d.path(), cc).await.ok);
        assert_eq!(read(d.path()), "A B C");
    }

    #[tokio::test]
    async fn several_matches_name_their_lines() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "x = 1\ny = 2\nx = 1\n");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "x = 1", "newText": "x = 3"}),
        )
        .await;
        assert!(!r.ok);
        assert!(
            r.content.contains("matches 2 places") && r.content.contains("lines 1 and 3"),
            "{}",
            r.content
        );
        assert_eq!(read(d.path()), "x = 1\ny = 2\nx = 1\n");
    }

    #[tokio::test]
    async fn not_found_shows_the_near_miss() {
        let d = tempfile::tempdir().unwrap();
        file(
            d.path(),
            "fn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n",
        );
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "fn main() {\n  let x = 1;", "newText": "z"}),
        )
        .await;
        assert!(!r.ok);
        assert!(r.content.contains("was not found"), "{}", r.content);
        assert!(
            r.content.contains("matches line 1") && r.content.contains("    let x = 1;"),
            "{}",
            r.content
        );

        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "printn!(\"{x}\");", "newText": "z"}),
        )
        .await;
        assert!(r.content.contains("closest line is 3"), "{}", r.content);

        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "nothing like it", "newText": "z"}),
        )
        .await;
        assert!(!r.content.contains("closest"), "{}", r.content);
    }

    #[tokio::test]
    async fn falls_back_to_a_loose_match() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "let s = \u{201C}hi\u{201D};   \nnext\n");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "let s = \"hi\";\nnext", "newText": "done"}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(read(d.path()), "done\n");
    }

    #[tokio::test]
    async fn keeps_crlf_and_bom() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "\u{feff}a\r\nb\r\nc\r\n");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "a\nb", "newText": "a\nB\nb2"}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(read(d.path()), "\u{feff}a\r\nB\r\nb2\r\nc\r\n");
    }

    #[tokio::test]
    async fn rejects_overlap_empty_noop_and_missing_files() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "abcdef");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "edits": [{"oldText": "abcd", "newText": "x"}, {"oldText": "cdef", "newText": "y"}]}),
        )
        .await;
        assert!(r.content.contains("overlap"), "{}", r.content);
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "", "newText": "x"}),
        )
        .await;
        assert!(r.content.contains("empty"), "{}", r.content);
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "abc", "newText": "abc"}),
        )
        .await;
        assert!(r.content.contains("No changes"), "{}", r.content);
        let r = run(
            d.path(),
            json!({"path": "nope.rs", "oldText": "a", "newText": "b"}),
        )
        .await;
        assert!(
            r.content.contains("File not found") && r.content.contains("write"),
            "{}",
            r.content
        );
        let r = run(d.path(), json!({"path": "f.rs"})).await;
        assert!(r.content.contains("oldText and newText"), "{}", r.content);
        let r = run(d.path(), json!({"path": "f.rs", "oldText": "a"})).await;
        assert!(r.content.contains("`newText`"), "{}", r.content);
        assert_eq!(read(d.path()), "abcdef");
    }

    #[test]
    fn loose_maps_back_to_original_bytes() {
        let l = Loose::new("a\u{2014}b  \nc");
        assert_eq!(l.text, "a-b\nc");
        assert_eq!(l.original_span(1, 1), (1, 4));
        assert_eq!(l.original_span(0, 4), (0, 8));
    }
}
