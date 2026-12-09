//! The app's three places, Ask, Tools and Sessions, and the build panel:
//! the moment thumbs makes a tool.  All of it reads [`Chat`]; nothing here
//! keeps state of its own beyond what the user picked.

use std::time::Duration;

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Layout, Margin, RichText, Sense, Stroke,
    TextFormat, text::LayoutJob,
};
use thumbs_proto::ClientMsg;

use super::{App, BONE, CODE_TEXT, COPPER, ERR, short};
use crate::state::Stage;

/// The workshop: the dark of the sidebar and the build panel.
pub(crate) const WORKSHOP: Color32 = Color32::from_rgb(0x17, 0x1d, 0x1a);
pub(crate) const RAISED: Color32 = Color32::from_rgb(0x22, 0x2b, 0x25);
const SAGE: Color32 = Color32::from_rgb(0xa7, 0xc6, 0xa0);
const DIM: Color32 = Color32::from_rgb(0x8a, 0x96, 0x8b);
/// A place's name when it isn't the one open, and the counts beside it.
const NAV: Color32 = Color32::from_rgb(0xc9, 0xd0, 0xc6);
const FAINT: Color32 = Color32::from_rgb(0xa8, 0xb2, 0xa8);

/// The mark: a copper wrench on a raised tile.
fn mark(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(28.0, 28.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(
        r,
        CornerRadius::same(8),
        Color32::from_rgb(0x2e, 0x38, 0x30),
    );
    let s = r.width() / 24.0;
    let at = |x: f32, y: f32| r.min + egui::vec2(x * s, y * s);
    let stroke = Stroke::new(2.6 * s, COPPER);
    p.line_segment([at(7.5, 16.5), at(12.8, 11.2)], stroke);
    p.circle_stroke(at(15.0, 9.0), 2.6 * s, Stroke::new(2.2 * s, COPPER));
}

/// Each place's line icon, 16 px, in `color`.
fn icon(p: &egui::Painter, view: View, c: egui::Pos2, color: Color32) {
    let s = 16.0 / 24.0;
    let at = |x: f32, y: f32| c + egui::vec2((x - 12.0) * s, (y - 12.0) * s);
    let stroke = Stroke::new(1.6, color);
    match view {
        View::Ask => {
            let pts = vec![
                at(4.0, 5.0),
                at(20.0, 5.0),
                at(20.0, 16.0),
                at(9.0, 16.0),
                at(4.0, 20.0),
                at(4.0, 5.0),
            ];
            p.add(egui::Shape::line(pts, stroke));
        }
        View::Tools => {
            p.line_segment([at(5.0, 19.0), at(11.5, 12.5)], stroke);
            p.circle_stroke(at(15.0, 9.0), 4.0 * s * 1.2, stroke);
        }
        View::Sessions => {
            p.line_segment([at(4.0, 6.0), at(14.0, 6.0)], stroke);
            p.line_segment([at(4.0, 12.0), at(20.0, 12.0)], stroke);
            p.line_segment([at(4.0, 18.0), at(11.0, 18.0)], stroke);
        }
    }
}

/// Where the window is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum View {
    #[default]
    Ask,
    Tools,
    Sessions,
}

/// The build panel's track, in order.
const TRACK: [&str; 5] = ["Find", "Connect", "Sign in", "Check", "Save"];

fn track_index(stage: Stage) -> usize {
    match stage {
        Stage::Finding => 0,
        Stage::Making => 1,
        Stage::SigningIn => 2,
        Stage::Checking => 3,
        Stage::Ready => 4,
        Stage::Using => 5,
    }
}

