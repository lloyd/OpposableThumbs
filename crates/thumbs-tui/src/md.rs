//! Markdown as rows of styled text, wrapped to the terminal: headings,
//! emphasis, code, links, lists, quotes, rules and tables.  A single
//! newline is a line break, as models mean it.  A link keeps its address
//! so the scrollback can make it clickable.

use pulldown_cmark::{Alignment, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use unicode_width::UnicodeWidthStr;

/// Copper, for code (README rule 33).
const CODE: Color = Color::Rgb(0xF2, 0x8B, 0x54);
const CODE_BLOCK: Color = Color::Rgb(0xC8, 0xD3, 0xC5);
const LINK: Color = Color::Rgb(0x7F, 0xB4, 0xF0);
const DIM: Color = Color::DarkGray;

/// A run of text in one style, and the address it links to.
#[derive(Clone, Debug, PartialEq)]
pub struct Seg {
    pub text: String,
    pub style: Style,
    pub link: Option<String>,
}

impl Seg {
    pub fn new(text: impl Into<String>, style: Style) -> Seg {
        Seg {
            text: text.into(),
            style,
            link: None,
        }
    }

    pub fn width(&self) -> usize {
        self.text.width()
    }
}

/// One line on screen.
pub type Row = Vec<Seg>;

pub fn row_width(r: &[Seg]) -> usize {
    r.iter().map(Seg::width).sum()
}

/// `segs` cut into rows of at most `width` at spaces, a word longer than a
/// row cut where it must.  Rows after the first start with `hang`.
pub fn wrap(segs: &[Seg], width: usize, hang: &[Seg]) -> Vec<Row> {
    let width = width.max(1);
    let hang_w = row_width(hang).min(width.saturating_sub(1));
    let mut rows: Vec<Row> = vec![Vec::new()];
    let mut used = 0;
    let mut room = width;
    for seg in segs {
        for word in seg.text.split_inclusive(' ') {
            let mut word = word.to_string();
            let w = word.width();
            if used > 0 && used + w.min(room) > room && used + word.trim_end().width() > room {
                rows.push(hang.to_vec());
                used = hang_w;
                room = width;
                word = word.trim_start().to_string();
            }
            // A word too long for a row of its own is cut at the edge.
            while used + word.width() > room && word.trim_end().width() > room.saturating_sub(used)
            {
                let mut head = String::new();
                let mut hw = 0;
                for c in word.chars() {
                    let cw = UnicodeWidthStr::width(c.encode_utf8(&mut [0; 4]) as &str);
                    if used + hw + cw > room {
                        break;
                    }
                    head.push(c);
                    hw += cw;
                }
                if head.is_empty() && used == hang_w {
                    // Not even one character fits; take it anyway.
                    head = word.chars().next().map(String::from).unwrap_or_default();
                }
                word = word[head.len()..].to_string();
                push(&mut rows, seg, head);
                rows.push(hang.to_vec());
                used = hang_w;
                room = width;
            }
            used += word.width();
            push(&mut rows, seg, word);
        }
    }
    for r in &mut rows {
        if let Some(last) = r.last_mut() {
            let t = last.text.trim_end().to_string();
            last.text = t;
        }
        r.retain(|s| !s.text.is_empty());
    }
    rows
}

fn push(rows: &mut [Row], seg: &Seg, text: String) {
    if text.is_empty() {
        return;
    }
    if let Some(r) = rows.last_mut() {
        match r.last_mut() {
            Some(last) if last.style == seg.style && last.link == seg.link => {
                last.text.push_str(&text)
            }
            _ => r.push(Seg {
                text,
                style: seg.style,
                link: seg.link.clone(),
            }),
        }
    }
}

/// Where a streaming message can be cut so what's before the cut renders
/// the same whatever comes after: the last blank line outside a code fence.
/// Zero when there's none.
pub fn settled(text: &str) -> usize {
    let mut open = false;
    let mut cut = 0;
    let mut at = 0;
    let mut prev_blank = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            open = !open;
        }
        let blank = trimmed.is_empty() && line.ends_with('\n');
        if blank && !open && !prev_blank && at > 0 {
            cut = at;
        }
        prev_blank = blank;
        at += line.len();
    }
    // The cut goes after the blank line, so the next part starts on text.
    if cut == 0 {
        return 0;
    }
    let rest = &text[cut..];
    cut + rest.len() - rest.trim_start_matches(['\n', ' ', '\t']).len()
}

