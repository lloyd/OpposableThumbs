//! The app's three places, Ask, Tools and Sessions, and the build panel:
//! the moment thumbs makes a tool.  All of it reads [`Chat`]; nothing here
//! keeps state of its own beyond what the user picked.

use std::time::Duration;

use eframe::egui::{
    self, Color32, CornerRadius, FontId, Sense, Stroke, TextFormat, text::LayoutJob,
};
use thumbs_proto::ClientMsg;

use super::{App, BONE, CODE_TEXT, COPPER, ERR, short};
use crate::state::Stage;

/// The workshop: the dark of the sidebar and the build panel.
pub(crate) const WORKSHOP: Color32 = Color32::from_rgb(0x17, 0x1d, 0x1a);
pub(crate) const RAISED: Color32 = Color32::from_rgb(0x22, 0x2b, 0x25);
const SAGE: Color32 = Color32::from_rgb(0xa7, 0xc6, 0xa0);
/// Outlines on the workshop's dark.
const EDGE: Color32 = Color32::from_rgb(0x3a, 0x47, 0x3d);
const DIM: Color32 = Color32::from_rgb(0x8a, 0x96, 0x8b);
/// A place's name when it isn't the one open, and the counts beside it.
const NAV: Color32 = Color32::from_rgb(0xc9, 0xd0, 0xc6);
const FAINT: Color32 = Color32::from_rgb(0xa8, 0xb2, 0xa8);

/// Where the window is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum View {
    #[default]
    Ask,
    Tools,
    Sessions,
    /// The model accounts, reached from the sidebar's foot.
    Models,
}

/// The build panel's track, in order, and the tools whose calls each step is.
const TRACK: [(&str, &[&str]); 6] = [
    ("Find", &["tool_search"]),
    (
        "Map",
        &[
            "adapter_map",
            "adapter_research",
            "adapter_learn",
            "adapter_ops",
        ],
    ),
    ("Sign in", &["sign_in"]),
    ("Write", &["adapter_write"]),
    ("Check", &["adapter_test"]),
    ("Saved", &["tool_save"]),
];

/// Where on the track a turn is: its stage, and while it's making, whether
/// it has got as far as writing.
fn track_index(stage: Stage, wrote: bool) -> usize {
    match stage {
        Stage::Finding => 0,
        Stage::Making if wrote => 3,
        Stage::Making => 1,
        Stage::SigningIn => 2,
        Stage::Checking => 4,
        Stage::Ready => 5,
        Stage::Using => 6,
    }
}

