//! Home: the question, the tools thumbs has kept and the sessions it has
//! had.  It's where Ask opens, laid out as the design's app shell board.

use eframe::egui::{self, Color32, Pos2, Rect, ScrollArea, Sense, Stroke, WidgetInfo, WidgetType};
use thumbs_proto::{ClientMsg, SessionInfo, SessionState};

use super::face::{Side, boxed, mono, sans, serif};
use super::sessions::{clock_len, plural};
use super::{ACCENT, App, BORDER, COPPER, MUTED, TEXT, tools};
use crate::timeline::epoch_ms;

pub(crate) const FIELD_LINE: Color32 = Color32::from_rgb(0xc9, 0xcf, 0xc3);
const COLUMN: f32 = 720.0;
const GAP: f32 = 32.0;
/// The line height everything inherits.
const LH: f32 = 21.0;
/// A section heading: its two texts share a baseline.
const HEAD: f32 = 21.5;
const CARDS: usize = 4;

/// A tool's card: its site, name and numbers, and the tool it opens.
/// The last one, with no tool, invites a question instead.
struct Card {
    site: String,
    title: String,
    sub: String,
    tool: Option<String>,
}

impl App {
    /// Whether Ask shows home: until something is asked, or on request.
    pub(super) fn at_home(&self) -> bool {
        (self.home || self.chat.items.is_empty()) && !self.chat.busy()
    }

    /// Opens a session's conversation.
    pub(super) fn open_session(&mut self, id: &str) {
        if id != self.chat.session {
            self.chat.reset(id);
            self.conn.switch(id.to_string());
            self.turn_pick = None;
            self.goal_pick = None;
        }
        self.home = false;
        self.view = super::View::Ask;
    }

    /// Sessions a person started, the latest used first.
    pub(super) fn recent(&self) -> Vec<SessionInfo> {
        let mut all: Vec<SessionInfo> = self
            .chat
            .sessions
            .iter()
            .filter(|s| s.parent.is_none() && s.work.asked.is_some())
            .cloned()
            .collect();
        all.sort_by(|a, b| b.work.at.cmp(&a.work.at));
        all
    }

    fn cards(&mut self) -> Vec<Card> {
        let mut saved: Vec<_> = self
            .chat
            .tools
            .iter()
            .filter(|t| tools::is_saved(t))
            .map(|t| (t.name.clone(), tools::group_of(t), tools::title_of(t)))
            .collect();
        // Each tool's calls, asked for once.
        for (name, ..) in &saved {
            if self.asked_runs.insert(name.clone()) {
                self.conn.send(ClientMsg::ToolSource { name: name.clone() });
            }
        }
        let times = |name: &str| -> Vec<u64> {
            let mut ms: Vec<u64> = tools::durations(self, name)
                .iter()
                .map(|(_, ms, _)| *ms)
                .collect();
            ms.sort_unstable();
            ms
        };
        saved.sort_by_cached_key(|(name, ..)| (std::cmp::Reverse(times(name).len()), name.clone()));
        let mut cards: Vec<Card> = saved
            .into_iter()
            .take(CARDS)
            .map(|(name, site, title)| {
                let ms = times(&name);
                let sub = match ms.get(ms.len() / 2) {
                    Some(mid) => format!(
                        "{} · median {}",
                        plural(ms.len(), "call"),
                        super::seconds(*mid)
                    ),
                    None => "not run yet".into(),
                };
                Card {
                    site,
                    title,
                    sub,
                    tool: Some(name),
                }
            })
            .collect();
        if cards.len() < CARDS {
            cards.push(Card {
                site: "Any site".into(),
                title: "Ask, and it's made".into(),
                sub: "API or not".into(),
                tool: None,
            });
        }
        cards
    }

