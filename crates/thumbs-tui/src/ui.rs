//! Draws an [`App`] the way Claude Code draws a session: finished entries go
//! into the terminal's own scrollback, and only the live part (the paragraph
//! still streaming, the tools still running, the working line, the prompt
//! and its hints) redraws under them.  A run of tool calls folds into one
//! line once it's over.  Reads state and never changes it.

use std::ops::Range;

use crate::app::{App, Conn, Entry, ToolOutcome, args_summary, compact, one_line};
use crate::md::{self, Row, Seg};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use thumbs_proto::SessionState;

/// Copper, making and the primary action (README rule 33).
pub const COPPER: Color = Color::Rgb(0xF2, 0x8B, 0x54);
/// Sage, ready.
pub const SAGE: Color = Color::Rgb(0xA7, 0xC6, 0xA0);
const DIM: Color = Color::DarkGray;
const ERROR: Color = Color::Rgb(0xE0, 0x6C, 0x5F);
const CREAM: Color = Color::Rgb(0xF4, 0xF1, 0xE9);
const INK: Color = Color::Rgb(0x20, 0x27, 0x22);
/// Lines of a tool's output shown before Ctrl+O.
const PREVIEW_LINES: usize = 3;
/// The most of the unfinished part the live area shows.
const LIVE_MAX: u16 = 14;
/// Menu rows shown at once.
const MENU_ROWS: usize = 8;

fn dim() -> Style {
    Style::new().fg(DIM)
}

fn seg(text: impl Into<String>, style: Style) -> Seg {
    Seg::new(text, style)
}

std::thread_local! {
    /// The terminal's width, for wrapping.
    static WIDTH: std::cell::Cell<u16> = const { std::cell::Cell::new(80) };
}

/// Sets the width text wraps at.
pub fn set_width(w: u16) {
    WIDTH.with(|c| c.set(w));
}

fn width() -> usize {
    WIDTH.with(|w| w.get()) as usize
}

/// What's drawn, item by item: an entry, or a run of tool calls side by
/// side, which draw as one.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    One(usize),
    Tools(Range<usize>),
}

/// The items of `entries[from..to]`.
pub fn items(app: &App, from: usize, to: usize) -> Vec<Item> {
    let mut out = Vec::new();
    let mut i = from;
    while i < to {
        if matches!(app.entries[i], Entry::Tool { .. }) {
            let start = i;
            while i < to && matches!(app.entries[i], Entry::Tool { .. }) {
                i += 1;
            }
            out.push(Item::Tools(start..i));
        } else {
            out.push(Item::One(i));
            i += 1;
        }
    }
    out
}

/// Whether a run of tools is over: something came after it, or the turn ended.
fn closed(app: &App, r: &Range<usize>) -> bool {
    let all_back = app.entries[r.clone()].iter().all(|e| {
        matches!(
            e,
            Entry::Tool {
                outcome: Some(_),
                ..
            }
        )
    });
    all_back && (r.end < app.entries.len() || app.state != SessionState::Working)
}

/// How far the scrollback can take: the entries up to the first that can
/// still change, and how much of that one's text, when it's a message
/// streaming, has settled into paragraphs that won't.
pub fn flushable(app: &App) -> (usize, usize) {
    let mut end = app.printed;
    for item in items(app, app.printed, app.entries.len()) {
        match item {
            Item::One(i) if app.entries[i].done() => end = i + 1,
            Item::Tools(r) if closed(app, &r) => end = r.end,
            _ => break,
        }
    }
    let text = match app.entries.get(end) {
        Some(Entry::Assistant {
            text,
            streaming: true,
        }) => {
            let from = if end == app.printed {
                app.printed_text
            } else {
                0
            };
            let from = floor(text, from);
            let cut = from + md::settled(&text[from..]);
            if cut > from { cut } else { from }
        }
        _ => 0,
    };
    let text = if end == app.printed {
        text.max(app.printed_text)
    } else {
        text
    };
    (end, text)
}

