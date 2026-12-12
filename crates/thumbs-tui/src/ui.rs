//! Draws an [`App`] the way Claude Code draws a session: finished entries go
//! into the terminal's own scrollback, and only the live part (a message
//! still streaming, the working line, the prompt and its hints) redraws
//! under them.  Reads state and never changes it.

use crate::app::{App, Conn, Entry, args_summary, compact, one_line};
use crate::md::{self, Inline};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget, Wrap};
use thumbs_proto::SessionState;

/// Copper, making and the primary action (README rule 33).
pub const COPPER: Color = Color::Rgb(0xF2, 0x8B, 0x54);
/// Sage, ready.
pub const SAGE: Color = Color::Rgb(0xA7, 0xC6, 0xA0);
const DIM: Color = Color::DarkGray;
const ERROR: Color = Color::Rgb(0xE0, 0x6C, 0x5F);
/// Lines of a tool's output shown before Ctrl+O.
const PREVIEW_LINES: usize = 3;
/// The most of a streaming message the live area shows; it lands whole in
/// the scrollback when it's done.
const LIVE_MAX: u16 = 14;
/// Menu rows shown at once.
const MENU_ROWS: usize = 8;

fn dim() -> Style {
    Style::new().fg(DIM)
}

/// An entry as it goes into the scrollback.
pub fn entry_lines(e: &Entry, expanded: bool) -> Vec<Line<'static>> {
    match e {
        Entry::Welcome { cwd } => welcome(cwd),
        Entry::User { from, text, tag } => {
            let mut lines = Vec::new();
            for (i, l) in text.lines().enumerate() {
                let mut spans = vec![Span::styled(if i == 0 { "> " } else { "  " }, dim())];
                if i == 0
                    && let Some(f) = from
                {
                    spans.push(Span::styled(format!("[{f}] "), dim()));
                }
                spans.push(Span::styled(l.to_string(), dim()));
                lines.push(Line::from(spans));
            }
            if let (Some(t), Some(last)) = (tag, lines.last_mut()) {
                last.spans.push(Span::styled(format!(" ({t})"), dim()));
            }
            lines
        }
        Entry::Assistant { text, .. } => hang("⏺ ", Style::new(), markdown(text)),
        Entry::Tool {
            tool,
            args,
            outcome,
            ..
        } => {
            let (dot, color) = match outcome {
                None => ("⏺ ", DIM),
                Some(o) if o.ok => ("⏺ ", SAGE),
                Some(_) => ("⏺ ", ERROR),
            };
            let mut lines = vec![Line::from(vec![
                Span::styled(dot, Style::new().fg(color)),
                Span::styled(title(tool), Style::new().add_modifier(Modifier::BOLD)),
                Span::raw(format!("({})", args_summary(args))),
            ])];
            let body: Vec<String> = match outcome {
                None => vec!["Running…".into()],
                Some(o) if o.preview.trim().is_empty() => {
                    vec![if o.ok {
                        "(no output)".into()
                    } else {
                        "Error".into()
                    }]
                }
                Some(o) => o.preview.lines().map(String::from).collect(),
            };
            let shown = if expanded { body.len() } else { PREVIEW_LINES };
            let failed = outcome.as_ref().is_some_and(|o| !o.ok);
            let style = if failed {
                Style::new().fg(ERROR)
            } else {
                dim()
            };
            for (i, l) in body.iter().take(shown).enumerate() {
                let lead = if i == 0 { "  ⎿  " } else { "     " };
                lines.push(Line::from(vec![
                    Span::styled(lead, dim()),
                    Span::styled(l.clone(), style),
                ]));
            }
            if body.len() > shown {
                lines.push(Line::styled(
                    format!("     … +{} lines (ctrl+o to expand)", body.len() - shown),
                    dim(),
                ));
            }
            lines
        }
        Entry::Inbox { from, text, urgent } => hang(
            "✉ ",
            Style::new().fg(COPPER),
            vec![Line::raw(format!(
                "{from}{}: {text}",
                if *urgent { " (urgent)" } else { "" }
            ))],
        ),
        Entry::Ask { text } => hang("? ", Style::new().fg(COPPER), markdown(text)),
        Entry::Info { lines } => lines
            .iter()
            .enumerate()
            .map(|(i, l)| {
                Line::from(vec![
                    Span::styled(if i == 0 { "  ⎿  " } else { "     " }, dim()),
                    Span::raw(l.clone()),
                ])
            })
            .collect(),
        Entry::Note { text, error: true } => hang(
            "⏺ ",
            Style::new().fg(ERROR),
            vec![Line::styled(text.clone(), Style::new().fg(ERROR))],
        ),
        Entry::Note { text, .. } => vec![Line::from(vec![
            Span::styled("  ⎿  ", dim()),
            Span::styled(text.clone(), dim()),
        ])],
    }
}