impl App {
    /// The dark rail: the wordmark, the three places, what's recent and the
    /// node.  Measures are the design's.
    pub(super) fn sidebar(&mut self, ui: &mut egui::Ui) {
        use super::face::{self, Side, art, mono, sans, serif};
        use egui::{Rect, WidgetType, pos2, vec2};
        const LH: f32 = 21.0;
        let full = ui.max_rect();
        let p = ui.painter().clone();
        let (left, right) = (full.left() + 12.0, full.right() - 12.0);
        let mut y = full.top() + self.titlebar + 18.0;
        // A narrow window keeps only the icons; each says its name on hover.
        let compact = full.width() < 100.0;

        let tile = Rect::from_min_size(pos2(left + 8.0, y + 4.0), vec2(28.0, 28.0));
        art(ui, tile, face::MARK, Color32::WHITE);
        if !compact {
            serif(22.0, 600.0).spaced(-0.01).line(
                &p,
                "thumbs",
                pos2(left + 46.0, y + 7.5),
                Side::Left,
                LH,
                BONE,
            );
        }
        y += 36.0 + 22.0;

        let sessions = {
            let open = &self.chat.session;
            let listed = self.chat.sessions.iter().any(|s| &s.id == open);
            self.chat.sessions.len() + usize::from(!open.is_empty() && !listed)
        };
        let tools = match self.chat.tools.len() {
            0 => String::new(),
            n => n.to_string(),
        };
        let places = [
            (View::Ask, "Ask", face::ASK, String::new()),
            (View::Tools, "Tools", face::WRENCH, tools),
            (
                View::Sessions,
                "Sessions",
                face::LINES,
                sessions.to_string(),
            ),
        ];
        for (view, name, svg, count) in places {
            let on = self.view == view && !(view == View::Ask && self.needs_model());
            let r = Rect::from_min_max(pos2(left, y), pos2(right, y + 36.0));
            let resp = super::home::clickable(ui, r, name, WidgetType::Button);
            // The bar sits in the gutter, so picking a place moves nothing.
            let x = left + 12.0;
            if on {
                p.rect_filled(r, CornerRadius::same(8), RAISED);
                let bar = Rect::from_min_size(pos2(left - 8.0, y + 10.0), vec2(3.0, 16.0));
                p.rect_filled(bar, CornerRadius::same(2), COPPER);
            } else if resp.hovered() {
                let hover = Color32::from_rgb(0x1d, 0x24, 0x20);
                p.rect_filled(r, CornerRadius::same(8), hover);
            }
            let color = if on { BONE } else { NAV };
            let icon = Rect::from_min_size(pos2(x, y + 10.0), vec2(16.0, 16.0));
            art(ui, icon, svg, color);
            if compact {
                if resp.on_hover_text(name).clicked() {
                    self.go(view);
                }
                y += 38.0;
                if view == View::Ask {
                    let b = Rect::from_min_size(pos2(left + 8.0, y + 6.0), vec2(24.0, 24.0));
                    let nr = super::home::clickable(ui, b, "New chat", WidgetType::Button)
                        .on_hover_text("New chat  ⌘N");
                    let c = if nr.hovered() { COPPER } else { FAINT };
                    art(ui, b.shrink(4.0), face::NEW, c);
                    if nr.clicked() {
                        self.new_chat(None);
                    }
                    y += 38.0;
                }
                continue;
            }
            let at = pos2(x + 26.0, y + 7.5);
            sans(13.0, 500.0).line(&p, name, at, Side::Left, LH, color);
            let at = pos2(right - 12.0, y + 7.5);
            sans(12.0, 400.0)
                .tabular()
                .line(&p, &count, at, Side::Right, LH, FAINT);
            // Ask's row carries New chat at its end.
            let mut new_chat = false;
            if view == View::Ask {
                let b = Rect::from_min_size(pos2(right - 34.0, y + 6.0), vec2(24.0, 24.0));
                let nr = super::home::clickable(ui, b, "New chat", WidgetType::Button)
                    .on_hover_text("New chat  ⌘N")
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                let c = if nr.hovered() { COPPER } else { FAINT };
                art(ui, b.shrink(4.0), face::NEW, c);
                new_chat = nr.clicked();
            }
            if new_chat {
                self.new_chat(None);
            } else if resp.clicked() {
                if view == View::Ask && on {
                    self.home = true;
                }
                self.go(view);
            }
            y += 38.0;
        }
        y += 20.0;

        // The node, at the foot: where it is, how it answers, its model.
        let foot = full.bottom() - 16.0 - 72.0;
        let rule = Rect::from_min_max(pos2(left, foot), pos2(right, foot + 1.0));
        p.rect_filled(rule, 0.0, Color32::from_rgb(0x2e, 0x38, 0x30));
        let top = foot + 13.0;
        let color = if self.chat.connected { SAGE } else { ERR };
        let c = pos2(left + 16.0, top + 8.5);
        p.circle_filled(c, 7.0, color.gamma_multiply(0.18));
        p.circle_filled(c, 4.0, color);
        if compact {
            let r = Rect::from_min_max(pos2(left, foot), pos2(right, full.bottom()));
            let resp = super::home::clickable(ui, r, "Models", WidgetType::Button);
            if resp.on_hover_text(self.model_line()).clicked() {
                self.go(View::Models);
            }
            return;
        }
        let local = self.url == thumbs_client::LOCAL
            || ["ws://127.0.0.1", "ws://localhost"]
                .iter()
                .any(|h| self.url.starts_with(h));
        let x = left + 28.0;
        let small = sans(12.0, 400.0);
        let place = if local {
            "Node on this Mac"
        } else {
            "Remote node"
        };
        small.line(&p, place, pos2(x, top), Side::Left, 17.0, BONE);
        let state = match (self.chat.connected, self.latency) {
            (true, Some(ms)) => format!("connected · {} ms", ms.max(1)),
            (true, None) => "connected".into(),
            _ => "connecting…".into(),
        };
        small.line(&p, &state, pos2(x, top + 21.0), Side::Left, 17.0, FAINT);
        let model = self.model_line();
        let at = pos2(x, top + 42.0);
        mono(11.0).fit(&p, &model, at, Side::Left, 17.0, FAINT, right - 12.0 - x);
        let mut about = format!("{} ({})", self.status, self.url);
        for more in [&self.chat.endpoint, &self.launch] {
            if !more.is_empty() {
                about = format!("{about}\n{more}");
            }
        }
        let r = Rect::from_min_max(pos2(left, foot), pos2(right, full.bottom()));
        let resp = super::home::clickable(ui, r, "Models", WidgetType::Button);
        if resp.on_hover_text(about).clicked() {
            self.go(View::Models);
        }

        // What was asked lately.
        let recent = self.recent();
        if self.view != View::Ask || recent.is_empty() {
            return;
        }
        let at = pos2(left + 12.0, y);
        let caps = sans(11.0, 400.0).spaced(0.08);
        caps.line(&p, "RECENT", at, Side::Left, LH, FAINT);
        y += 29.0;
        let mut open = None;
        for s in recent.iter().take(8) {
            if y + 31.0 > foot - 8.0 {
                break;
            }
            // Its newest goal by name, else what was last asked.
            let asked = s
                .work
                .goals
                .last()
                .map(|g| g.title.as_str())
                .or(s.work.asked.as_deref())
                .unwrap_or_default();
            let r = Rect::from_min_max(pos2(left, y), pos2(right, y + 31.0));
            let resp = super::home::clickable(ui, r, asked, WidgetType::Button);
            let color = if resp.hovered() { BONE } else { NAV };
            let took =
                super::sessions::clock_len((s.work.ms + 500) / 1000 * 1000).replace(".0 s", " s");
            let at = pos2(right - 12.0, y + 5.0);
            let t = small.tabular().line(&p, &took, at, Side::Right, LH, FAINT);
            let at = pos2(left + 12.0, y + 5.0);
            let width = t.left() - 8.0 - at.x;
            sans(13.0, 400.0).fit(&p, asked, at, Side::Left, LH, color, width);
            if resp.clicked() {
                open = Some(s.id.clone());
            }
            y += 33.0;
        }
        if let Some(id) = open {
            self.open_session(&id);
        }
    }