/// `i` moved back to a character boundary of `s`, and no further than its end.
fn floor(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// The rows from entry `from`, `from_text` bytes into it, to entry `to`
/// and `to_text` bytes into that one.  `live` draws runs of tools still
/// going with the newest open.
fn rows(
    app: &App,
    from: usize,
    from_text: usize,
    to: usize,
    to_text: usize,
    live: bool,
) -> Vec<Row> {
    let mut out: Vec<Row> = Vec::new();
    // A blank row between items, and before the first unless it opens the session.
    let gap = |out: &mut Vec<Row>, first_ever: bool| {
        if !out.is_empty() || !first_ever {
            out.push(Vec::new());
        }
    };
    for item in items(app, from, to) {
        let continues = from_text > 0 && item == Item::One(from);
        let first_ever =
            !continues && matches!(item, Item::One(0) | Item::Tools(Range { start: 0, .. }));
        let body = match &item {
            Item::One(i) if *i == from && from_text > 0 => match &app.entries[*i] {
                Entry::Assistant { text, .. } => {
                    let rest = &text[floor(text, from_text)..];
                    if rest.trim().is_empty() {
                        continue;
                    }
                    continued(rest)
                }
                e => entry_rows(e, app.expanded),
            },
            Item::One(i) => entry_rows(&app.entries[*i], app.expanded),
            Item::Tools(r) => group_rows(app, r, live && !closed(app, r)),
        };
        gap(&mut out, first_ever);
        out.extend(body);
    }
    if to_text > 0
        && let Some(Entry::Assistant { text, .. }) = app.entries.get(to)
    {
        let start = if to == from {
            floor(text, from_text)
        } else {
            0
        };
        let end = floor(text, to_text);
        if end > start && !text[start..end].trim().is_empty() {
            gap(&mut out, to == 0 && start == 0);
            out.extend(if start == 0 {
                hang(
                    "⏺ ",
                    Style::new(),
                    md::render(&text[..end], width().saturating_sub(2)),
                )
            } else {
                continued(&text[start..end])
            });
        }
    }
    out
}

/// More of a message whose first paragraphs are in the scrollback already.
fn continued(text: &str) -> Vec<Row> {
    md::render(text, width().saturating_sub(2))
        .into_iter()
        .map(|mut r| {
            r.insert(0, seg("  ", Style::new()));
            r
        })
        .collect()
}

/// An entry's rows.  A tool alone draws as its run of one would.
pub fn entry_rows(e: &Entry, expanded: bool) -> Vec<Row> {
    match e {
        Entry::Welcome { cwd } => welcome(cwd),
        Entry::User { from, text, tag } => {
            let mut rows = Vec::new();
            for (i, l) in text.lines().enumerate() {
                let mut segs = Vec::new();
                if i == 0
                    && let Some(f) = from
                {
                    segs.push(seg(format!("[{f}] "), dim()));
                }
                segs.push(seg(l, dim()));
                if i == 0 {
                    rows.extend(hang("> ", dim(), wrapped(&segs)));
                } else {
                    rows.extend(wrapped(&segs).into_iter().map(|mut r| {
                        r.insert(0, seg("  ", Style::new()));
                        r
                    }));
                }
            }
            if let (Some(t), Some(last)) = (tag, rows.last_mut()) {
                last.push(seg(format!(" ({t})"), dim()));
            }
            rows
        }
        Entry::Assistant { text, .. } => hang(
            "⏺ ",
            Style::new(),
            md::render(text, width().saturating_sub(2)),
        ),
        Entry::Tool { .. } => tool_rows(e, expanded),
        Entry::Inbox { from, text, urgent } => hang(
            "✉ ",
            Style::new().fg(COPPER),
            wrapped(&[seg(
                format!("{from}{}: {text}", if *urgent { " (urgent)" } else { "" }),
                Style::new(),
            )]),
        ),
        Entry::Ask { text } => hang(
            "? ",
            Style::new().fg(COPPER),
            md::render(text, width().saturating_sub(2)),
        ),
        Entry::Info { lines } => lines
            .iter()
            .enumerate()
            .flat_map(|(i, l)| {
                let lead = if i == 0 { "  ⎿  " } else { "     " };
                lead_rows(lead, wrapped_at(&[seg(l, Style::new())], 5))
            })
            .collect(),
        Entry::Note { text, error: true } => hang(
            "⏺ ",
            Style::new().fg(ERROR),
            wrapped(&[seg(text, Style::new().fg(ERROR))]),
        ),
        Entry::Note { text, .. } => lead_rows("  ⎿  ", wrapped_at(&[seg(text, dim())], 5)),
    }
}

/// `lead` before the first row and spaces as wide before the rest.
fn lead_rows(lead: &str, rows: Vec<Row>) -> Vec<Row> {
    let pad = " ".repeat(lead.chars().count());
    rows.into_iter()
        .enumerate()
        .map(|(i, mut r)| {
            let l = if i == 0 {
                lead.to_string()
            } else {
                pad.clone()
            };
            r.insert(0, seg(l, dim()));
            r
        })
        .collect()
}

/// Text wrapped to fit beside a two-column marker.
fn wrapped(segs: &[Seg]) -> Vec<Row> {
    wrapped_at(segs, 2)
}

fn wrapped_at(segs: &[Seg], lead: usize) -> Vec<Row> {
    md::wrap(segs, width().saturating_sub(lead).max(10), &[])
}

/// The marker on the first row and the rest hung under it.
fn hang(mark: &'static str, style: Style, rows: Vec<Row>) -> Vec<Row> {
    let mut out: Vec<Row> = rows
        .into_iter()
        .enumerate()
        .map(|(i, mut r)| {
            let lead = if i == 0 {
                seg(mark, style)
            } else {
                seg("  ", Style::new())
            };
            r.insert(0, lead);
            r
        })
        .collect();
    if out.is_empty() {
        out.push(vec![seg(mark, style)]);
    }
    out
}

/// `bash` as `Bash`, the way Claude Code titles its tools.
fn title(tool: &str) -> String {
    let mut c = tool.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// The tool a call shows as, and what it was asked: the tool `tool_call`
/// called, not `tool_call`.
fn shown(tool: &str, args: &str) -> (String, String) {
    if tool == "tool_call" {
        let v: Option<serde_json::Value> = serde_json::from_str(args).ok();
        let name = v
            .as_ref()
            .and_then(|v| v.get("name"))
            .and_then(|n| n.as_str())
            .map(String::from)
            .or_else(|| {
                let at = args.find("\"name\"")?;
                let rest = &args[at + 6..];
                let open = rest.find('"')?;
                let body = &rest[open + 1..];
                Some(body[..body.find('"')?].to_string())
            });
        if let Some(name) = name {
            let input = v
                .as_ref()
                .and_then(|v| v.get("input"))
                .map(|i| i.to_string())
                .unwrap_or_default();
            return (name, args_summary(&input));
        }
    }
    (tool.to_string(), args_summary(args))
}

/// A tool call: its name and arguments, then its output, cut short.
fn tool_rows(e: &Entry, expanded: bool) -> Vec<Row> {
    let Entry::Tool {
        tool,
        args,
        outcome,
        ..
    } = e
    else {
        return Vec::new();
    };
    let color = match outcome {
        None => DIM,
        Some(o) if o.ok => SAGE,
        Some(_) => ERROR,
    };
    let (name, what) = shown(tool, args);
    let head = vec![
        seg(title(&name), Style::new().add_modifier(Modifier::BOLD)),
        seg(
            if what.is_empty() {
                String::new()
            } else {
                format!("({what})")
            },
            Style::new(),
        ),
    ];
    let mut rows = hang("⏺ ", Style::new().fg(color), wrapped(&head));
    let body: Vec<String> = match outcome {
        None => vec!["Running…".into()],
        Some(o) if o.preview.trim().is_empty() => {
            vec![if o.ok { "(no output)" } else { "Error" }.into()]
        }
        Some(o) => o.preview.lines().map(String::from).collect(),
    };
    let failed = outcome.as_ref().is_some_and(|o| !o.ok);
    let style = if failed {
        Style::new().fg(ERROR)
    } else {
        dim()
    };
    let shown_lines = if expanded { body.len() } else { PREVIEW_LINES };
    let mut out_rows = Vec::new();
    for l in body.iter().take(shown_lines) {
        let cut = if expanded {
            l.clone()
        } else {
            one_line(l, width().saturating_sub(6).max(10))
        };
        out_rows.extend(wrapped_at(&[seg(cut, style)], 5));
    }
    if body.len() > shown_lines {
        out_rows.push(vec![seg(
            format!("… +{} lines (ctrl+o to expand)", body.len() - shown_lines),
            dim(),
        )]);
    }
    rows.extend(lead_rows("  ⎿  ", out_rows));
    rows
}

/// A run of tool calls.  Over, it's one line saying what it did; still
/// going, it says what's done and shows the newest call open, so you can
/// see the work.  Ctrl+O shows every call.
fn group_rows(app: &App, r: &Range<usize>, live: bool) -> Vec<Row> {
    let tools = &app.entries[r.clone()];
    if tools.len() == 1 || app.expanded {
        let mut out = Vec::new();
        for (i, e) in tools.iter().enumerate() {
            if i > 0 {
                out.push(Vec::new());
            }
            out.extend(tool_rows(e, app.expanded));
        }
        return out;
    }
    if !live {
        return vec![summary_row(tools, false)];
    }
    let (done, newest) = tools.split_at(tools.len() - 1);
    let mut out = vec![summary_row(done, true), Vec::new()];
    out.extend(tool_rows(&newest[0], false));
    out
}

/// What a run of tools did, Claude Code's way: "Read 2 files, ran 3 shell
/// commands · 12k tokens · 4.2s".
fn summary_row(tools: &[Entry], going: bool) -> Row {
    let mut counts: Vec<(&'static str, &'static str, usize)> = Vec::new();
    let mut add =
        |one: &'static str, many: &'static str| match counts.iter_mut().find(|c| c.0 == one) {
            Some(c) => c.2 += 1,
            None => counts.push((one, many, 1)),
        };
    let (mut failed, mut tokens, mut start, mut end) = (0, 0, u64::MAX, 0);
    for e in tools {
        let Entry::Tool {
            tool,
            args,
            outcome,
            started,
            tokens: t,
            ..
        } = e
        else {
            continue;
        };
        let (name, _) = shown(tool, args);
        match name.as_str() {
            "read" => add("read 1 file", "read {} files"),
            "edit" | "write" => add("edited 1 file", "edited {} files"),
            "bash" => add("ran 1 shell command", "ran {} shell commands"),
            "grep" | "find" => add("searched for 1 pattern", "searched for {} patterns"),
            "ls" => add("listed 1 directory", "listed {} directories"),
            "tool_search" => add("ran 1 tool search", "ran {} tool searches"),
            "agent_spawn" => add("started 1 agent", "started {} agents"),
            "code_run" | "run" => add("ran 1 script", "ran {} scripts"),
            _ => add("used 1 tool", "used {} tools"),
        }
        if let Some(ToolOutcome { ok, ended, .. }) = outcome {
            failed += usize::from(!ok);
            end = end.max(*ended);
        }
        tokens += t;
        if *started > 0 {
            start = start.min(*started);
        }
    }
    let mut said = counts
        .iter()
        .map(|(one, many, n)| {
            if *n == 1 {
                one.to_string()
            } else {
                many.replace("{}", &n.to_string())
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(f) = said.get(..1) {
        said = f.to_uppercase() + &said[1..];
    }
    let color = if failed > 0 { ERROR } else { SAGE };
    let mut row = vec![
        seg("⏺ ", Style::new().fg(if going { DIM } else { color })),
        seg(said, if going { dim() } else { Style::new() }),
    ];
    if failed > 0 {
        row.push(seg(format!(", {failed} failed"), Style::new().fg(ERROR)));
    }
    let mut tail = Vec::new();
    if tokens > 0 {
        tail.push(format!("{} tokens", compact(tokens)));
    }
    if start != u64::MAX && end > start {
        tail.push(format!("{:.1}s", (end - start) as f64 / 1000.0));
    }
    if going {
        row.push(seg("…", dim()));
    } else if !tail.is_empty() {
        row.push(seg(format!(" · {}", tail.join(" · ")), dim()));
    }
    row
}

/// The ape with the wrench, from the app's icon, two pixels a cell with
/// half blocks: `C` cream, `K` ink, `O` copper, `.` nothing.
const APE: [&str; 22] = [
    ".CCCCCCCCKKKKKCCCCCCOCC.",
    "CCCCCCCCKKKKKKKKCCCOOCCO",
    "CCCCCCCCKKKKKCCCKCCOOCCO",
    "CCCCCCCCKKKKCCKCKCCOOCOO",
    "CCCCCCKKKCKKCCCCCKCOOOOO",
    "CCCCCKKKKKKKKKCCCCKCOOOO",
    "CCCCCKKKKKKKKKCKKCKCOOCC",
    "CCCCKKKKKKKKKKCCCCKOOOCC",
    "CCCKKKKKKKKKKKKKKKCOOOCC",
    "CCCKKKKKKKKKKKKKCCKOOOCC",
    "CCKKKKKKKKKKKKKKCKCCCKCC",
    "CCKKKKKKKKKKKKKKKKKOOKKC",
    "CKKKKKKKKKKKKKKKKKKOKKKC",
    "CKKKKKKKKKKKKKKKKKOOKKKC",
    "CKKKKKKKKKKKKKKKKKOOKKCC",
    "CKKKKKKKKKKKKKKKKOOOKKCC",
    "KKKKKKKKKKCKKKKKKOOOCCCC",
    "KKKKKKKKKKKCKKKKKOOOCCCC",
    "CKKKKKKKKKKKCKKKKOOOKKCC",
    "CKKKKKKKKKKKCKKKOOOKKKCC",
    "CKKKKKKKKKKKKCKKOOOKKKKC",
    ".CKKKKKKKKKKKCKKOOKKKKK.",
];

/// The ape as rows of cells, each the pixel above as its color and the one
/// below as its background.
fn ape() -> Vec<Row> {
    let color = |c: u8| match c {
        b'C' => Some(CREAM),
        b'K' => Some(INK),
        b'O' => Some(COPPER),
        _ => None,
    };
    APE.chunks(2)
        .map(|pair| {
            let (top, bottom) = (pair[0].as_bytes(), pair[1].as_bytes());
            top.iter()
                .zip(bottom)
                .map(|(&t, &b)| match (color(t), color(b)) {
                    (Some(t), Some(b)) if t == b => seg("█", Style::new().fg(t)),
                    (Some(t), Some(b)) => seg("▀", Style::new().fg(t).bg(b)),
                    (Some(t), None) => seg("▀", Style::new().fg(t)),
                    (None, Some(b)) => seg("▄", Style::new().fg(b)),
                    (None, None) => seg(" ", Style::new()),
                })
                .collect()
        })
        .collect()
}

/// The box a session opens with: the ape in its corner and the welcome
/// beside it, or the welcome alone in a narrow terminal.
fn welcome(cwd: &str) -> Vec<Row> {
    let text: Vec<Row> = vec![
        vec![
            seg("Welcome to ", Style::new()),
            seg("thumbs", Style::new().add_modifier(Modifier::BOLD)),
            seg("!", Style::new()),
        ],
        Vec::new(),
        vec![seg("/help for help, /model to pick a model", dim())],
        Vec::new(),
        vec![seg(format!("cwd: {cwd}"), dim())],
    ];
    let art = ape();
    let art_w = APE[0].len();
    let text_w = text.iter().map(|r| md::row_width(r)).max().unwrap_or(0);
    let with_art = width() >= art_w + text_w + 7;
    let body: Vec<Row> = if with_art {
        let top = (art.len() - text.len()) / 2;
        art.into_iter()
            .enumerate()
            .map(|(i, mut r)| {
                r.push(seg("   ", Style::new()));
                if let Some(t) = i.checked_sub(top).and_then(|j| text.get(j)) {
                    r.extend(t.iter().cloned());
                }
                r
            })
            .collect()
    } else {
        let mut t = text;
        t[0].insert(0, seg("✻ ", Style::new().fg(COPPER)));
        t
    };
    let inner = body.iter().map(|r| md::row_width(r)).max().unwrap_or(0) + 2;
    let border = Style::new().fg(COPPER);
    let mut out = vec![vec![seg(format!("╭{}╮", "─".repeat(inner)), border)]];
    for r in body {
        let pad = inner - 1 - md::row_width(&r);
        let mut row = vec![seg("│ ", border)];
        row.extend(r);
        row.push(seg(" ".repeat(pad), Style::new()));
        row.push(seg("│", border));
        out.push(row);
    }
    out.push(vec![seg(format!("╰{}╯", "─".repeat(inner)), border)]);
    out
}

/// A link's place among drawn lines.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub row: u16,
    pub col: u16,
    pub width: u16,
    pub text: String,
    pub url: String,
}

/// Rows as lines no wider than the terminal, and where their links are.
fn lines(rows: Vec<Row>) -> (Vec<Line<'static>>, Vec<Link>) {
    let w = width().max(1);
    let mut out = Vec::new();
    let mut links = Vec::new();
    for r in rows {
        let parts = if md::row_width(&r) > w {
            md::wrap(&r, w, &[])
        } else {
            vec![r]
        };
        for part in parts {
            let mut col = 0;
            for s in &part {
                let sw = s.width();
                if let Some(url) = &s.link
                    && sw > 0
                {
                    links.push(Link {
                        row: out.len() as u16,
                        col: col as u16,
                        width: sw as u16,
                        text: s.text.clone(),
                        url: url.clone(),
                    });
                }
                col += sw;
            }
            out.push(Line::from(
                part.into_iter()
                    .map(|s| Span::styled(s.text, s.style))
                    .collect::<Vec<_>>(),
            ));
        }
    }
    (out, links)
}

/// What the live area shows above the prompt: everything not in the
/// scrollback yet.
fn unprinted(app: &App) -> Vec<Line<'static>> {
    lines(rows(
        app,
        app.printed,
        app.printed_text,
        app.entries.len(),
        0,
        true,
    ))
    .0
}

/// The working line, the prompt box and what goes under it.
fn controls(app: &App, width: u16) -> (Vec<Line<'static>>, Option<(u16, u16)>) {
    let mut lines = Vec::new();
    if app.state == SessionState::Working {
        let secs = app.working_since.map_or(0, |t| t.elapsed().as_secs());
        let mut parts = vec![format!("{secs}s")];
        if app.turn_tokens > 0 {
            parts.push(format!("↓ {} tokens", compact(app.turn_tokens)));
        }
        parts.push("esc to interrupt".into());
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("✻ Working… ", Style::new().fg(COPPER)),
            Span::styled(format!("({})", parts.join(" · ")), dim()),
        ]));
    }
    lines.push(Line::raw(""));
    let inner = width.saturating_sub(4).max(8) as usize;
    let border = if app.secret.is_some() {
        Style::new().fg(COPPER)
    } else {
        dim()
    };
    if let Some(s) = &app.secret {
        lines.push(Line::from(vec![
            Span::styled(s.title.clone(), Style::new().add_modifier(Modifier::BOLD)),
            Span::styled(
                " · the model never sees it, only thumbs does",
                Style::new().fg(COPPER),
            ),
        ]));
        if !s.why.is_empty() {
            lines.push(Line::styled(one_line(&s.why, inner), dim()));
        }
    }
    lines.push(Line::styled(format!("╭{}╮", "─".repeat(inner + 2)), border));
    let (text, cursor) = match &app.secret {
        Some(s) => {
            let stars = "*".repeat(s.value.chars().count());
            let n = stars.len();
            (stars, n)
        }
        None => (app.input.text.clone(), app.input.cursor),
    };
    let (rows, (crow, ccol)) = wrap_input(&text, cursor, inner.saturating_sub(2));
    let top = lines.len() as u16;
    for (i, r) in rows.iter().enumerate() {
        let lead = if i == 0 { "> " } else { "  " };
        let pad = inner.saturating_sub(2 + r.chars().count());
        lines.push(Line::from(vec![
            Span::styled("│ ", border),
            Span::raw(lead),
            Span::raw(r.clone()),
            Span::raw(" ".repeat(pad)),
            Span::styled(" │", border),
        ]));
    }
    lines.push(Line::styled(format!("╰{}╯", "─".repeat(inner + 2)), border));
    // `top` is the first row of text, under the box's top edge.
    let cursor_at = (4 + ccol as u16, top + crow as u16);
    lines.extend(under(app, width));
    (lines, Some(cursor_at))
}

