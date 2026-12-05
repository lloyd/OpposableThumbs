//! Draws an [`App`].  Reads state and never changes it.

use crate::app::{App, Conn, Entry, args_summary, compact, seconds, stats_line};
use crate::md::{self, Inline};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use thumbs_proto::SessionState;

pub fn render(app: &App, f: &mut Frame) {
    let [body, status, input] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(3),
    ])
    .areas(f.area());
    transcript(app, f, body);
    f.render_widget(
        Paragraph::new(status_line(app)).style(Style::new().bg(Color::DarkGray)),
        status,
    );
    input_box(app, f, input);
    if app.picker.is_some() {
        picker(app, f);
    }
}

fn transcript(app: &App, f: &mut Frame, area: Rect) {
    let lines: Vec<Line> = app
        .entries
        .iter()
        .flat_map(|e| entry_lines(app, e))
        .collect();
    let para = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total = para.line_count(area.width);
    let bottom = total.saturating_sub(area.height as usize);
    let top = bottom
        .saturating_sub(app.scroll as usize)
        .min(u16::MAX as usize) as u16;
    f.render_widget(para.scroll((top, 0)), area);
}

fn entry_lines<'a>(app: &App, e: &'a Entry) -> Vec<Line<'a>> {
    let dim = Style::new().fg(Color::DarkGray);
    let mut out = match e {
        Entry::User {
            from,
            text,
            tag,
            at,
        } => {
            let who = [from.as_deref(), tag.as_deref()]
                .into_iter()
                .flatten()
                .map(|w| format!("[{w}] "))
                .collect::<String>();
            let mut lines = prefixed(
                "› ",
                who,
                text,
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            );
            if let (Some(at), Some(last)) = (at, lines.last_mut()) {
                last.push_span(Span::styled(format!("  {at}"), dim));
            }
            lines
        }
        Entry::Assistant { text, streaming } => {
            let mut lines = markdown(text);
            if *streaming {
                match lines.last_mut() {
                    Some(l) => l.push_span(Span::styled("▌", dim)),
                    None => lines.push(Line::styled("▌", dim)),
                }
            }
            lines
        }
        Entry::Tool {
            tool,
            args,
            outcome,
            ..
        } => {
            let mut spans = vec![
                Span::styled("▸ ", Style::new().fg(Color::Magenta)),
                Span::styled(tool.as_str(), Style::new().add_modifier(Modifier::BOLD)),
                Span::raw("  "),
                Span::raw(args_summary(args)),
            ];
            let mut lines = Vec::new();
            match outcome {
                Some(o) => {
                    let (label, color) = if o.ok {
                        ("ok", Color::Green)
                    } else {
                        ("err", Color::Red)
                    };
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(label, Style::new().fg(color)));
                    spans.push(Span::styled(format!(" {}", seconds(o.ms)), dim));
                    lines.push(Line::from(spans));
                    if app.expanded {
                        lines.extend(
                            o.preview
                                .lines()
                                .map(|l| Line::styled(format!("    {l}"), dim)),
                        );
                    }
                }
                None => {
                    spans.push(Span::styled("  …", dim));
                    lines.push(Line::from(spans));
                }
            }
            lines
        }
        Entry::Inbox { from, text, urgent } => {
            let who = format!("{from}{}: ", if *urgent { " (urgent)" } else { "" });
            prefixed("✉ ", who, text, Style::new().fg(Color::Yellow))
        }
        Entry::Ask { text } => prefixed(
            "? ",
            String::new(),
            text,
            Style::new().fg(Color::LightMagenta),
        ),
        Entry::Stats { .. } => vec![Line::styled(stats_line(e), dim)],
        Entry::Note { text, error } => {
            let style = if *error {
                Style::new().fg(Color::Red)
            } else {
                dim
            };
            vec![Line::styled(
                format!("{} {text}", if *error { "!" } else { "·" }),
                style,
            )]
        }
    };
    out.push(Line::raw(""));
    out
}

fn inline_spans(s: &str, base: Style) -> Vec<Span<'static>> {
    md::inline(s)
        .into_iter()
        .map(|run| match run {
            Inline::Plain(t) => Span::styled(t.to_string(), base),
            Inline::Code(t) => Span::styled(t.to_string(), base.fg(Color::Yellow)),
            Inline::Bold(t) => Span::styled(t.to_string(), base.add_modifier(Modifier::BOLD)),
        })
        .collect()
}