/// A list or quote the text is inside, and what it puts before each row.
enum Frame {
    Quote,
    List(Option<u64>),
    Item {
        first: Vec<Seg>,
        rest: Vec<Seg>,
        used: bool,
    },
}

struct Table {
    align: Vec<Alignment>,
    rows: Vec<Vec<Vec<Seg>>>,
    head: usize,
}

struct Render {
    width: usize,
    out: Vec<Row>,
    frames: Vec<Frame>,
    /// The inline text of the block being read.
    line: Vec<Seg>,
    styles: Vec<Style>,
    links: Vec<String>,
    code: Option<String>,
    table: Option<Table>,
    /// A blank row goes before the next block.
    gap: bool,
}

pub fn render(text: &str, width: usize) -> Vec<Row> {
    let mut r = Render {
        width: width.max(10),
        out: Vec::new(),
        frames: Vec::new(),
        line: Vec::new(),
        styles: vec![Style::new()],
        links: Vec::new(),
        code: None,
        table: None,
        gap: false,
    };
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for ev in Parser::new_ext(text, opts) {
        r.event(ev);
    }
    r.flush_line();
    r.out
}

impl Render {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_default()
    }

    fn with(&mut self, f: impl FnOnce(Style) -> Style) {
        let s = f(self.style());
        self.styles.push(s);
    }

    fn text(&mut self, t: &str, style: Style) {
        if let Some(code) = &mut self.code {
            code.push_str(t);
            return;
        }
        let link = self.links.last().cloned();
        let cell = Seg {
            text: t.to_string(),
            style,
            link,
        };
        match &mut self.table {
            Some(tb) => {
                if let Some(c) = tb.rows.last_mut().and_then(|r| r.last_mut()) {
                    c.push(cell);
                }
            }
            None => self.line.push(cell),
        }
    }

    fn in_list(&self) -> bool {
        self.frames.iter().any(|f| matches!(f, Frame::Item { .. }))
    }

    /// A blank row before a block, unless it's the first or sits tight in a list.
    fn open_block(&mut self) {
        self.flush_line();
        if self.gap && !self.out.is_empty() {
            let p = self.prefix(false);
            self.out.push(p);
        }
        self.gap = false;
    }

    /// What goes before a row: quote bars and list markers or their indent.
    fn prefix(&mut self, take: bool) -> Vec<Seg> {
        let mut p = Vec::new();
        for f in &mut self.frames {
            match f {
                Frame::Quote => p.push(Seg::new("│ ", Style::new().fg(DIM))),
                Frame::List(_) => {}
                Frame::Item { first, rest, used } => {
                    if *used {
                        p.extend(rest.iter().cloned());
                    } else {
                        p.extend(first.iter().cloned());
                        if take {
                            *used = true;
                        }
                    }
                }
            }
        }
        p
    }

    /// The inline text read so far, wrapped into rows under its prefix.
    fn flush_line(&mut self) {
        if self.line.is_empty() {
            return;
        }
        let segs = std::mem::take(&mut self.line);
        let first = self.prefix(true);
        let rest = self.prefix(false);
        let w = self.width.saturating_sub(row_width(&first)).max(4);
        for (i, mut row) in wrap(&segs, w, &[]).into_iter().enumerate() {
            let mut p = if i == 0 { first.clone() } else { rest.clone() };
            p.append(&mut row);
            self.out.push(p);
        }
    }

    fn event(&mut self, ev: Event<'_>) {
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => {
                let s = self.style();
                self.text(&t, s);
            }
            Event::Code(t) => {
                let s = self.style().fg(CODE);
                self.text(&t, s);
            }
            Event::SoftBreak | Event::HardBreak => {
                if self.code.is_some() {
                    self.text("\n", Style::new());
                } else if let Some(tb) = &mut self.table {
                    if let Some(c) = tb.rows.last_mut().and_then(|r| r.last_mut()) {
                        c.push(Seg::new(" ", Style::new()));
                    }
                } else {
                    self.flush_line();
                }
            }
            Event::Rule => {
                self.open_block();
                let p = self.prefix(true);
                let w = self.width.saturating_sub(row_width(&p));
                let mut row = p;
                row.push(Seg::new("─".repeat(w), Style::new().fg(DIM)));
                self.out.push(row);
                self.gap = true;
            }
            Event::TaskListMarker(done) => {
                let mark = if done { "☑ " } else { "☐ " };
                let s = self.style();
                self.text(mark, s);
            }
            Event::Html(h) | Event::InlineHtml(h) => {
                let t = h.trim();
                if t.eq_ignore_ascii_case("<br>")
                    || t.eq_ignore_ascii_case("<br/>")
                    || t.eq_ignore_ascii_case("<br />")
                {
                    self.flush_line();
                } else {
                    let s = self.style().fg(DIM);
                    self.text(&h, s);
                }
            }
            Event::FootnoteReference(f) => {
                let s = self.style().fg(DIM);
                self.text(&format!("[{f}]"), s);
            }
            Event::InlineMath(m) | Event::DisplayMath(m) => {
                let s = self.style().fg(CODE);
                self.text(&m, s);
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                if !self.in_list() || self.line.is_empty() {
                    self.open_block();
                }
            }
            Tag::Heading { level, .. } => {
                self.open_block();
                self.with(|s| match level {
                    HeadingLevel::H1 => s.add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                    HeadingLevel::H2 => s.add_modifier(Modifier::BOLD),
                    _ => s.add_modifier(Modifier::BOLD | Modifier::ITALIC),
                });
            }
            Tag::BlockQuote(_) => {
                self.open_block();
                self.frames.push(Frame::Quote);
                self.with(|s| s.add_modifier(Modifier::ITALIC));
            }
            Tag::CodeBlock(_) => {
                self.open_block();
                self.code = Some(String::new());
            }
            Tag::List(start) => {
                if self.in_list() {
                    self.flush_line();
                } else {
                    self.open_block();
                }
                self.frames.push(Frame::List(start));
            }
            Tag::Item => {
                self.flush_line();
                let depth = self
                    .frames
                    .iter()
                    .filter(|f| matches!(f, Frame::List(_)))
                    .count();
                let marker = match self.frames.iter_mut().rev().find_map(|f| match f {
                    Frame::List(n) => Some(n),
                    _ => None,
                }) {
                    Some(Some(n)) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        m
                    }
                    _ => match depth {
                        0 | 1 => "• ".to_string(),
                        2 => "◦ ".to_string(),
                        _ => "▪ ".to_string(),
                    },
                };
                let w = marker.width();
                self.frames.push(Frame::Item {
                    first: vec![Seg::new(marker, Style::new().fg(DIM))],
                    rest: vec![Seg::new(" ".repeat(w), Style::new())],
                    used: false,
                });
            }
            Tag::Table(align) => {
                self.open_block();
                self.table = Some(Table {
                    align,
                    rows: Vec::new(),
                    head: 0,
                });
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(tb) = &mut self.table {
                    tb.rows.push(Vec::new());
                }
            }
            Tag::TableCell => {
                if let Some(tb) = &mut self.table
                    && let Some(r) = tb.rows.last_mut()
                {
                    r.push(Vec::new());
                }
            }
            Tag::Emphasis => self.with(|s| s.add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.with(|s| s.add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self.with(|s| s.add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                self.links.push(dest_url.to_string());
                self.with(|s| s.fg(LINK).add_modifier(Modifier::UNDERLINED));
            }
            Tag::Image { .. } => {
                let s = self.style().fg(DIM);
                self.text("[image: ", s);
                self.with(|s| s.fg(DIM));
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush_line();
                self.gap = true;
            }
            TagEnd::Heading(_) => {
                self.flush_line();
                self.styles.pop();
                self.gap = true;
            }
            TagEnd::BlockQuote(_) => {
                self.flush_line();
                self.frames.pop();
                self.styles.pop();
                self.gap = true;
            }
            TagEnd::CodeBlock => {
                let code = self.code.take().unwrap_or_default();
                let style = Style::new().fg(CODE_BLOCK);
                for l in code.trim_end_matches('\n').split('\n') {
                    let first = self.prefix(true);
                    let w = self.width.saturating_sub(row_width(&first) + 2).max(4);
                    let seg = Seg::new(l.replace('\t', "    "), style);
                    for (i, row) in wrap_hard(&seg, w).into_iter().enumerate() {
                        let mut p = if i == 0 {
                            first.clone()
                        } else {
                            self.prefix(false)
                        };
                        p.push(Seg::new("  ", Style::new()));
                        p.extend(row);
                        p.retain(|s| !s.text.is_empty());
                        self.out.push(p);
                    }
                }
                self.gap = true;
            }
            TagEnd::List(_) => {
                self.flush_line();
                self.frames.pop();
                if !self.in_list() {
                    self.gap = true;
                }
            }
            TagEnd::Item => {
                self.flush_line();
                self.frames.pop();
                self.gap = false;
            }
            TagEnd::Table => {
                if let Some(tb) = self.table.take() {
                    let p = self.prefix(true);
                    let w = self.width.saturating_sub(row_width(&p));
                    for row in table(&tb, w) {
                        let mut r = p.clone();
                        r.extend(row);
                        self.out.push(r);
                    }
                }
                self.gap = true;
            }
            TagEnd::TableHead => {
                if let Some(tb) = &mut self.table {
                    tb.head = tb.rows.len();
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link => {
                self.links.pop();
                self.styles.pop();
            }
            TagEnd::Image => {
                self.styles.pop();
                let s = self.style().fg(DIM);
                self.text("]", s);
            }
            _ => {}
        }
    }
}

/// Code is cut at the edge, not at spaces, so its indentation holds.
fn wrap_hard(seg: &Seg, width: usize) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut cur = String::new();
    let mut w = 0;
    for c in seg.text.chars() {
        let cw = UnicodeWidthStr::width(c.encode_utf8(&mut [0; 4]) as &str);
        if w + cw > width && !cur.is_empty() {
            rows.push(vec![Seg::new(std::mem::take(&mut cur), seg.style)]);
            w = 0;
        }
        cur.push(c);
        w += cw;
    }
    rows.push(vec![Seg::new(cur, seg.style)]);
    rows
}