/// What goes under the prompt: a menu, the slash commands that match, or
/// the hints and the model.
fn under(app: &App, width: u16) -> Vec<Line<'static>> {
    if let Some(m) = &app.menu {
        let mut out = vec![Line::from(vec![
            Span::styled(
                format!("  {}", m.title),
                Style::new().add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                if m.filter.is_empty() {
                    "  type to filter".to_string()
                } else {
                    format!("  {}", m.filter)
                },
                if m.filter.is_empty() {
                    dim()
                } else {
                    Style::new().fg(COPPER)
                },
            ),
        ])];
        let shown = m.shown();
        if m.items.is_empty() {
            out.push(Line::styled("  Loading…", dim()));
        } else if shown.is_empty() {
            out.push(Line::styled("  Nothing matches", dim()));
        }
        let start = m.selected.saturating_sub(MENU_ROWS - 1);
        for (i, item) in shown.iter().enumerate().skip(start).take(MENU_ROWS) {
            let chosen = i == m.selected;
            let style = if chosen {
                Style::new().fg(COPPER)
            } else {
                Style::new()
            };
            out.push(Line::from(vec![
                Span::styled(if chosen { "❯ " } else { "  " }, style),
                Span::styled(item.label.clone(), style),
                Span::styled(if item.current { " ✔" } else { "" }, Style::new().fg(SAGE)),
                Span::styled(format!("  {}", item.detail), dim()),
            ]));
        }
        out.push(Line::styled(
            "  ↑↓ to choose · enter to pick · esc to cancel",
            dim(),
        ));
        return out;
    }
    let matches = app.slash_matches();
    if !matches.is_empty() {
        let pick = app.slash.min(matches.len() - 1);
        return matches
            .iter()
            .enumerate()
            .map(|(i, (name, about))| {
                let style = if i == pick {
                    Style::new().fg(COPPER)
                } else {
                    dim()
                };
                Line::from(vec![
                    Span::styled(format!("  {name:<12}"), style),
                    Span::styled(about.to_string(), style),
                ])
            })
            .collect();
    }
    let left = if app.quit_armed.is_some() {
        "  Press Ctrl-C again to exit".to_string()
    } else if app.secret.is_some() {
        "  enter to save · esc to cancel".into()
    } else if app.state == SessionState::Working {
        "  esc to interrupt · enter queues a message".into()
    } else {
        "  ? for shortcuts · /help".into()
    };
    let right = match &app.conn {
        Conn::Connected if app.live => app.model.clone(),
        Conn::Connected => "loading the session…".into(),
        Conn::Connecting => "starting the node…".into(),
        Conn::Disconnected(why) => format!("reconnecting ({})", one_line(why, 40)),
    };
    let gap = (width as usize).saturating_sub(left.chars().count() + right.chars().count() + 1);
    vec![Line::from(vec![
        Span::styled(left, dim()),
        Span::raw(" ".repeat(gap)),
        Span::styled(right, dim()),
    ])]
}