    /// Moves to a place, asking the node for what it shows.
    pub(super) fn go(&mut self, view: View) {
        if view == View::Tools {
            self.conn.send(ClientMsg::Tools);
            // Fresh runs for the tool already open.
            if let Some(name) = self.tool_pick.clone() {
                self.conn.send(ClientMsg::ToolSource { name });
            }
        }
        if view == View::Sessions {
            self.conn.send(ClientMsg::Sessions);
        }
        self.view = view;
    }
}

/// The moment: a dark panel over the chat while a tool is made, with the
/// stage track, the newest real lines, and what it has done so far.  Says
/// whether its button to the waterfall was clicked.
pub(super) fn build_panel(ui: &mut egui::Ui, app: &App, stage: Stage) -> bool {
    use super::face::{self, Side, mono, sans, serif};
    use egui::{Rect, WidgetType, pos2, vec2};
    let (ops, requests, started) = app.chat.build_counts();
    let lines = app.chat.ticker(4);
    let elapsed = started.map(|s| (now_ms() - s).max(0) as u64);
    ui.ctx().request_repaint_after(Duration::from_millis(100));

    let w = ui.available_width();
    let inner = w - 56.0;
    let stacked = inner < 720.0;
    let log_h = 26.0 + 24.0 * lines.len().max(3) as f32 - 6.0;
    let tiles_h = if stacked { 81.0 } else { log_h };
    let grid_h = if stacked {
        log_h + 16.0 + tiles_h
    } else {
        log_h
    };
    let h = 24.0 + 65.0 + 20.0 + 72.0 + 20.0 + grid_h + 24.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter().clone();
    face::shadow(
        ui,
        rect,
        22.0,
        (24.0, 48.0, -28.0),
        WORKSHOP.gamma_multiply(0.7),
    );
    p.rect_filled(rect, CornerRadius::same(22), WORKSHOP);
    let (left, right) = (rect.left() + 28.0, rect.right() - 28.0);
    let mut y = rect.top() + 24.0;

    // What's being made.
    let turn = format!(
        "BUILDING A TOOL · TURN {}",
        app.chat.timeline.turns().max(1)
    );
    let spin = ui.ctx().input(|i| i.time) as f32 * 4.0;
    let arc: Vec<_> = (0..=24)
        .map(|i| {
            let a = spin + i as f32 / 24.0 * 5.2;
            pos2(left + 7.0, y + 10.5) + 5.25 * egui::vec2(a.cos(), a.sin())
        })
        .collect();
    p.add(egui::Shape::line(arc, Stroke::new(1.4, COPPER)));
    let caps = sans(12.0, 400.0).spaced(0.08);
    caps.line(&p, &turn, pos2(left + 22.0, y), Side::Left, 21.0, COPPER);
    let button = Rect::from_min_size(pos2(right - 128.0, y), vec2(128.0, 32.0));
    let resp = super::home::clickable(ui, button, "Watch waterfall", WidgetType::Button);
    let fill = if resp.hovered() { RAISED } else { WORKSHOP };
    face::boxed(&p, button, 16.0, fill, EDGE);
    let at = pos2(button.center().x, button.top() + 5.5);
    sans(12.0, 500.0).line(&p, "Watch waterfall", at, Side::Center, 21.0, BONE);
    let title = headline(app, stage);
    let at = pos2(left, y + 25.0);
    let room = inner - if stacked { 0.0 } else { 144.0 };
    serif(34.0, 500.0)
        .spaced(-0.02)
        .fit(&p, &title, at, Side::Left, 40.0, BONE, room);
    y += 85.0;

    let area = Rect::from_min_size(pos2(left, y), vec2(inner, 72.0));
    track(ui, app, stage, area);
    y += 92.0;

    // The newest lines, the last one brightest.
    let log_w = if stacked {
        inner
    } else {
        (inner - 16.0) * 1.55 / 2.55
    };
    let log = Rect::from_min_size(pos2(left, y), vec2(log_w, log_h));
    face::boxed(
        &p,
        log,
        14.0,
        Color32::from_rgb(0x0f, 0x14, 0x11),
        Color32::from_rgb(0x2e, 0x38, 0x30),
    );
    let shades = [BONE, Color32::from_rgb(0xe6, 0xe9, 0xe2), NAV, FAINT];
    for (i, line) in lines.iter().enumerate() {
        let color = shades[(lines.len() - 1 - i).min(3)];
        let at = pos2(log.left() + 17.0, log.top() + 13.0 + 24.0 * i as f32);
        let line = super::one_line(line, 160);
        mono(12.0).fit(&p, &line, at, Side::Left, 18.0, color, log_w - 34.0);
    }

    let (x, top, tiles_w) = if stacked {
        (left, y + log_h + 16.0, inner)
    } else {
        (log.right() + 16.0, y, inner - log_w - 16.0)
    };
    let secs = elapsed.map_or("·".into(), |ms| format!("{:.1}", ms as f64 / 1000.0));
    let tiles = [
        (short(ops), "", "operations mapped", BONE),
        (requests.to_string(), "", "requests made", BONE),
        (secs, "s", "elapsed", COPPER),
    ];
    let tile_w = (tiles_w - 16.0) / 3.0;
    for (i, (value, unit, label, color)) in tiles.into_iter().enumerate() {
        let at = pos2(x + (tile_w + 8.0) * i as f32, top);
        let r = Rect::from_min_size(at, vec2(tile_w, tiles_h));
        p.rect_filled(r, CornerRadius::same(12), RAISED);
        let at = r.min + vec2(16.0, 12.0);
        let v = sans(30.0, 600.0).spaced(-0.02).tabular().fit(
            &p,
            &value,
            at,
            Side::Left,
            34.0,
            color,
            tile_w - 32.0,
        );
        let at = pos2(v.right() + 3.0, at.y + 5.0);
        sans(14.0, 500.0).line(&p, unit, at, Side::Left, 34.0, FAINT);
        let face = sans(12.0, 400.0);
        let g = face.wrap(&p, label, FAINT, tile_w - 32.0, 21.0, 2);
        face.place(&p, g, r.min + vec2(16.0, 48.0), Side::Left, 21.0, FAINT);
    }
    resp.clicked()
}

