//! Just enough Markdown to make model output readable: fenced code blocks,
//! inline code, bold, headings and bullets.  Anything else stays as typed.
//! Each UI crate carries its own copy because a UI may depend on nothing but
//! `thumbs-proto` (rule 3).

#[derive(Debug, PartialEq)]
pub enum Block<'a> {
    Text(&'a str),
    /// `closed` is false while a streamed fence is still open.
    Code {
        lang: &'a str,
        body: &'a str,
        closed: bool,
    },
}

#[derive(Debug, PartialEq)]
pub enum Inline<'a> {
    Plain(&'a str),
    Code(&'a str),
    Bold(&'a str),
}

#[derive(Debug, PartialEq)]
pub enum Line<'a> {
    Heading(&'a str),
    /// A list item: its indent, then the text after the marker.
    Bullet(&'a str, &'a str),
    Plain(&'a str),
}

/// Byte offset of the backticks on the first line that opens or closes a fence.
fn fence(s: &str) -> Option<usize> {
    let mut start = 0;
    for line in s.split_inclusive('\n') {
        let lead = line.len() - line.trim_start_matches([' ', '\t']).len();
        if line[lead..].starts_with("```") {
            return Some(start + lead);
        }
        start += line.len();
    }
    None
}

/// Splits text into prose and fenced code, in order.
pub fn blocks(s: &str) -> Vec<Block<'_>> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(open) = fence(rest) {
        let before = rest[..open]
            .trim_end_matches([' ', '\t'])
            .trim_matches('\n');
        if !before.trim().is_empty() {
            out.push(Block::Text(before));
        }
        let after = &rest[open + 3..];
        let (lang, body) = match after.find('\n') {
            Some(n) => (after[..n].trim(), &after[n + 1..]),
            None => (after.trim(), ""),
        };
        match fence(body) {
            Some(close) => {
                out.push(Block::Code {
                    lang,
                    body: body[..close]
                        .trim_end_matches([' ', '\t'])
                        .trim_end_matches('\n'),
                    closed: true,
                });
                let tail = &body[close..];
                rest = tail.find('\n').map_or("", |n| &tail[n + 1..]);
            }
            None => {
                out.push(Block::Code {
                    lang,
                    body,
                    closed: false,
                });
                return out;
            }
        }
    }
    let tail = rest.trim_matches('\n');
    if !tail.trim().is_empty() {
        out.push(Block::Text(tail));
    }
    out
}

pub fn line(l: &str) -> Line<'_> {
    let body = l.trim_start();
    let indent = &l[..l.len() - body.len()];
    if let Some(h) = body.strip_prefix('#') {
        let h = h.trim_start_matches('#');
        if h.starts_with(' ') {
            return Line::Heading(h.trim());
        }
    }
    for marker in ["* ", "- ", "+ "] {
        if let Some(item) = body.strip_prefix(marker) {
            return Line::Bullet(indent, item.trim_start());
        }
    }
    Line::Plain(l)
}

/// Splits one line into plain text, `code` and **bold** runs.  An opener with
/// no closer is plain text, so half-streamed markup reads as typed.
pub fn inline(s: &str) -> Vec<Inline<'_>> {
    let mut out = Vec::new();
    let mut rest = s;
    loop {
        let tick = rest.find('`');
        let star = rest.find("**");
        let (at, code) = match (tick, star) {
            (Some(t), Some(b)) if t < b => (t, true),
            (Some(t), None) => (t, true),
            (_, Some(b)) => (b, false),
            (None, None) => break,
        };
        let open = if code { 1 } else { 2 };
        let after = &rest[at + open..];
        let close = if code {
            after.find('`')
        } else {
            after.find("**")
        };
        match close.filter(|&c| c > 0) {
            Some(c) => {
                if at > 0 {
                    out.push(Inline::Plain(&rest[..at]));
                }
                let inner = &after[..c];
                out.push(if code {
                    Inline::Code(inner)
                } else {
                    Inline::Bold(inner)
                });
                rest = &after[c + open..];
            }
            None => {
                out.push(Inline::Plain(&rest[..at + open]));
                rest = after;
            }
        }
    }
    if !rest.is_empty() {
        out.push(Inline::Plain(rest));
    }
    out
}