/// A table in box lines, each column as wide as its widest cell, or
/// narrower with its cells wrapped when the whole is wider than `width`.
fn table(tb: &Table, width: usize) -> Vec<Row> {
    let cols = tb.rows.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 {
        return Vec::new();
    }
    let natural: Vec<usize> = (0..cols)
        .map(|c| {
            tb.rows
                .iter()
                .filter_map(|r| r.get(c))
                .map(|cell| row_width(cell))
                .max()
                .unwrap_or(0)
                .max(1)
        })
        .collect();
    // Borders and a space either side of each cell.
    let room = width.saturating_sub(cols * 3 + 1).max(cols * 3);
    let widths = fit(&natural, room);
    let border = Style::new().fg(DIM);
    let line = |l: &str, m: &str, r: &str| -> Row {
        let mut s = String::from(l);
        for (i, w) in widths.iter().enumerate() {
            s.push_str(&"─".repeat(w + 2));
            s.push_str(if i + 1 == cols { r } else { m });
        }
        vec![Seg::new(s, border)]
    };
    let mut out = vec![line("┌", "┬", "┐")];
    for (ri, r) in tb.rows.iter().enumerate() {
        if ri == tb.head && ri > 0 {
            out.push(line("├", "┼", "┤"));
        }
        let head = ri < tb.head;
        let cells: Vec<Vec<Row>> = (0..cols)
            .map(|c| {
                let mut segs = r.get(c).cloned().unwrap_or_default();
                if head {
                    for s in &mut segs {
                        s.style = s.style.add_modifier(Modifier::BOLD);
                    }
                }
                wrap(&segs, widths[c], &[])
            })
            .collect();
        let height = cells.iter().map(Vec::len).max().unwrap_or(1).max(1);
        for li in 0..height {
            let mut row = vec![Seg::new("│", border)];
            for (c, cell) in cells.iter().enumerate() {
                let content = cell.get(li).cloned().unwrap_or_default();
                let gap = widths[c].saturating_sub(row_width(&content));
                let (l, rt) = match tb.align.get(c) {
                    Some(Alignment::Right) => (gap, 0),
                    Some(Alignment::Center) => (gap / 2, gap - gap / 2),
                    _ => (0, gap),
                };
                row.push(Seg::new(" ".repeat(l + 1), Style::new()));
                row.extend(content);
                row.push(Seg::new(" ".repeat(rt + 1), Style::new()));
                row.push(Seg::new("│", border));
            }
            out.push(row);
        }
    }
    out.push(line("└", "┴", "┘"));
    out
}