/// The prompt cut into rows of `width`, and the cursor's row and column.
fn wrap_input(text: &str, cursor: usize, width: usize) -> (Vec<String>, (usize, usize)) {
    let width = width.max(1);
    let mut rows = vec![String::new()];
    let mut at = (0, 0);
    let mut found = false;
    for (i, c) in text.char_indices() {
        if i == cursor {
            at = (rows.len() - 1, rows.last().map_or(0, |r| r.chars().count()));
            found = true;
        }
        if c == '\n' {
            rows.push(String::new());
            continue;
        }
        if rows.last().is_some_and(|r| r.chars().count() >= width) {
            rows.push(String::new());
        }
        if let Some(r) = rows.last_mut() {
            r.push(c);
        }
    }
    if !found {
        let last = rows.last().map_or(0, |r| r.chars().count());
        at = if last >= width {
            rows.push(String::new());
            (rows.len() - 1, 0)
        } else {
            (rows.len() - 1, last)
        };
    }
    (rows, at)
}

/// How tall the live area is at this width.
pub fn live_height(app: &App, width: u16) -> u16 {
    set_width(width);
    let top = unprinted(app).len() as u16;
    top.min(LIVE_MAX) + controls(app, width).0.len() as u16
}

/// Draws the live area, which is exactly [`live_height`] tall.
pub fn render(app: &App, f: &mut Frame) {
    let area = f.area();
    set_width(area.width);
    let live = unprinted(app);
    let total = live.len() as u16;
    let top_h = total.min(LIVE_MAX);
    let (controls, cursor) = controls(app, area.width);
    let [top, bottom] = Layout::vertical([
        Constraint::Length(top_h),
        Constraint::Length(controls.len() as u16),
    ])
    .areas(area);
    f.render_widget(Paragraph::new(live).scroll((total - top_h, 0)), top);
    f.render_widget(Paragraph::new(controls), bottom);
    if let Some((x, y)) = cursor
        && app.menu.is_none()
    {
        f.set_cursor_position(Position::new(
            (bottom.x + x).min(area.right().saturating_sub(1)),
            bottom.y + y,
        ));
    }
}