/// Splits a run into text and `[text](url)` links: each piece with the URL
/// it points at, if any.  A half-streamed link reads as typed.
pub fn links(s: &str) -> Vec<(&str, Option<&str>)> {
    let mut out = Vec::new();
    let mut rest = s;
    let mut from = 0;
    while let Some(open) = rest[from..].find('[').map(|i| i + from) {
        let found = rest[open..].find("](").map(|i| i + open).and_then(|mid| {
            let end = rest[mid..].find(')')? + mid;
            let (text, url) = (&rest[open + 1..mid], &rest[mid + 2..end]);
            let ok = !text.is_empty()
                && !text.contains('[')
                && (url.starts_with("http://") || url.starts_with("https://"))
                && !url.contains(char::is_whitespace);
            ok.then_some((text, url, end))
        });
        match found {
            Some((text, url, end)) => {
                if open > 0 {
                    out.push((&rest[..open], None));
                }
                out.push((text, Some(url)));
                rest = &rest[end + 1..];
                from = 0;
            }
            None => from = open + 1,
        }
    }
    if !rest.is_empty() {
        out.push((rest, None));
    }
    out
}

/// The cells of a table row, `| a | b |`, or `None` for any other line.
pub fn row(l: &str) -> Option<Vec<&str>> {
    let t = l.trim();
    let inner = t.strip_prefix('|')?.strip_suffix('|')?;
    Some(inner.split('|').map(str::trim).collect())
}

/// Whether a row is the rule under a table's head: `|---|:--:|`.
pub fn rule(cells: &[&str]) -> bool {
    !cells.is_empty()
        && cells
            .iter()
            .all(|c| c.contains('-') && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')))
}

/// Whether rendering would change how `s` reads, so plain text can skip it.
pub fn has_markup(s: &str) -> bool {
    s.contains('`')
        || s.contains("**")
        || s.contains("](http")
        || s.contains("|--")
        || s.contains("| --")
        || s.contains("|:-")
        || s.lines().any(|l| !matches!(line(l), Line::Plain(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_rows_split_into_cells() {
        assert_eq!(row("| Jan | 119.6 |"), Some(vec!["Jan", "119.6"]));
        assert_eq!(row("a | b"), None);
        assert!(rule(&row("|---|:--:|").unwrap()));
        assert!(!rule(&row("| - a | b |").unwrap()));
    }

    #[test]
    fn links_split_from_the_text_around_them() {
        assert_eq!(
            links("see [the plan](https://a.b/c) and [x] (y)"),
            vec![
                ("see ", None),
                ("the plan", Some("https://a.b/c")),
                (" and [x] (y)", None)
            ]
        );
        assert_eq!(
            links("[half](https://a.b"),
            vec![("[half](https://a.b", None)]
        );
        assert_eq!(links("[a](b)"), vec![("[a](b)", None)]);
        assert!(has_markup("[a](https://b.c)"));
    }

    #[test]
    fn fences_split_prose_from_code() {
        let s = "Run this:\n\n```sh\ncargo test\n```\n\nThen look.";
        assert_eq!(
            blocks(s),
            vec![
                Block::Text("Run this:"),
                Block::Code {
                    lang: "sh",
                    body: "cargo test",
                    closed: true
                },
                Block::Text("Then look."),
            ]
        );
    }

    #[test]
    fn an_open_fence_while_streaming_is_code_to_the_end() {
        assert_eq!(
            blocks("a\n```rust\nfn main() {"),
            vec![
                Block::Text("a"),
                Block::Code {
                    lang: "rust",
                    body: "fn main() {",
                    closed: false
                }
            ]
        );
        assert_eq!(
            blocks("```"),
            vec![Block::Code {
                lang: "",
                body: "",
                closed: false
            }]
        );
    }

    #[test]
    fn inline_code_and_bold() {
        assert_eq!(
            inline("the `big.txt` file is **biggest**."),
            vec![
                Inline::Plain("the "),
                Inline::Code("big.txt"),
                Inline::Plain(" file is "),
                Inline::Bold("biggest"),
                Inline::Plain("."),
            ]
        );
        assert_eq!(
            inline("2 ** 3 and `x"),
            vec![
                Inline::Plain("2 **"),
                Inline::Plain(" 3 and `"),
                Inline::Plain("x")
            ]
        );
    }

    #[test]
    fn headings_and_bullets() {
        assert_eq!(line("## Plan"), Line::Heading("Plan"));
        assert_eq!(line("#hashtag"), Line::Plain("#hashtag"));
        assert_eq!(line("  * item"), Line::Bullet("  ", "item"));
        assert_eq!(line("-1"), Line::Plain("-1"));
        assert!(has_markup("*   `a`"));
        assert!(!has_markup("pong"));
    }
}