    pub(super) fn home(&mut self, ui: &mut egui::Ui) {
        let full = ui.available_rect_before_wrap();
        let w = (full.width() - 80.0).clamp(200.0, COLUMN);
        let across = if w >= 560.0 { CARDS } else { 2 };
        let card_w = (w - 12.0 * (across - 1) as f32) / across as f32;
        let cards = self.cards();
        let recent: Vec<SessionInfo> = self.recent().into_iter().take(3).collect();

        let p = ui.painter().clone();
        let inner = card_w - 34.0;
        let title = sans(15.0, 600.0);
        let small = sans(12.0, 400.0).tabular();
        let heights: Vec<f32> = cards
            .chunks(across)
            .map(|row| {
                row.iter()
                    .map(|c| {
                        let t = title.wrap(&p, &c.title, TEXT, inner, 20.0, 2).rows.len();
                        let s = small.wrap(&p, &c.sub, MUTED, inner, LH, 2).rows.len();
                        30.0 + LH + 4.0 + 20.0 * t as f32 + 4.0 + LH * s as f32
                    })
                    .fold(0.0, f32::max)
            })
            .collect();
        let cards_h = heights.iter().sum::<f32>() + 12.0 * (heights.len() - 1) as f32;
        let pill = self.pill_height(ui, w, true);
        let sessions_h = if recent.is_empty() {
            0.0
        } else {
            GAP + HEAD + 5.0 + 46.0 * recent.len() as f32
        };
        let total = 76.0 + GAP + pill + GAP + HEAD + 12.0 + cards_h + sessions_h;

        ScrollArea::vertical()
            .id_salt("home")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let room = full.height().max(total + 72.0);
                let (area, _) =
                    ui.allocate_exact_size(egui::vec2(full.width(), room), Sense::hover());
                let left = area.center().x - w / 2.0;
                let mut y = area.top() + 40.0 + (room - 72.0 - total) / 2.0;
                let p = ui.painter().clone();
                let mid = area.center().x;

                serif(40.0, 500.0).spaced(-0.02).line(
                    &p,
                    "Ask for the outcome.",
                    egui::pos2(mid, y),
                    Side::Center,
                    46.0,
                    TEXT,
                );
                let sub = if w >= 540.0 {
                    "Any site, any API. If thumbs has no tool for it, it makes one, and keeps it."
                } else {
                    "Any site, any API."
                };
                sans(16.0, 400.0).line(
                    &p,
                    sub,
                    egui::pos2(mid, y + 54.0),
                    Side::Center,
                    22.0,
                    MUTED,
                );
                y += 76.0 + GAP;

                let rect = Rect::from_min_size(egui::pos2(left, y), egui::vec2(w, pill));
                self.composer(ui, rect, true);
                y += pill + GAP;

                let all = format!("All {} in Tools", self.chat.tools.len());
                if heading(ui, egui::pos2(left, y), w, "YOUR TOOLS", &all) {
                    self.go(super::View::Tools);
                }
                y += HEAD + 12.0;
                let mut open = None;
                for (row, h) in cards.chunks(across).zip(&heights) {
                    for (i, c) in row.iter().enumerate() {
                        let r = Rect::from_min_size(
                            egui::pos2(left + (card_w + 12.0) * i as f32, y),
                            egui::vec2(card_w, *h),
                        );
                        if card(ui, r, c) {
                            open = c.tool.clone();
                        }
                    }
                    y += h + 12.0;
                }
                y -= 12.0;
                if let Some(name) = open {
                    self.pick_tool(name);
                    self.go(super::View::Tools);
                }

                if recent.is_empty() {
                    return;
                }
                y += GAP;
                let at = egui::pos2(left, y);
                if heading(ui, at, w, "RECENT SESSIONS", "Open Sessions") {
                    self.go(super::View::Sessions);
                }
                rule(&p, left, w, y + HEAD + 4.0);
                y += HEAD + 9.0;
                let now = now_ms();
                for s in &recent {
                    let r = Rect::from_min_size(egui::pos2(left, y), egui::vec2(w, 42.0));
                    if session(ui, r, s, now, self.chat.offset) {
                        self.open_session(&s.id);
                    }
                    y += 46.0;
                }
            });
    }
}

/// A section's name, and on the right a link to the rest of it.
fn heading(ui: &mut egui::Ui, at: Pos2, w: f32, name: &str, link: &str) -> bool {
    let p = ui.painter().clone();
    let face = sans(12.0, 400.0).spaced(0.06);
    // The two share a baseline, which the larger text's line box sets.
    face.line(&p, name, at + egui::vec2(0.0, 0.5), Side::Left, LH, MUTED);
    let face = sans(13.0, 500.0).underlined();
    let lw = face.width(&p, link);
    let r = Rect::from_min_size(egui::pos2(at.x + w - lw, at.y), egui::vec2(lw, LH));
    let resp = clickable(ui, r, link, WidgetType::Link);
    let color = if resp.hovered() { TEXT } else { ACCENT };
    let right = egui::pos2(at.x + w, at.y);
    face.line(&p, link, right, Side::Right, LH, color);
    resp.clicked()
}