/// `bash` as `Bash`, the way Claude Code titles its tools.
fn title(tool: &str) -> String {
    let mut c = tool.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// The marker on the first line, and the rest hung under it, wrapped
/// short of the edge so a long line hangs too.
fn hang(mark: &'static str, style: Style, lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
    let width = WIDTH.with(|w| w.get()).saturating_sub(2).max(10) as usize;
    let lines: Vec<Line<'static>> = lines.into_iter().flat_map(|l| wrap(l, width)).collect();
    let mut out = Vec::new();
    for (i, mut l) in lines.into_iter().enumerate() {
        let lead = if i == 0 {
            Span::styled(mark, style)
        } else {
            Span::raw("  ")
        };
        l.spans.insert(0, lead);
        out.push(l);
    }
    if out.is_empty() {
        out.push(Line::from(Span::styled(mark, style)));
    }
    out
}

std::thread_local! {
    /// The terminal's width, for wrapping hung text.
    static WIDTH: std::cell::Cell<u16> = const { std::cell::Cell::new(80) };
}

/// Sets the width hung text wraps at.
pub fn set_width(w: u16) {
    WIDTH.with(|c| c.set(w));
}

/// A line cut into rows of `width` at spaces, keeping each span's style.
fn wrap(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    if line.width() <= width {
        return vec![line];
    }
    let mut rows: Vec<Vec<Span<'static>>> = vec![vec![]];
    let mut used = 0;
    for span in line.spans {
        let style = span.style;
        for word in span.content.split_inclusive(' ') {
            let w = word.chars().count();
            if used + w.min(width) > width && used > 0 {
                rows.push(vec![]);
                used = 0;
            }
            let mut rest = word.to_string();
            while rest.chars().count() > width {
                let head: String = rest.chars().take(width - used).collect();
                rest = rest.chars().skip(width - used).collect();
                if let Some(r) = rows.last_mut() {
                    r.push(Span::styled(head, style));
                }
                rows.push(vec![]);
                used = 0;
            }
            used += rest.chars().count();
            if let Some(r) = rows.last_mut() {
                r.push(Span::styled(rest, style));
            }
        }
    }
    rows.into_iter().map(Line::from).collect()
}

fn welcome(cwd: &str) -> Vec<Line<'static>> {
    let rows = [
        Line::from(vec![
            Span::styled("✻ ", Style::new().fg(COPPER)),
            Span::raw("Welcome to "),
            Span::styled("thumbs", Style::new().add_modifier(Modifier::BOLD)),
            Span::raw("!"),
        ]),
        Line::raw(""),
        Line::styled("  /help for help, /model to pick a model", dim()),
        Line::raw(""),
        Line::styled(format!("  cwd: {cwd}"), dim()),
    ];
    let inner = rows.iter().map(Line::width).max().unwrap_or(0) + 2;
    let border = Style::new().fg(COPPER);
    let mut out = vec![Line::styled(format!("╭{}╮", "─".repeat(inner)), border)];
    for r in rows {
        let pad = inner - 1 - r.width();
        let mut spans = vec![Span::styled("│ ", border)];
        spans.extend(r.spans);
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::styled("│", border));
        out.push(Line::from(spans));
    }
    out.push(Line::styled(format!("╰{}╯", "─".repeat(inner)), border));
    out
}

fn inline_spans(parts: Vec<Inline<'_>>, base: Style) -> Vec<Span<'static>> {
    parts
        .into_iter()
        .map(|p| match p {
            Inline::Plain(t) => Span::styled(t.to_string(), base),
            Inline::Code(t) => Span::styled(t.to_string(), base.fg(COPPER)),
            Inline::Bold(t) => Span::styled(t.to_string(), base.add_modifier(Modifier::BOLD)),
        })
        .collect()
}

/// Model text with headings, bullets, code and inline marks styled.
pub fn markdown(text: &str) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    for (i, block) in md::blocks(text).into_iter().enumerate() {
        if i > 0 {
            out.push(Line::raw(""));
        }
        match block {
            md::Block::Text(t) => {
                for l in t.lines() {
                    out.push(match md::line(l) {
                        md::Line::Heading(h) => Line::from(inline_spans(
                            md::inline(h),
                            Style::new().add_modifier(Modifier::BOLD),
                        )),
                        md::Line::Bullet(indent, item) => {
                            let mut spans = vec![Span::raw(format!("{indent}• "))];
                            spans.extend(inline_spans(md::inline(item), Style::new()));
                            Line::from(spans)
                        }
                        md::Line::Plain(p) => Line::from(inline_spans(md::inline(p), Style::new())),
                    });
                }
            }
            md::Block::Code { body, .. } => {
                for l in body.lines() {
                    out.push(Line::styled(format!("  {l}"), Style::new().fg(COPPER)));
                }
            }
        }
    }
    out
}