/// Model text with code fences set off in a gutter and inline marks styled.
pub fn markdown(text: &str) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let gutter = Style::new().fg(Color::DarkGray);
    for (i, block) in md::blocks(text).into_iter().enumerate() {
        if i > 0 {
            out.push(Line::raw(""));
        }
        match block {
            md::Block::Text(t) => {
                for l in t.lines() {
                    out.push(match md::line(l) {
                        md::Line::Heading(h) => Line::from(inline_spans(
                            h,
                            Style::new().add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                        )),
                        md::Line::Bullet(indent, item) => {
                            let mut spans = vec![
                                Span::raw(indent.to_string()),
                                Span::styled("• ", Style::new().fg(Color::Cyan)),
                            ];
                            spans.extend(inline_spans(item, Style::new()));
                            Line::from(spans)
                        }
                        md::Line::Plain(p) => Line::from(inline_spans(p, Style::new())),
                    });
                }
            }
            md::Block::Code { lang, body, .. } => {
                let label = if lang.is_empty() { "code" } else { lang };
                out.push(Line::styled(format!("┌ {label}"), gutter));
                for l in body.lines() {
                    out.push(Line::from(vec![
                        Span::styled("│ ", gutter),
                        Span::styled(l.to_string(), Style::new().fg(Color::LightYellow)),
                    ]));
                }
                out.push(Line::styled("└", gutter));
            }
        }
    }
    out
}

/// The first line carries the marker and sender, the rest of a multi-line
/// message hangs under it.
fn prefixed<'a>(mark: &'static str, who: String, text: &'a str, style: Style) -> Vec<Line<'a>> {
    let mut lines = Vec::new();
    for (i, l) in text.lines().enumerate() {
        if i == 0 {
            lines.push(Line::from(vec![
                Span::styled(mark, style),
                Span::styled(who.clone(), style),
                Span::raw(l),
            ]));
        } else {
            lines.push(Line::raw(format!("  {l}")));
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(vec![
            Span::styled(mark, style),
            Span::styled(who, style),
        ]));
    }
    lines
}

fn status_line(app: &App) -> Line<'static> {
    const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let (state, state_color) = match app.state {
        SessionState::Idle => ("Idle".to_string(), Color::LightGreen),
        SessionState::Working => (
            format!("{} Working", SPIN[app.tick as usize % SPIN.len()]),
            Color::LightYellow,
        ),
    };
    let (conn, conn_color) = match &app.conn {
        Conn::Connected if app.live => ("connected".to_string(), Color::LightGreen),
        Conn::Connected => ("replaying".to_string(), Color::LightCyan),
        Conn::Connecting => ("connecting".to_string(), Color::LightYellow),
        Conn::Disconnected(why) => (format!("disconnected ({why}), retrying"), Color::LightRed),
    };
    let sep = || Span::raw(" · ");
    let model = if app.model.is_empty() {
        "?"
    } else {
        app.model.as_str()
    };
    let mut spans = vec![
        Span::styled(
            format!(" {} ", app.session),
            Style::new().add_modifier(Modifier::BOLD),
        ),
        sep(),
        Span::styled(model.to_string(), Style::new().add_modifier(Modifier::BOLD)),
    ];
    if !app.endpoint.is_empty() {
        spans.push(Span::styled(
            format!(" ({})", app.endpoint),
            Style::new().fg(Color::White),
        ));
    }
    spans.extend([
        sep(),
        Span::styled(state, Style::new().fg(state_color)),
        sep(),
        Span::raw(format!(
            "in {} out {}",
            compact(app.tokens_in),
            compact(app.tokens_out)
        )),
        sep(),
        Span::raw(format!("cached {}%", app.cached_pct())),
        sep(),
        Span::styled(conn, Style::new().fg(conn_color)),
    ]);
    if app.scroll > 0 {
        spans.push(sep());
        spans.push(Span::raw(format!("scrolled {} (End)", app.scroll)));
    }
    Line::from(spans)
}

fn input_box(app: &App, f: &mut Frame, area: Rect) {
    let block = match app.state {
        SessionState::Idle => Block::default()
            .borders(Borders::ALL)
            .title(" say (Enter) · Ctrl-S sessions · Ctrl-O previews · Ctrl-Q quit "),
        // While the agent works, typing steers it; the box says so loudly.
        SessionState::Working => Block::default()
            .borders(Borders::ALL)
            .border_style(Style::new().fg(Color::Yellow))
            .title(Line::from(vec![
                Span::styled(
                    " working: Enter steers ",
                    Style::new().fg(Color::Black).bg(Color::Yellow),
                ),
                Span::raw(" · "),
                Span::styled("Ctrl-U urgent", Style::new().fg(Color::Red)),
                Span::raw(" (interrupts the model) · Esc cancel "),
            ])),
    };
    let inner = block.inner(area);
    // Keep the end of a long input in view, where the cursor is.
    let width = inner.width.saturating_sub(1) as usize;
    let count = app.input.chars().count();
    let shown: String = app
        .input
        .chars()
        .skip(count.saturating_sub(width))
        .collect();
    let cursor_x = inner.x + shown.chars().count() as u16;
    f.render_widget(Paragraph::new(shown).block(block), area);
    if app.picker.is_none() {
        f.set_cursor_position(Position::new(cursor_x, inner.y));
    }
}