pub(super) fn clickable(ui: &egui::Ui, r: Rect, label: &str, kind: WidgetType) -> egui::Response {
    let id = ui
        .id()
        .with(("click", label, r.min.x as i32, r.min.y as i32));
    let resp = ui.interact(r, id, Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(kind, true, label));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn rule(p: &egui::Painter, left: f32, w: f32, y: f32) {
    p.rect_filled(
        Rect::from_min_size(egui::pos2(left, y), egui::vec2(w, 1.0)),
        0.0,
        BORDER,
    );
}

fn card(ui: &mut egui::Ui, r: Rect, c: &Card) -> bool {
    let p = ui.painter().clone();
    let resp = c
        .tool
        .as_ref()
        .map(|_| clickable(ui, r, &c.title, WidgetType::Button));
    match &resp {
        Some(resp) => {
            let line = if resp.hovered() { FIELD_LINE } else { BORDER };
            boxed(&p, r, 14.0, Color32::WHITE, line);
        }
        None => dashed(&p, r),
    }
    let left = r.left() + 17.0;
    let inner = r.width() - 34.0;
    let mut y = r.top() + 15.0;
    let small = sans(12.0, 400.0).tabular();
    let mut x = left;
    if c.tool.is_some() {
        p.circle_filled(egui::pos2(left + 3.0, y + LH / 2.0), 3.0, COPPER);
        x += 12.0;
    }
    let width = inner - (x - left);
    small.fit(&p, &c.site, egui::pos2(x, y), Side::Left, LH, MUTED, width);
    y += LH + 4.0;
    let face = sans(15.0, 600.0);
    let g = face.wrap(&p, &c.title, TEXT, inner, 20.0, 2);
    let rows = g.rows.len() as f32;
    face.place(&p, g, egui::pos2(left, y), Side::Left, 20.0, TEXT);
    y += rows * 20.0 + 4.0;
    let g = small.wrap(&p, &c.sub, MUTED, inner, LH, 2);
    small.place(&p, g, egui::pos2(left, y), Side::Left, LH, MUTED);
    resp.is_some_and(|r| r.clicked())
}

/// The outline of a card for a tool that isn't made yet.
fn dashed(p: &egui::Painter, r: Rect) {
    let r = r.shrink(0.5);
    let radius = 13.5;
    let mut path = Vec::new();
    for (c, from) in [
        (egui::pos2(r.right() - radius, r.top() + radius), -90.0_f32),
        (egui::pos2(r.right() - radius, r.bottom() - radius), 0.0),
        (egui::pos2(r.left() + radius, r.bottom() - radius), 90.0),
        (egui::pos2(r.left() + radius, r.top() + radius), 180.0),
    ] {
        for i in 0..=8 {
            let a = (from + 90.0 * i as f32 / 8.0).to_radians();
            path.push(c + radius * egui::vec2(a.cos(), a.sin()));
        }
    }
    path.push(path[0]);
    p.extend(egui::Shape::dashed_line(
        &path,
        Stroke::new(1.0, FIELD_LINE),
        3.0,
        3.0,
    ));
}

fn session(ui: &mut egui::Ui, r: Rect, s: &SessionInfo, now: i64, offset: i64) -> bool {
    let p = ui.painter().clone();
    let asked = s.work.asked.as_deref().unwrap_or_default();
    let resp = clickable(ui, r, asked, WidgetType::Button);
    let y = r.top() + 10.0;
    let face = sans(13.0, 400.0);
    face.line(
        &p,
        &ago(&s.work.at, now, offset),
        egui::pos2(r.right(), y),
        Side::Right,
        LH,
        MUTED,
    );
    let right = r.right() - 72.0 - 12.0;
    let took = if s.state == SessionState::Working {
        "working".to_string()
    } else {
        let turns = plural(s.work.turns as usize, "turn");
        format!("{turns} · {}", clock_len(s.work.ms))
    };
    let t = face
        .tabular()
        .line(&p, &took, egui::pos2(right, y), Side::Right, LH, MUTED);
    let name = egui::pos2(r.left(), y);
    mono(12.0).fit(&p, &s.id, name, Side::Left, LH, MUTED, 120.0);
    let x = r.left() + 132.0;
    let color = if resp.hovered() { ACCENT } else { TEXT };
    let width = (t.left() - 12.0 - x).max(0.0);
    face.fit(&p, asked, egui::pos2(x, y), Side::Left, LH, color, width);
    rule(&p, r.left(), r.width(), r.bottom() - 1.0);
    resp.clicked()
}

pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// When something last happened: 2 min ago, Yesterday, Dec 5.
pub(super) fn ago(at: &str, now: i64, offset: i64) -> String {
    let Some(then) = epoch_ms(at) else {
        return String::new();
    };
    let day = |ms: i64| (ms + offset * 1000).div_euclid(86_400_000);
    let mins = (now - then).max(0) / 60_000;
    match day(now) - day(then) {
        ..=0 if mins < 1 => "just now".into(),
        ..=0 if mins < 60 => format!("{mins} min ago"),
        ..=0 => format!("{} h ago", mins / 60),
        1 => "Yesterday".into(),
        _ => {
            const MONTHS: [&str; 12] = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ];
            // Civil date from a day number (Hinnant).
            let z = day(then) + 719_468;
            let doe = z.rem_euclid(146_097);
            let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 2 } else { mp - 10 };
            format!("{} {d}", MONTHS[m as usize])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_read_as_the_design_writes_them() {
        let now = epoch_ms("2026-12-07T12:00:00.000Z").unwrap();
        let ago = |at: &str| ago(at, now, 0);
        assert_eq!(ago("2026-12-07T11:59:40.000Z"), "just now");
        assert_eq!(ago("2026-12-07T11:57:30.000Z"), "2 min ago");
        assert_eq!(ago("2026-12-07T09:00:00.000Z"), "3 h ago");
        assert_eq!(ago("2026-12-06T23:00:00.000Z"), "Yesterday");
        assert_eq!(ago("2026-12-05T10:00:00.000Z"), "Dec 5");
        assert_eq!(ago("2026-02-28T10:00:00.000Z"), "Feb 28");
        assert_eq!(ago(""), "");
    }
}