/// The headline names the site when the turn has said which.
fn headline(app: &App, stage: Stage) -> String {
    let site = app.chat.items.iter().rev().find_map(|i| match i {
        crate::state::Item::Tool(row)
            if matches!(
                row.tool.as_str(),
                "adapter_map" | "adapter_research" | "adapter_learn"
            ) =>
        {
            let v: serde_json::Value = serde_json::from_str(&row.args).ok()?;
            v["site"]
                .as_str()
                .or(v["name"].as_str())
                .map(str::to_string)
        }
        _ => None,
    });
    match (stage, site) {
        (Stage::Making, Some(s)) => format!("Making a tool for {s}"),
        (Stage::Checking, Some(s)) => format!("Checking it works on {s}"),
        _ => stage.headline().to_string(),
    }
}

/// The steps on a line: done ones ticked, with the time their calls took,
/// and the live one glowing.
fn track(ui: &egui::Ui, app: &App, stage: Stage, area: egui::Rect) {
    use super::face::{self, Side, sans};
    use crate::timeline::SpanKind;
    use egui::{Rect, pos2, vec2};
    let turn = app.chat.timeline.turns().saturating_sub(1);
    let spans = app.chat.timeline.of_turn(Some(turn));
    let of = |tools: &[&str]| {
        let mut calls = spans
            .iter()
            .filter(|s| s.kind == SpanKind::Tool && tools.contains(&s.label.as_str()))
            .peekable();
        calls.peek()?;
        Some(calls.filter_map(|s| s.ms).sum::<u64>())
    };
    let at = track_index(stage, of(TRACK[3].1).is_some());
    let p = ui.painter();
    let step = area.width() / TRACK.len() as f32;
    for (i, (name, tools)) in TRACK.iter().enumerate() {
        let x = area.left() + step * i as f32;
        let c = pos2(x + 14.0, area.top() + 14.0);
        let done = i < at;
        if i + 1 < TRACK.len() {
            let line =
                Rect::from_min_max(pos2(x + 36.0, c.y - 1.0), pos2(x + step - 8.0, c.y + 1.0));
            p.rect_filled(line, CornerRadius::same(1), if done { SAGE } else { EDGE });
        }
        if done {
            p.circle_filled(c, 14.0, SAGE);
            let tick = Rect::from_center_size(c, vec2(14.0, 14.0));
            face::art(ui, tick, face::TICK, WORKSHOP);
        } else if i == at {
            let dot = Rect::from_center_size(c, vec2(28.0, 28.0));
            face::shadow(ui, dot, 14.0, (0.0, 28.0, 4.0), COPPER.gamma_multiply(0.55));
            p.circle_filled(c, 20.0, COPPER.gamma_multiply(0.22));
            p.circle_filled(c, 14.0, COPPER);
            p.circle_filled(c, 4.0, WORKSHOP);
        } else {
            p.circle_stroke(c, 13.0, Stroke::new(2.0, EDGE));
        }
        let (color, sub, under) = match of(tools) {
            _ if i > at => (FAINT, "waiting".into(), super::MUTED),
            _ if i == at => (COPPER, "now".into(), COPPER),
            Some(ms) => (SAGE, super::seconds(ms), FAINT),
            None => (SAGE, String::new(), FAINT),
        };
        let top = area.top() + 36.0;
        sans(13.0, 600.0).line(p, name, pos2(x, top), Side::Left, 18.0, color);
        let face = sans(13.0, 400.0).tabular();
        face.line(p, &sub, pos2(x, top + 18.0), Side::Left, 18.0, under);
    }
}