impl App {
    /// The dark rail: the wordmark, the three places and the node.
    pub(super) fn sidebar(&mut self, ui: &mut egui::Ui) {
        // The mark and the wordmark.
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            mark(ui);
            ui.add_space(2.0);
            ui.label(
                RichText::new("thumbs")
                    .font(super::serif(ui, 22.0))
                    .color(BONE),
            );
        });
        ui.add_space(22.0);
        let saved = self
            .chat
            .tools
            .iter()
            .filter(|t| super::tools::is_saved(t))
            .count();
        let sessions = {
            let open = &self.chat.session;
            let listed = self.chat.sessions.iter().any(|s| &s.id == open);
            self.chat.sessions.len() + usize::from(!open.is_empty() && !listed)
        };
        let tools = self.chat.tools.len();
        let places = [
            (View::Ask, "Ask", String::new()),
            (
                View::Tools,
                "Tools",
                match (tools, saved) {
                    (0, _) => String::new(),
                    _ => tools.to_string(),
                },
            ),
            (View::Sessions, "Sessions", sessions.to_string()),
        ];
        ui.spacing_mut().item_spacing.y = 2.0;
        for (view, name, count) in places {
            let on = self.view == view;
            let w = ui.available_width();
            let (r, resp) = ui.allocate_exact_size(egui::vec2(w, 36.0), Sense::click());
            let p = ui.painter();
            if on {
                p.rect_filled(r, CornerRadius::same(8), RAISED);
                let bar = egui::Rect::from_min_size(
                    egui::pos2(r.left(), r.center().y - 8.0),
                    egui::vec2(3.0, 16.0),
                );
                p.rect_filled(bar, CornerRadius::same(2), COPPER);
            } else if resp.hovered() {
                p.rect_filled(
                    r,
                    CornerRadius::same(8),
                    Color32::from_rgb(0x1d, 0x24, 0x20),
                );
            }
            let color = if on { BONE } else { NAV };
            icon(p, view, egui::pos2(r.left() + 20.0, r.center().y), color);
            p.text(
                egui::pos2(r.left() + 38.0, r.center().y),
                Align2::LEFT_CENTER,
                name,
                FontId::proportional(13.0),
                color,
            );
            p.text(
                egui::pos2(r.right() - 12.0, r.center().y),
                Align2::RIGHT_CENTER,
                count,
                FontId::proportional(12.0),
                FAINT,
            );
            if resp.clicked() {
                self.go(view);
            }
        }
        // Where the node is, how it's connected, and the model.
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            let model = if self.chat.model.is_empty() {
                "no model yet".to_string()
            } else {
                self.chat.model.clone()
            };
            ui.horizontal(|ui| {
                ui.add_space(28.0);
                let line = ui
                    .add(
                        egui::Label::new(
                            RichText::new(model)
                                .font(FontId::monospace(11.0))
                                .color(FAINT),
                        )
                        .sense(Sense::click()),
                    )
                    .on_hover_text("Change the model");
                if line.clicked() {
                    self.change_model();
                }
            });
            ui.horizontal(|ui| {
                ui.add_space(28.0);
                let state = if self.chat.connected {
                    "connected"
                } else {
                    "connecting…"
                };
                ui.label(RichText::new(state).size(12.0).color(FAINT));
            });
            let (r, dot) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 18.0), Sense::hover());
            let color = if self.chat.connected { SAGE } else { ERR };
            let c = egui::pos2(r.left() + 16.0, r.center().y);
            let p = ui.painter();
            p.circle_filled(c, 7.0, color.gamma_multiply(0.18));
            p.circle_filled(c, 4.0, color);
            let local = super::super::launch::host_port(&self.url)
                .is_some_and(|h| h.starts_with("127.0.0.1") || h.starts_with("localhost"));
            p.text(
                egui::pos2(r.left() + 28.0, r.center().y),
                Align2::LEFT_CENTER,
                if local {
                    "Node on this Mac"
                } else {
                    "Remote node"
                },
                FontId::proportional(12.0),
                BONE,
            );
            dot.on_hover_text(format!("{} ({})", self.status, self.url));
            let line = ui.available_rect_before_wrap().bottom();
            ui.painter().hline(
                ui.max_rect().x_range(),
                line - 8.0,
                Stroke::new(1.0, Color32::from_rgb(0x2e, 0x38, 0x30)),
            );
        });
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
/// stage track, the newest real lines, and what it has done so far.
pub(super) fn build_panel(ui: &mut egui::Ui, app: &App, stage: Stage) {
    let (ops, requests, started) = app.chat.build_counts();
    let ticker = app.chat.ticker(4);
    let elapsed = started.map(|s| (now_ms() - s).max(0) as u64);
    ui.ctx().request_repaint_after(Duration::from_millis(100));
    egui::Frame::new()
        .fill(WORKSHOP)
        .corner_radius(CornerRadius::same(22))
        .inner_margin(Margin::symmetric(24, 18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("BUILDING A TOOL")
                    .size(11.0)
                    .strong()
                    .color(COPPER),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(20.0).color(COPPER));
                ui.label(
                    RichText::new(headline(app, stage))
                        .size(24.0)
                        .strong()
                        .color(BONE),
                );
            });
            ui.add_space(12.0);
            track(ui, track_index(stage));
            ui.add_space(12.0);
            let n = ticker.len();
            for (i, line) in ticker.iter().enumerate() {
                let newest = i + 1 == n;
                let color = if newest { BONE } else { DIM };
                ui.label(
                    RichText::new(super::one_line(line, 110))
                        .font(FontId::monospace(12.5))
                        .color(color),
                );
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                counter(ui, &short(ops), "operations mapped");
                ui.add_space(28.0);
                counter(ui, &requests.to_string(), "requests");
                ui.add_space(28.0);
                let t = elapsed.map_or("·".to_string(), |ms| {
                    format!("{:.1} s", ms as f64 / 1000.0)
                });
                counter(ui, &t, "elapsed");
            });
        });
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

/// Five steps on a line: done ones ticked, the live one glowing.
fn track(ui: &mut egui::Ui, at: usize) {
    let w = ui.available_width().min(720.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 44.0), Sense::hover());
    let p = ui.painter();
    let step = w / TRACK.len() as f32;
    let y = rect.top() + 12.0;
    let pulse = (ui.ctx().input(|i| i.time) * 3.0).sin() as f32 * 0.5 + 0.5;
    for (i, name) in TRACK.iter().enumerate() {
        let x = rect.left() + step * (i as f32 + 0.5);
        if i + 1 < TRACK.len() {
            let color = if i < at { SAGE } else { RAISED };
            p.line_segment(
                [egui::pos2(x + 10.0, y), egui::pos2(x + step - 10.0, y)],
                Stroke::new(2.0, color),
            );
        }
        let c = egui::pos2(x, y);
        if i < at {
            p.circle_filled(c, 8.0, SAGE);
            p.text(
                c,
                Align2::CENTER_CENTER,
                "\u{2713}",
                FontId::proportional(11.0),
                WORKSHOP,
            );
        } else if i == at {
            p.circle_filled(c, 8.0 + 4.0 * pulse, COPPER.gamma_multiply(0.25));
            p.circle_filled(c, 8.0, COPPER);
        } else {
            p.circle_stroke(c, 7.0, Stroke::new(1.5, DIM));
        }
        let color = if i == at {
            BONE
        } else if i < at {
            SAGE
        } else {
            DIM
        };
        p.text(
            egui::pos2(x, rect.bottom() - 6.0),
            Align2::CENTER_BOTTOM,
            *name,
            FontId::proportional(12.0),
            color,
        );
    }
}

fn counter(ui: &mut egui::Ui, value: &str, label: &str) {
    ui.vertical(|ui| {
        ui.label(RichText::new(value).size(22.0).strong().color(COPPER));
        ui.label(RichText::new(label).small().color(DIM));
    });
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