/// The entries the scrollback is still waiting on, which the live area
/// shows: from the first one not printed to the end.
fn unprinted(app: &App) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for e in app.entries.iter().skip(app.printed) {
        if !lines.is_empty() || app.printed > 0 {
            lines.push(Line::raw(""));
        }
        lines.extend(entry_lines(e, app.expanded));
    }
    lines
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
    let top = Paragraph::new(unprinted(app))
        .wrap(Wrap { trim: false })
        .line_count(width) as u16;
    top.min(LIVE_MAX) + controls(app, width).0.len() as u16
}

/// Draws the live area, which is exactly [`live_height`] tall.
pub fn render(app: &App, f: &mut Frame) {
    let area = f.area();
    set_width(area.width);
    let para = Paragraph::new(unprinted(app)).wrap(Wrap { trim: false });
    let total = para.line_count(area.width) as u16;
    let top_h = total.min(LIVE_MAX);
    let (controls, cursor) = controls(app, area.width);
    let [top, bottom] = Layout::vertical([
        Constraint::Length(top_h),
        Constraint::Length(controls.len() as u16),
    ])
    .areas(area);
    f.render_widget(para.scroll((total - top_h, 0)), top);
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

/// Entries rendered for the scrollback at `width`: a buffer as tall as they
/// wrap to.
pub fn history(app: &App, from: usize, to: usize, width: u16) -> Buffer {
    set_width(width);
    let mut lines = Vec::new();
    for (i, e) in app.entries[from..to].iter().enumerate() {
        if from + i > 0 {
            lines.push(Line::raw(""));
        }
        lines.extend(entry_lines(e, app.expanded));
    }
    let para = Paragraph::new(lines).wrap(Wrap { trim: false });
    let h = para.line_count(width) as u16;
    let mut buf = Buffer::empty(Rect::new(0, 0, width, h));
    para.render(buf.area, &mut buf);
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ToolOutcome;
    use ratatui::backend::Backend;

    fn text(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn entries_look_like_claude_codes() {
        let tool = Entry::Tool {
            call_id: "c".into(),
            tool: "bash".into(),
            args: r#"{"command":"ls -la"}"#.into(),
            outcome: Some(ToolOutcome {
                ok: true,
                ms: 3,
                preview: "a\nb\nc\nd\ne".into(),
            }),
        };
        assert_eq!(
            text(&entry_lines(&tool, false)),
            "⏺ Bash(ls -la)\n  ⎿  a\n     b\n     c\n     … +2 lines (ctrl+o to expand)"
        );
        assert!(text(&entry_lines(&tool, true)).ends_with("     e"));
        let said = Entry::Assistant {
            text: "Done.\nTwo files.".into(),
            streaming: false,
        };
        assert_eq!(text(&entry_lines(&said, false)), "⏺ Done.\n  Two files.");
        let asked = Entry::User {
            from: None,
            text: "list files".into(),
            tag: Some("queued".into()),
        };
        assert_eq!(text(&entry_lines(&asked, false)), "> list files (queued)");
        let welcome = text(&entry_lines(&Entry::Welcome { cwd: "/w".into() }, false));
        assert!(welcome.starts_with("╭") && welcome.contains("Welcome to thumbs!"));
        assert!(welcome.contains("cwd: /w"));
    }

    #[test]
    fn long_answers_hang_under_their_marker() {
        set_width(14);
        let said = Entry::Assistant {
            text: "one two three four five".into(),
            streaming: false,
        };
        assert_eq!(
            text(&entry_lines(&said, false)),
            "⏺ one two \n  three four \n  five"
        );
        set_width(80);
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
        let shown = text(&controls(&app, 80).0);
        assert!(shown.contains("/model") && !shown.contains("/resume"));
    }
}