fn code_format(color: Color32) -> TextFormat {
    TextFormat {
        font_id: FontId::monospace(12.5),
        color,
        ..Default::default()
    }
}

const KEYWORDS: [&str; 21] = [
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in",
    "local", "nil", "not", "or", "repeat", "return", "then", "true", "while",
];

/// Lua in the design's colours: keywords copper, strings sage, comments
/// dim, numbers bone, `ops.` calls bold copper.
pub(crate) fn lua_job(src: &str) -> LayoutJob {
    let mut job = LayoutJob::default();
    let b = src.as_bytes();
    let mut i = 0;
    let push = |job: &mut LayoutJob, s: &str, c: Color32| job.append(s, 0.0, code_format(c));
    while i < b.len() {
        let rest = &src[i..];
        if rest.starts_with("--") {
            let n = rest.find('\n').unwrap_or(rest.len());
            push(&mut job, &rest[..n], DIM);
            i += n;
        } else if b[i] == b'"' || b[i] == b'\'' {
            let q = b[i];
            let mut j = i + 1;
            while j < b.len() && b[j] != q && b[j] != b'\n' {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            let j = (j + 1).min(b.len());
            push(&mut job, &src[i..j], SAGE);
            i = j;
        } else if b[i].is_ascii_digit() {
            let n = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
                .unwrap_or(rest.len());
            push(&mut job, &rest[..n], BONE);
            i += n;
        } else if b[i].is_ascii_alphabetic() || b[i] == b'_' {
            let n = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            let word = &rest[..n];
            let color = if KEYWORDS.contains(&word) {
                COPPER
            } else if word == "ops" || word == "args" {
                Color32::from_rgb(0xf6, 0xb0, 0x8a)
            } else {
                CODE_TEXT
            };
            push(&mut job, word, color);
            i += n;
        } else {
            let n = rest.chars().next().map_or(1, char::len_utf8);
            push(&mut job, &rest[..n], Color32::from_rgb(0xc9, 0xd1, 0xc6));
            i += n;
        }
    }
    job
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lua_colours_keep_every_character() {
        let src = "local r = ops.x{a = \"b\"} -- why\nreturn #r.body + 1";
        let job = lua_job(src);
        assert_eq!(job.text, src);
        let colour_of = |word: &str| {
            let at = src.find(word).unwrap();
            job.sections
                .iter()
                .find(|s| s.byte_range.start == egui::text::ByteIndex(at))
                .map(|s| s.format.color)
        };
        assert_eq!(colour_of("local"), Some(COPPER));
        assert_eq!(colour_of("\"b\""), Some(SAGE));
        assert_eq!(colour_of("-- why"), Some(DIM));
    }
}