/// Column widths that fit `room`: every column gets its natural width when
/// they all fit, and otherwise the narrow ones keep theirs and the rest
/// share what's left.
fn fit(natural: &[usize], room: usize) -> Vec<usize> {
    if natural.iter().sum::<usize>() <= room {
        return natural.to_vec();
    }
    let mut widths = vec![0; natural.len()];
    let mut order: Vec<usize> = (0..natural.len()).collect();
    order.sort_by_key(|&i| natural[i]);
    let mut left = room;
    for (k, &i) in order.iter().enumerate() {
        let share = left / (natural.len() - k);
        widths[i] = natural[i].min(share).max(3);
        left = left.saturating_sub(widths[i]);
    }
    widths
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(rows: &[Row]) -> String {
        rows.iter()
            .map(|r| r.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn prose_wraps_at_the_width_and_lists_hang() {
        let rows = render("one two three four five six", 12);
        assert_eq!(text(&rows), "one two\nthree four\nfive six");
        let rows = render("- alpha beta gamma delta\n- two", 14);
        assert_eq!(text(&rows), "• alpha beta\n  gamma delta\n• two");
        let rows = render("1. first\n2. second\n   - inner", 40);
        assert_eq!(text(&rows), "1. first\n2. second\n   ◦ inner");
    }

    #[test]
    fn marks_are_styled_not_shown() {
        let rows = render("a **bold** and *it* and `code` and ~~gone~~", 80);
        assert_eq!(text(&rows), "a bold and it and code and gone");
        let bold = rows[0].iter().find(|s| s.text == "bold").unwrap();
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        let it = rows[0].iter().find(|s| s.text == "it").unwrap();
        assert!(it.style.add_modifier.contains(Modifier::ITALIC));
        let code = rows[0].iter().find(|s| s.text == "code").unwrap();
        assert_eq!(code.style.fg, Some(CODE));
    }

    #[test]
    fn links_keep_their_address() {
        let rows = render("see [the docs](https://example.com/d) now", 80);
        assert_eq!(text(&rows), "see the docs now");
        let link = rows[0].iter().find(|s| s.text == "the docs").unwrap();
        assert_eq!(link.link.as_deref(), Some("https://example.com/d"));
        let rows = render("<https://example.com>", 80);
        assert_eq!(rows[0][0].link.as_deref(), Some("https://example.com"));
    }

    #[test]
    fn a_newline_breaks_the_line_and_blocks_get_a_blank_between() {
        let rows = render("# Title\nline one\nline two\n\n---\n\n> quoted", 20);
        assert_eq!(
            text(&rows),
            "Title\n\nline one\nline two\n\n────────────────────\n\n│ quoted"
        );
    }

    #[test]
    fn code_keeps_its_lines() {
        let rows = render("```rust\nfn main() {\n    go();\n}\n```", 40);
        assert_eq!(text(&rows), "  fn main() {\n      go();\n  }");
    }

    #[test]
    fn tables_line_up_and_wrap_to_fit() {
        let src = "| Name | Notes |\n|:--|--:|\n| a | one |\n| bb | two three |";
        let rows = render(src, 80);
        assert_eq!(
            text(&rows),
            "┌──────┬───────────┐\n\
             │ Name │     Notes │\n\
             ├──────┼───────────┤\n\
             │ a    │       one │\n\
             │ bb   │ two three │\n\
             └──────┴───────────┘"
        );
        let rows = render(src, 16);
        assert!(rows.iter().all(|r| row_width(r) <= 16), "{}", text(&rows));
        assert!(
            text(&rows).contains("   two │") && text(&rows).contains(" three │"),
            "{}",
            text(&rows)
        );
    }

    #[test]
    fn a_stream_settles_at_a_blank_line_outside_code() {
        assert_eq!(settled("one\n\ntwo"), 5);
        assert_eq!(settled("one\ntwo"), 0);
        assert_eq!(settled("```\na\n\nb"), 0);
        assert_eq!(settled("```\na\n\nb\n```\n\nc"), 14);
        assert_eq!(settled("a\n\n\n\nb"), 5);
    }
}