fn picker(app: &App, f: &mut Frame) {
    let Some(p) = &app.picker else { return };
    let area = f.area();
    let w = area.width.saturating_sub(8).min(70);
    let h = (p.sessions.len() as u16 + 2).clamp(3, area.height.saturating_sub(4).max(3));
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height.saturating_sub(h)) / 2,
        w,
        h,
    )
    .intersection(area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" sessions (Enter attach, Esc close) ");
    f.render_widget(Clear, rect);
    if p.sessions.is_empty() {
        f.render_widget(Paragraph::new("loading…").block(block), rect);
        return;
    }
    let items: Vec<ListItem> = p
        .sessions
        .iter()
        .map(|s| {
            let state = match s.state {
                SessionState::Idle => "idle",
                SessionState::Working => "working",
            };
            let label = s
                .name
                .as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default();
            ListItem::new(format!("{}{label}  {state}  {}  {}", s.id, s.model, s.cwd))
        })
        .collect();
    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED))
        .highlight_symbol("› ");
    let mut state = ListState::default().with_selected(Some(p.selected));
    f.render_stateful_widget(list, rect, &mut state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{canned, ev, info};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use thumbs_proto::{EventKind, ServerMsg};

    fn screen(app: &App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render(app, f)).unwrap();
        let buf = term.backend().buffer();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_transcript_status_and_input() {
        let mut app = App::new("main");
        app.conn = Conn::Connected;
        for m in canned() {
            app.apply(m);
        }
        app.input = "next please".into();
        let s = screen(&app, 100, 24);
        for want in [
            "✉ client:web: run the tests",
            "Running them now.",
            "▸ bash  cargo test  ok 1.2s",
            "✉ agent:helper: done on my side",
            "── done · 2 steps",
            " main ",
            "gemma-4-e4b",
            "Idle",
            "in 1.0k out 50",
            "cached 80%",
            "connected",
            "next please",
        ] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }
        assert!(
            !s.contains("test result: ok"),
            "previews stay folded until asked for"
        );
        app.expanded = true;
        assert!(screen(&app, 100, 24).contains("test result: ok. 3 passed"));
    }

    #[test]
    fn working_state_and_streaming_show() {
        let mut app = App::new("main");
        app.conn = Conn::Disconnected("refused".into());
        app.apply(ev(1, EventKind::TurnStarted {}));
        app.apply(ev(
            1,
            EventKind::TextDelta {
                text: "thinking about it".into(),
            },
        ));
        let s = screen(&app, 100, 12);
        assert!(s.contains("Working"));
        assert!(s.contains("thinking about it▌"));
        assert!(s.contains("disconnected (refused), retrying"));
        assert!(s.contains("working: Enter steers") && s.contains("Ctrl-U urgent"));
    }

    #[test]
    fn transcript_sticks_to_the_bottom_and_scrolls_up() {
        let mut app = App::new("main");
        for i in 1..=40 {
            app.apply(ev(
                i,
                EventKind::Message {
                    role: "assistant".into(),
                    text: format!("line {i}"),
                    from: None,
                },
            ));
        }
        let s = screen(&app, 60, 12);
        assert!(s.contains("line 40") && !s.contains("line 1 "));
        app.scroll = 30;
        let s = screen(&app, 60, 12);
        assert!(!s.contains("line 40"));
    }

    #[test]
    fn code_blocks_get_a_gutter_and_marks_go_away() {
        let mut app = App::new("main");
        app.apply(ev(
            1,
            EventKind::Message {
                role: "assistant".into(),
                text: "Run **this**:\n```sh\nls -l\n```\n* `big.txt`".into(),
                from: None,
            },
        ));
        let s = screen(&app, 60, 14);
        assert!(s.contains("Run this:"), "{s}");
        assert!(
            s.contains("┌ sh") && s.contains("│ ls -l") && s.contains("└"),
            "{s}"
        );
        assert!(s.contains("• big.txt"), "{s}");
        assert!(!s.contains("```") && !s.contains("**"), "{s}");
    }

    #[test]
    fn picker_lists_sessions() {
        let mut app = App::new("main");
        app.picker = Some(Default::default());
        assert!(screen(&app, 80, 20).contains("loading…"));
        app.apply(ServerMsg::Sessions {
            sessions: vec![
                info("main", SessionState::Idle),
                info("helper", SessionState::Working),
            ],
        });
        let s = screen(&app, 80, 20);
        assert!(s.contains("› main") && s.contains("helper  working"), "{s}");
        screen(&app, 4, 2);
    }
}