/// What goes into the scrollback to take it to entry `to`, `to_text`
/// bytes into that one, at `width`: a buffer as tall as it draws.  Links
/// are made clickable (OSC 8): a link's first cell writes the whole link,
/// and the cells it covers write nothing, so the cursor lands where the
/// next cell starts.
pub fn history(app: &App, to: usize, to_text: usize, width: u16) -> Buffer {
    set_width(width);
    let r = rows(app, app.printed, app.printed_text, to, to_text, false);
    let (lines, links) = lines(r);
    let h = lines.len() as u16;
    let mut buf = Buffer::empty(Rect::new(0, 0, width, h));
    Paragraph::new(lines).render(buf.area, &mut buf);
    for l in links {
        if l.col + l.width > width {
            continue;
        }
        if let Some(c) = buf.cell_mut((l.col, l.row)) {
            c.set_symbol(&format!("\x1b]8;;{}\x1b\\{}\x1b]8;;\x1b\\", l.url, l.text));
        }
        for x in l.col + 1..l.col + l.width {
            if let Some(c) = buf.cell_mut((x, l.row)) {
                c.set_symbol("");
            }
        }
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ToolOutcome;
    use ratatui::backend::Backend;

    fn text(rows: &[Row]) -> String {
        rows.iter()
            .map(|r| r.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn tool(name: &str, args: &str, ok: Option<bool>, started: u64, tokens: u64) -> Entry {
        Entry::Tool {
            call_id: format!("c{started}"),
            tool: name.into(),
            args: args.into(),
            outcome: ok.map(|ok| ToolOutcome {
                ok,
                ms: 5,
                preview: "a\nb\nc\nd\ne".into(),
                ended: started + 500,
            }),
            started,
            tokens,
        }
    }

    #[test]
    fn entries_look_like_claude_codes() {
        set_width(80);
        let t = tool("bash", r#"{"command":"ls -la"}"#, Some(true), 1, 0);
        assert_eq!(
            text(&entry_rows(&t, false)),
            "⏺ Bash(ls -la)\n  ⎿  a\n     b\n     c\n     … +2 lines (ctrl+o to expand)"
        );
        assert!(text(&entry_rows(&t, true)).ends_with("     e"));
        let said = Entry::Assistant {
            text: "Done.\nTwo files.".into(),
            streaming: false,
        };
        assert_eq!(text(&entry_rows(&said, false)), "⏺ Done.\n  Two files.");
        let asked = Entry::User {
            from: None,
            text: "list files".into(),
            tag: Some("queued".into()),
        };
        assert_eq!(text(&entry_rows(&asked, false)), "> list files (queued)");
        let called = tool(
            "tool_call",
            r#"{"name":"wiki_page","input":{"path":"Some/Page"}}"#,
            None,
            1,
            0,
        );
        assert!(text(&entry_rows(&called, false)).starts_with("⏺ Wiki_page(Some/Page)"));
    }

    #[test]
    fn the_welcome_has_the_ape_in_its_corner_when_theres_room() {
        set_width(100);
        let wide = text(&entry_rows(&Entry::Welcome { cwd: "/w".into() }, false));
        assert!(wide.starts_with("╭") && wide.contains("Welcome to thumbs!"));
        assert!(wide.contains('▀') && wide.contains("cwd: /w"));
        assert_eq!(wide.lines().count(), 2 + APE.len() / 2);
        set_width(40);
        let narrow = text(&entry_rows(&Entry::Welcome { cwd: "/w".into() }, false));
        assert!(!narrow.contains('▀') && narrow.contains("✻ Welcome to thumbs!"));
        set_width(80);
    }

    #[test]
    fn long_answers_hang_under_their_marker() {
        set_width(14);
        let said = Entry::Assistant {
            text: "one two three four five".into(),
            streaming: false,
        };
        assert_eq!(
            text(&entry_rows(&said, false)),
            "⏺ one two\n  three four\n  five"
        );
        set_width(80);
    }

    #[test]
    fn a_run_of_tools_shows_the_newest_then_folds_into_a_summary() {
        set_width(100);
        let mut app = App::new("s");
        app.state = SessionState::Working;
        app.entries = vec![
            tool("read", r#"{"path":"a"}"#, Some(true), 1_000, 1_000),
            tool("read", r#"{"path":"b"}"#, Some(true), 1_200, 2_000),
            tool("bash", r#"{"command":"make"}"#, None, 1_500, 500),
        ];
        let live = text(&rows(&app, 0, 0, 3, 0, true));
        assert!(
            live.starts_with("⏺ Read 2 files…\n\n⏺ Bash(make)\n  ⎿  Running…"),
            "{live}"
        );
        assert_eq!(flushable(&app), (0, 0), "a run still going stays live");
        if let Entry::Tool { outcome, .. } = &mut app.entries[2] {
            *outcome = Some(ToolOutcome {
                ok: false,
                ended: 4_000,
                ..ToolOutcome::default()
            });
        }
        app.entries.push(Entry::Assistant {
            text: "done".into(),
            streaming: false,
        });
        assert_eq!(flushable(&app), (4, 0));
        let over = text(&rows(&app, 0, 0, 3, 0, false));
        assert_eq!(
            over,
            "⏺ Read 2 files, ran 1 shell command, 1 failed · 3.5k tokens · 3.0s"
        );
    }

    #[test]
    fn a_streaming_answer_goes_up_a_paragraph_at_a_time() {
        set_width(80);
        let mut app = App::new("s");
        app.state = SessionState::Working;
        app.entries = vec![Entry::Assistant {
            text: "First para.\n\nSecond, still go".into(),
            streaming: true,
        }];
        let (end, cut) = flushable(&app);
        assert_eq!((end, cut), (0, 13));
        assert_eq!(text(&rows(&app, 0, 0, 0, cut, false)), "⏺ First para.");
        app.printed_text = cut;
        assert_eq!(
            text(&rows(&app, 0, cut, 1, 0, true)),
            "\n  Second, still go"
        );
        if let Entry::Assistant { streaming, text } = &mut app.entries[0] {
            text.push_str("ing.");
            *streaming = false;
        }
        assert_eq!(flushable(&app), (1, 0));
        assert_eq!(
            text(&rows(&app, 0, cut, 1, 0, false)),
            "\n  Second, still going."
        );
    }

    #[test]
    fn links_in_the_scrollback_are_clickable() {
        let mut app = App::new("s");
        app.entries = vec![Entry::Assistant {
            text: "see [docs](https://e.com/d)".into(),
            streaming: false,
        }];
        let buf = history(&app, 1, 0, 40);
        let row: Vec<&str> = (0..12).map(|x| buf[(x, 0)].symbol()).collect();
        assert_eq!(row[..6].concat(), "⏺ see ");
        assert_eq!(row[6], "\x1b]8;;https://e.com/d\x1b\\docs\x1b]8;;\x1b\\");
        assert_eq!(row[7..10].concat(), "");
        assert_eq!(row[10], " ");
    }

    #[test]
    fn the_input_wraps_and_the_cursor_follows() {
        let (rows, at) = wrap_input("abcdef", 6, 4);
        assert_eq!(rows, ["abcd", "ef"]);
        assert_eq!(at, (1, 2));
        let (rows, at) = wrap_input("ab\ncd", 3, 10);
        assert_eq!(rows, ["ab", "cd"]);
        assert_eq!(at, (1, 0));
        let (_, at) = wrap_input("abcd", 4, 4);
        assert_eq!(at, (1, 0), "a full row moves the cursor down");
    }

    #[test]
    fn the_live_area_is_as_tall_as_what_it_draws() {
        let mut app = App::new("s");
        app.model = "claude-opus-5-5".into();
        app.conn = Conn::Connected;
        app.live = true;
        let idle = live_height(&app, 80);
        assert_eq!(idle, 1 + 3 + 1, "a blank, the box and the hints");
        app.state = SessionState::Working;
        app.entries.push(Entry::Assistant {
            text: "partial".into(),
            streaming: true,
        });
        assert_eq!(live_height(&app, 80), 1 + 2 + idle);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(
            80,
            live_height(&app, 80),
        ))
        .unwrap();
        term.draw(|f| render(&app, f)).unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("⏺ partial"));
        assert!(screen.contains("✻ Working…"));
        assert!(screen.contains("claude-opus-5-5"));
        app.input.set("/mo".into());
        app.state = SessionState::Idle;
        // The cursor sits on the prompt's row, just after what's typed.
        term.draw(|f| render(&app, f)).unwrap();
        let at = term.backend_mut().get_cursor_position().unwrap();
        let buf = term.backend().buffer();
        let row: String = (0..buf.area.width)
            .map(|x| buf[(x, at.y)].symbol())
            .collect();
        assert!(row.starts_with("│ > /mo"), "the cursor is on {row:?}");
        assert_eq!(at.x, 7);
        let shown: String = controls(&app, 80)
            .0
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(shown.contains("/model") && !shown.contains("/resume"));
    }
}
