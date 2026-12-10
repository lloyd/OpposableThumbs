//! Sessions: every session the node has, and for the one open, where its
//! time went: roll-up tiles, a waterfall of a turn with a card for each
//! span under the pointer, and each tool added up.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Margin, RichText, ScrollArea, Sense, Stroke,
    StrokeKind, epaint::Shadow, text::LayoutJob,
};
use thumbs_proto::{SessionInfo, SessionState};

use super::{ACCENT, App, BONE, BORDER, COPPER, ERR, MUTED, OK, TEXT, seconds, serif};
use crate::state::Item;
use crate::timeline::{Span, SpanKind, epoch_ms, request_parts};

const PARCHMENT: Color32 = Color32::from_rgb(0xef, 0xeb, 0xe1);
const FIELD_LINE: Color32 = Color32::from_rgb(0xc9, 0xcf, 0xc3);
const GRID: Color32 = Color32::from_rgb(0xe6, 0xe2, 0xd7);
const SAGE: Color32 = Color32::from_rgb(0xa7, 0xc6, 0xa0);
const WORKSHOP: Color32 = Color32::from_rgb(0x17, 0x1d, 0x1a);
const FAINT: Color32 = Color32::from_rgb(0xa8, 0xb2, 0xa8);
const TIP_LINE: Color32 = Color32::from_rgb(0x3a, 0x47, 0x3d);
/// A failed span's pill on the dark card.
const FAIL_PILL: Color32 = Color32::from_rgb(0xe8, 0xa0, 0x96);

/// The waterfall's label column and row height.
const LABEL_W: f32 = 220.0;
const ROW: f32 = 22.0;
/// The most rows one waterfall draws.
const MOST_ROWS: usize = 400;

/// Which span the pointer is on, and where its card was last drawn, so
/// the card stays while the pointer moves onto it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Hover {
    pub row: Option<usize>,
    pub card: Option<egui::Rect>,
    /// Keeps the card up whatever the pointer does: for renders.
    pub pin: bool,
}

pub(crate) fn hover_id() -> egui::Id {
    egui::Id::new("waterfall_hover")
}

impl App {
    pub(super) fn sessions_view(&mut self, ui: &mut egui::Ui) {
        let full = ui.available_rect_before_wrap();
        if full.width() - 248.0 < super::DETAIL_MIN {
            let pane = full.shrink2(egui::vec2(20.0, 16.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(pane), |ui| {
                if self.pane_detail {
                    if super::back_link(ui, "All sessions") {
                        self.pane_detail = false;
                    }
                    self.session_detail(ui);
                } else {
                    self.session_list(ui);
                }
            });
            ui.allocate_rect(full, Sense::hover());
            return;
        }
        let list = egui::Rect::from_min_size(full.min, egui::vec2(248.0, full.height()));
        ui.painter()
            .rect_filled(list, CornerRadius::ZERO, PARCHMENT);
        ui.painter()
            .vline(list.right(), list.y_range(), Stroke::new(1.0, BORDER));
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(list.shrink2(egui::vec2(12.0, 16.0))),
            |ui| self.session_list(ui),
        );
        let detail = egui::Rect::from_min_max(egui::pos2(list.right() + 1.0, full.top()), full.max);
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(detail.shrink2(egui::vec2(24.0, 18.0))),
            |ui| self.session_detail(ui),
        );
        ui.allocate_rect(full, Sense::hover());
    }

    fn session_list(&mut self, ui: &mut egui::Ui) {
        let sessions = self.listed_sessions();
        let w = ui.available_width();
        let (head, _) = ui.allocate_exact_size(egui::vec2(w, 30.0), Sense::hover());
        let p = ui.painter();
        p.text(
            egui::pos2(head.left() + 8.0, head.top() + 10.0),
            Align2::LEFT_CENTER,
            "Sessions",
            FontId::proportional(15.0),
            TEXT,
        );
        p.text(
            egui::pos2(head.right() - 8.0, head.top() + 10.0),
            Align2::RIGHT_CENTER,
            sessions.len().to_string(),
            FontId::proportional(12.0),
            MUTED,
        );
        let mut picked = None;
        let mut clicked = false;
        let mut goal_picked: Option<(String, (usize, usize))> = None;
        let now = now_ms();
        let today = day_of(now_ms(), self.chat.offset);
        ScrollArea::vertical()
            .id_salt("session_list")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let mut last_heading = None;
                for s in &sessions {
                    if s.parent.is_none() {
                        let heading = day_heading(&s.created_at, today, self.chat.offset);
                        if last_heading.as_deref() != Some(heading) {
                            let gap = if last_heading.is_none() { 6.0 } else { 10.0 };
                            ui.add_space(gap - 2.0);
                            ui.horizontal(|ui| {
                                ui.add_space(10.0);
                                ui.label(RichText::new(spaced(heading)).size(11.0).color(MUTED));
                            });
                            last_heading = Some(heading.to_string());
                        }
                    }
                    // A session the node named goals for lists each goal,
                    // newest first: what was wanted, when, and what it took.
                    if !s.work.goals.is_empty() {
                        let goals = &s.work.goals;
                        for (i, g) in goals.iter().enumerate().rev() {
                            let a = g.first_turn as usize;
                            let b = goals
                                .get(i + 1)
                                .map_or(usize::MAX, |n| n.first_turn as usize);
                            let on = s.id == self.chat.session && self.goal_pick == Some((a, b));
                            let ago = crate::timeline::epoch_ms(&g.at)
                                .map(|t| ago(now - t))
                                .unwrap_or_default();
                            let sub = format!(
                                "{ago} · {} · {}",
                                plural(g.turns as usize, "turn"),
                                clock_len(g.ms)
                            );
                            if session_row(ui, s, Some(&g.title), &sub, on) {
                                goal_picked = Some((s.id.clone(), (a, b)));
                            }
                        }
                        continue;
                    }
                    let on = s.id == self.chat.session;
                    let sub = self.session_sub(s, on);
                    if session_row(ui, s, None, &sub, on) {
                        clicked = true;
                        if !on {
                            picked = Some(s.id.clone());
                        }
                    }
                }
            });
        if clicked {
            self.pane_detail = true;
        }
        if let Some(id) = picked {
            self.chat.reset(&id);
            self.conn.switch(id);
            self.turn_pick = None;
        }
        if let Some((id, goal)) = goal_picked {
            if id != self.chat.session {
                self.chat.reset(&id);
                self.conn.switch(id.clone());
            }
            self.turn_pick = None;
            self.goal_pick = Some(goal);
            self.pane_detail = true;
        }
    }

    /// The node's sessions, newest first, each one's helpers right under
    /// it.  The open one shows even before the node lists it.
    fn listed_sessions(&self) -> Vec<SessionInfo> {
        let mut all = self.chat.sessions.clone();
        if !self.chat.session.is_empty() && !all.iter().any(|s| s.id == self.chat.session) {
            all.push(SessionInfo {
                id: self.chat.session.clone(),
                cwd: String::new(),
                model: self.chat.model.clone(),
                state: if self.chat.busy() {
                    SessionState::Working
                } else {
                    SessionState::Idle
                },
                parent: None,
                name: None,
                created_at: String::new(),
                last_seq: 0,
                work: Default::default(),
            });
        }
        let known: Vec<String> = all.iter().map(|s| s.id.clone()).collect();
        let is_root = |s: &SessionInfo| s.parent.as_ref().is_none_or(|p| !known.contains(p));
        let newest = |a: &SessionInfo, b: &SessionInfo| b.created_at.cmp(&a.created_at);
        let mut roots: Vec<&SessionInfo> = all.iter().filter(|s| is_root(s)).collect();
        roots.sort_by(|a, b| newest(a, b));
        let mut out = Vec::new();
        for r in roots {
            out.push(r.clone());
            let mut kids: Vec<&SessionInfo> = all
                .iter()
                .filter(|s| !is_root(s) && s.parent.as_deref() == Some(&r.id))
                .collect();
            kids.sort_by(|a, b| a.created_at.cmp(&b.created_at));
            out.extend(kids.into_iter().cloned());
        }
        out
    }

    /// The line under a session's name: its turns and time for the open
    /// one, which is the one the app has events for; when it began for
    /// the rest.
    fn session_sub(&self, s: &SessionInfo, on: bool) -> String {
        if on {
            let turns = self.chat.timeline.turns();
            let wall = self.chat.timeline.rollup(None).wall_ms;
            if self.chat.busy() {
                return format!("{} · working", plural(turns, "turn"));
            }
            if turns > 0 {
                return format!("{} · {}", plural(turns, "turn"), clock_len(wall));
            }
        }
        let when = crate::clock::clock(&s.created_at, self.chat.offset);
        match (s.state, when) {
            (SessionState::Working, _) => "working".into(),
            (_, Some(t)) => format!("started {t}"),
            _ => short_model(&s.model),
        }
    }

    /// What the person asked to start turn `t`, counted from 0.
    fn question(&self, t: usize) -> Option<String> {
        self.chat
            .items
            .iter()
            .filter_map(|i| match i {
                Item::User {
                    text, tag: None, ..
                } => Some(text.clone()),
                _ => None,
            })
            .nth(t)
    }

    fn session_detail(&mut self, ui: &mut egui::Ui) {
        let tl = &self.chat.timeline;
        let turns = tl.turns();
        let turn = self.turn_pick.filter(|t| *t < turns);
        // A picked turn wins; else the goal picked from the list; else all.
        let goal = self.goal_pick.filter(|_| turn.is_none());
        let scope = match goal {
            Some((a, b)) => crate::timeline::Scope::Turns(a, b),
            None => turn.into(),
        };
        let r = tl.rollup(scope);
        let agents = tl
            .spans
            .iter()
            .filter(|s| s.kind == SpanKind::Agent)
            .count();
        let turn_ms: Vec<Option<u64>> = (0..turns)
            .map(|t| {
                tl.spans
                    .iter()
                    .find(|s| s.kind == SpanKind::Turn && s.turn == t)
                    .and_then(|s| s.ms)
            })
            .collect();
        let mut pick = None;
        ScrollArea::vertical()
            .id_salt("session_detail")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 14.0;
                // Header: what it is on the left, the turns on the right.
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 2.0);
                    // The goal's turns, or every turn; as buttons when they
                    // fit beside the title, else one menu.
                    let (lo, hi) = goal.map_or((0, turns), |(a, b)| (a.min(turns), b.min(turns)));
                    let full_w = turn_buttons_width(ui, &turn_ms[lo..hi]);
                    let fits = full_w + 420.0 <= ui.available_width();
                    let right_w = if fits { full_w } else { 190.0 };
                    let left_w = (ui.available_width() - right_w - 16.0).max(200.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(left_w, 52.0),
                        egui::Layout::bottom_up(egui::Align::Min),
                        |ui| {
                            let title = if r.wall_ms == 0 {
                                "Nothing has run yet".to_string()
                            } else {
                                format!("Where {} went", spoken_len(r.wall_ms))
                            };
                            // One line: a wrapped title climbs out of the header.
                            ui.add(
                                egui::Label::new(
                                    RichText::new(title).font(serif(ui, 26.0)).color(TEXT),
                                )
                                .truncate(),
                            );
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0;
                                ui.label(
                                    RichText::new(&self.chat.session)
                                        .font(FontId::monospace(12.0))
                                        .color(MUTED),
                                );
                                let mut bits = vec![plural(turns, "turn")];
                                if agents > 0 {
                                    bits.push(plural(agents, "subagent"));
                                }
                                if self.chat.busy() {
                                    bits.push("working".into());
                                }
                                ui.label(
                                    RichText::new(format!(" · {}", bits.join(" · ")))
                                        .size(12.0)
                                        .color(MUTED),
                                );
                            });
                        },
                    );
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), 52.0),
                        egui::Layout::right_to_left(egui::Align::Max),
                        |ui| {
                            let label = |t: usize| match turn_ms[t] {
                                Some(ms) => format!("Turn {} · {}", t + 1, seconds(ms)),
                                None => format!("Turn {} · running", t + 1),
                            };
                            let whole = if goal.is_some() {
                                "Whole goal"
                            } else {
                                "Whole session"
                            };
                            if fits {
                                for t in (lo..hi).rev() {
                                    if turn_button(ui, &label(t), turn == Some(t)) {
                                        pick = Some(Some(t));
                                    }
                                }
                                if turn_button(ui, whole, turn.is_none()) {
                                    pick = Some(None);
                                }
                            } else {
                                let shown = turn.map_or(whole.to_string(), label);
                                egui::ComboBox::from_id_salt("turn_pick")
                                    .selected_text(shown)
                                    .width(180.0)
                                    .show_ui(ui, |ui| {
                                        if ui.selectable_label(turn.is_none(), whole).clicked() {
                                            pick = Some(None);
                                        }
                                        for t in (lo..hi).rev() {
                                            if ui
                                                .selectable_label(turn == Some(t), label(t))
                                                .clicked()
                                            {
                                                pick = Some(Some(t));
                                            }
                                        }
                                    });
                            }
                        },
                    );
                });

                // The numbers.
                let (tin, tout, cached) = if r.tokens_in == 0 && turn.is_none() {
                    (self.chat.tokens_in, self.chat.tokens_out, self.chat.cached)
                } else {
                    (r.tokens_in, r.tokens_out, r.cached)
                };
                let (wv, wu) = num_unit(r.wall_ms);
                let (mv, mu) = num_unit(r.model_ms);
                let (tv, tu) = num_unit(r.tool_ms);
                let cache = (cached * 100)
                    .checked_div(tin)
                    .map_or_else(|| "—".into(), |pc| pc.to_string());
                let tiles = [
                    (wv, wu, "wall time".to_string(), TEXT),
                    (mv, mu, "model time".to_string(), TEXT),
                    (tv, tu, "tool time".to_string(), ACCENT),
                    (
                        super::short(tin).to_lowercase(),
                        "",
                        format!("in · out {}", super::short(tout).to_lowercase()),
                        TEXT,
                    ),
                    (cache, "%", "cache hit".to_string(), OK),
                    (r.tool_calls.to_string(), "", "tool calls".to_string(), TEXT),
                    (r.requests.to_string(), "", "requests".to_string(), TEXT),
                ];
                tile_row(ui, &tiles);

                // The waterfall.
                let spans = tl.of_turn(scope);
                let goal_title = goal.and_then(|(a, _)| {
                    self.chat
                        .goals
                        .iter()
                        .rev()
                        .find(|g| g.turn <= a)
                        .map(|g| g.title.clone())
                });
                let heading = match (turn, goal) {
                    (Some(t), _) => (format!("Turn {} waterfall", t + 1), self.question(t)),
                    (None, Some(_)) => ("Goal waterfall".to_string(), goal_title),
                    (None, None) => ("Session waterfall".to_string(), None),
                };
                card(
                    ui,
                    Margin {
                        left: 4,
                        right: 12,
                        top: 10,
                        bottom: 10,
                    },
                    |ui| {
                        if spans.is_empty() {
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.add_space(8.0);
                                ui.label(
                                    RichText::new("Nothing has run in this session yet.")
                                        .color(MUTED),
                                );
                            });
                        } else {
                            waterfall(ui, &spans, tl.last, turn.is_some(), &heading);
                        }
                    },
                );

                // Each tool, added up.
                let stats = tl.tool_stats(scope);
                if !stats.is_empty() {
                    let scope = match turn {
                        Some(t) => format!("Tool · turn {}", t + 1),
                        None => "Tool · whole session".into(),
                    };
                    card(ui, Margin::symmetric(8, 6), |ui| {
                        tool_table(ui, &scope, &stats)
                    });
                }
            });
        if let Some(p) = pick {
            self.turn_pick = p;
        }
    }
}

/// One session in the list: its name in mono and the line under it, the
/// open one on a white card, a helper hung off its parent with an elbow.
/// "14m ago" for a span of milliseconds.
fn ago(ms: i64) -> String {
    let m = ms.max(0) / 60_000;
    match m {
        0 => "just now".into(),
        1..=59 => format!("{m}m ago"),
        60..=1439 => format!("{}h ago", m / 60),
        _ => format!("{}d ago", m / 1440),
    }
}

fn session_row(
    ui: &mut egui::Ui,
    s: &SessionInfo,
    title: Option<&str>,
    sub: &str,
    on: bool,
) -> bool {
    let w = ui.available_width();
    let (r, resp) = ui.allocate_exact_size(egui::vec2(w, 49.0), Sense::click());
    let p = ui.painter();
    if on {
        p.rect(
            r,
            CornerRadius::same(8),
            Color32::WHITE,
            Stroke::new(1.0, BORDER),
            StrokeKind::Inside,
        );
    } else if resp.hovered() {
        p.rect_filled(r, CornerRadius::same(8), Color32::from_white_alpha(120));
    }
    let child = s.parent.is_some();
    let x = r.left() + if child { 28.0 } else { 10.0 };
    if child {
        let elbow = [
            egui::pos2(r.left() + 14.5, r.top()),
            egui::pos2(r.left() + 14.5, r.center().y - 4.0),
        ];
        p.line_segment(elbow, Stroke::new(1.0, FIELD_LINE));
        let curve = egui::epaint::CubicBezierShape::from_points_stroke(
            [
                egui::pos2(r.left() + 14.5, r.center().y - 4.0),
                egui::pos2(r.left() + 14.5, r.center().y - 0.5),
                egui::pos2(r.left() + 16.0, r.center().y - 0.5),
                egui::pos2(r.left() + 22.5, r.center().y - 0.5),
            ],
            false,
            Color32::TRANSPARENT,
            Stroke::new(1.0, FIELD_LINE),
        );
        p.add(curve);
    }
    // A goal reads as words; a session without one by its id.
    let (name, font) = match title {
        Some(t) => (t.to_string(), FontId::proportional(13.5)),
        None => (
            s.name.clone().unwrap_or_else(|| s.id.clone()),
            FontId::monospace(12.0),
        ),
    };
    let name = fit(ui, &name, &font, r.right() - 10.0 - x);
    p.text(
        egui::pos2(x, r.top() + 7.0),
        Align2::LEFT_TOP,
        name,
        font,
        TEXT,
    );
    let sub = fit(ui, sub, &FontId::proportional(12.0), r.right() - 10.0 - x);
    p.text(
        egui::pos2(x, r.top() + 26.0),
        Align2::LEFT_TOP,
        sub,
        FontId::proportional(12.0),
        MUTED,
    );
    resp.clicked()
}

fn turn_buttons_width(ui: &egui::Ui, turn_ms: &[Option<u64>]) -> f32 {
    let font = FontId::proportional(12.0);
    let mut w = text_w(ui, "Whole session", &font) + 24.0;
    for (t, ms) in turn_ms.iter().enumerate() {
        let label = match ms {
            Some(ms) => format!("Turn {} · {}", t + 1, seconds(*ms)),
            None => format!("Turn {} · running", t + 1),
        };
        w += text_w(ui, &label, &font) + 28.0;
    }
    w
}

/// A turn to show: outlined, or ink when it's the one shown.
fn turn_button(ui: &mut egui::Ui, label: &str, on: bool) -> bool {
    let font = FontId::proportional(12.0);
    let w = text_w(ui, label, &font) + 24.0;
    let (r, resp) = ui.allocate_exact_size(egui::vec2(w, 30.0), Sense::click());
    let p = ui.painter();
    if on {
        p.rect_filled(r, CornerRadius::same(8), TEXT);
    } else {
        let fill = if resp.hovered() {
            Color32::from_white_alpha(160)
        } else {
            Color32::TRANSPARENT
        };
        p.rect(
            r,
            CornerRadius::same(8),
            fill,
            Stroke::new(1.0, FIELD_LINE),
            StrokeKind::Inside,
        );
    }
    p.text(
        r.center(),
        Align2::CENTER_CENTER,
        label,
        font,
        if on { BONE } else { TEXT },
    );
    resp.clicked()
}

/// Seven tiles across: a number with its unit small beside it, and what
/// it counts under it.
fn tile_row(ui: &mut egui::Ui, tiles: &[(String, &str, String, Color32)]) {
    const GAP: f32 = 8.0;
    let w = ui.available_width();
    let n = tiles.len() as f32;
    let tile_w = ((w - GAP * (n - 1.0)) / n).floor();
    let (row, _) = ui.allocate_exact_size(egui::vec2(w, 54.0), Sense::hover());
    let p = ui.painter();
    for (i, (value, unit, label, color)) in tiles.iter().enumerate() {
        let r = egui::Rect::from_min_size(
            egui::pos2(row.left() + i as f32 * (tile_w + GAP), row.top()),
            egui::vec2(tile_w, 54.0),
        );
        p.rect(
            r,
            CornerRadius::same(12),
            Color32::WHITE,
            Stroke::new(1.0, BORDER),
            StrokeKind::Inside,
        );
        let mut job = LayoutJob::default();
        job.append(
            value,
            0.0,
            egui::TextFormat {
                font_id: FontId::proportional(20.0),
                color: *color,
                valign: egui::Align::BOTTOM,
                ..Default::default()
            },
        );
        if !unit.is_empty() {
            job.append(
                unit,
                2.0,
                egui::TextFormat {
                    font_id: FontId::proportional(12.0),
                    color: MUTED,
                    valign: egui::Align::BOTTOM,
                    ..Default::default()
                },
            );
        }
        let galley = ui.fonts_mut(|f| f.layout_job(job));
        p.galley(egui::pos2(r.left() + 12.0, r.top() + 7.0), galley, TEXT);
        let label = fit(ui, label, &FontId::proportional(12.0), tile_w - 24.0);
        p.text(
            egui::pos2(r.left() + 12.0, r.bottom() - 8.0),
            Align2::LEFT_BOTTOM,
            label,
            FontId::proportional(12.0),
            MUTED,
        );
    }
}

fn card(ui: &mut egui::Ui, margin: Margin, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(Color32::WHITE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(margin)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        });
}

/// What a span is, for the legend and the card.
fn kind_name(k: SpanKind) -> &'static str {
    match k {
        SpanKind::Turn => "turn",
        SpanKind::Model => "model call",
        SpanKind::Tool => "tool call",
        SpanKind::Http => "http request",
        SpanKind::Agent => "subagent",
    }
}

fn bar_color(k: SpanKind) -> Color32 {
    match k {
        SpanKind::Turn => FIELD_LINE,
        SpanKind::Model => TEXT,
        SpanKind::Tool => COPPER,
        SpanKind::Http => ACCENT,
        SpanKind::Agent => SAGE,
    }
}

/// The text after a bar, and its colour.
fn bar_note(s: &Span, first_model: bool) -> (String, Color32) {
    let took = match s.ms {
        Some(ms) => took(ms),
        None => "running".into(),
    };
    match s.kind {
        SpanKind::Model if first_model => (format!("{} · {took}", s.label), TEXT),
        SpanKind::Model => (took, TEXT),
        SpanKind::Tool => match tool_hint(s) {
            Some(h) => (format!("{h} · {took}"), ACCENT),
            None => (took, ACCENT),
        },
        SpanKind::Http => match request_parts(&s.label).3 {
            Some(status) => (format!("{status} · {took}"), MUTED),
            None => (took, MUTED),
        },
        SpanKind::Agent => {
            let session = detail(s, "session").unwrap_or(&s.label);
            (format!("{session} · {took}"), OK)
        }
        SpanKind::Turn => (took, MUTED),
    }
}

/// A tool call's first short string argument, the thing it was about:
/// `github` for `{"adapter":"github"}`.
fn tool_hint(s: &Span) -> Option<String> {
    let input = detail(s, "input")?;
    let v: serde_json::Value = serde_json::from_str(input).ok()?;
    v.as_object()?
        .values()
        .find_map(|v| v.as_str().filter(|s| !s.is_empty() && s.len() <= 28))
        .map(str::to_string)
}

fn detail<'a>(s: &'a Span, key: &str) -> Option<&'a str> {
    s.detail
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.as_str())
}

/// A span's name in the label column.
fn row_label(s: &Span) -> String {
    match s.kind {
        SpanKind::Turn => format!("Turn {}", s.turn + 1),
        SpanKind::Model => "model".into(),
        SpanKind::Http => {
            let (method, host, path, _) = request_parts(&s.label);
            format!("{method} {host}{path}")
        }
        SpanKind::Agent => format!("{} subagent", s.label.trim_start_matches("research_")),
        SpanKind::Tool => s.label.clone(),
    }
}

/// Spans as bars on one axis: in seconds from the turn's start when one
/// turn is shown, from the session's first event otherwise.  The span
/// under the pointer gets its row lit and a card with what it did.
pub(super) fn waterfall(
    ui: &mut egui::Ui,
    spans: &[&Span],
    last: i64,
    one_turn: bool,
    heading: &(String, Option<String>),
) {
    // A turn shown on its own is the axis, not a row.
    let mut rows: Vec<&Span> = spans
        .iter()
        .copied()
        .filter(|s| !(one_turn && s.kind == SpanKind::Turn))
        .take(MOST_ROWS)
        .collect();
    rows.sort_by_key(|s| (s.start, s.depth));
    let end_of = |s: &Span| s.end().unwrap_or(last).max(s.start);
    let start = spans.iter().map(|s| s.start).min().unwrap_or(0);
    let end = spans.iter().map(|s| end_of(s)).max().unwrap_or(start);
    let span_ms = (end - start).max(1) as f64;
    let step = nice_step(span_ms / 9.0);
    let axis_ms = ((span_ms / step).ceil() * step).max(step) as f32;

    let w = ui.available_width();
    let font11 = FontId::proportional(11.0);
    ui.spacing_mut().item_spacing.y = 0.0;

    // The title and the legend.
    let (head, _) = ui.allocate_exact_size(egui::vec2(w, 24.0), Sense::hover());
    let p = ui.painter().clone();
    let mut job = LayoutJob::default();
    let strong = egui::TextFormat {
        font_id: FontId::proportional(13.0),
        color: TEXT,
        ..Default::default()
    };
    job.append(&heading.0, 0.0, strong.clone());
    if let Some(q) = &heading.1 {
        job.append(" · ", 0.0, strong.clone());
        job.append(
            &super::one_line(q, 90),
            0.0,
            egui::TextFormat {
                color: MUTED,
                ..strong
            },
        );
    }
    let mut x = head.right() - 8.0;
    for k in [
        SpanKind::Agent,
        SpanKind::Http,
        SpanKind::Tool,
        SpanKind::Model,
    ] {
        let name = match k {
            SpanKind::Model => "model",
            SpanKind::Tool => "tool",
            SpanKind::Http => "http",
            _ => "subagent",
        };
        let tw = text_w(ui, name, &FontId::proportional(12.0));
        p.text(
            egui::pos2(x, head.top() + 9.0),
            Align2::RIGHT_CENTER,
            name,
            FontId::proportional(12.0),
            MUTED,
        );
        x -= tw + 5.0;
        let h = if k == SpanKind::Http { 4.0 } else { 8.0 };
        p.rect_filled(
            egui::Rect::from_min_size(
                egui::pos2(x - 12.0, head.top() + 9.0 - h / 2.0),
                egui::vec2(12.0, h),
            ),
            CornerRadius::same(2),
            bar_color(k),
        );
        x -= 12.0 + 12.0;
    }
    job.wrap.max_width = (x - head.left() - 16.0).max(80.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    p.galley(
        egui::pos2(head.left() + 8.0, head.top() + 1.0),
        galley,
        TEXT,
    );

    ui.add_space(6.0);
    // The axis.
    let (axis, _) = ui.allocate_exact_size(egui::vec2(w, ROW + 4.0), Sense::hover());
    p.hline(
        axis.x_range(),
        axis.top() + ROW - 0.5,
        Stroke::new(1.0, BORDER),
    );
    p.text(
        egui::pos2(axis.left() + 8.0, axis.top() + ROW / 2.0),
        Align2::LEFT_CENTER,
        "span",
        font11.clone(),
        MUTED,
    );
    let x0 = axis.left() + LABEL_W;
    let bars_w = (axis.right() - x0).max(80.0);
    let xof = |t: i64| x0 + bars_w * ((t - start) as f32 / axis_ms);
    let ticks: Vec<f32> = (0..)
        .map(|i| i as f32 * step as f32)
        .take_while(|t| *t < axis_ms - 0.5)
        .collect();
    for (i, t) in ticks.iter().enumerate() {
        let x = x0 + bars_w * (t / axis_ms);
        let align = if i == 0 {
            Align2::LEFT_CENTER
        } else {
            Align2::CENTER_CENTER
        };
        p.text(
            egui::pos2(x, axis.top() + ROW / 2.0),
            align,
            axis_label(*t as f64, step),
            font11.clone(),
            MUTED,
        );
    }

    // The rows.
    let (body, _) = ui.allocate_exact_size(egui::vec2(w, ROW * rows.len() as f32), Sense::hover());
    for t in ticks.iter().skip(1) {
        let x = (x0 + bars_w * (t / axis_ms)).round() + 0.5;
        p.vline(x, body.y_range(), Stroke::new(1.0, GRID));
    }
    for s in rows.iter().filter(|s| s.kind == SpanKind::Agent) {
        let band = egui::Rect::from_min_max(
            egui::pos2(xof(s.start), body.top()),
            egui::pos2(xof(end_of(s)).max(xof(s.start) + 3.0), body.bottom()),
        );
        p.rect_filled(
            band,
            CornerRadius::same(4),
            Color32::from_rgba_unmultiplied(0xa7, 0xc6, 0xa0, 71),
        );
    }

    // Which row the pointer is on, or the card it moved onto.
    let mut hover: Hover = ui
        .ctx()
        .data(|d| d.get_temp(hover_id()))
        .unwrap_or_default();
    let pointer = ui.ctx().pointer_hover_pos();
    let on_row = pointer
        .filter(|p| body.contains(*p) && ui.rect_contains_pointer(body))
        .map(|p| ((p.y - body.top()) / ROW) as usize)
        .filter(|i| *i < rows.len());
    let on_card = pointer.zip(hover.card).is_some_and(|(p, c)| c.contains(p));
    let forced = hover.pin;
    // On its way to the card the pointer crosses other rows; the card
    // holds until the pointer leaves it, or it could never be reached.
    if on_card || forced {
    } else if on_row.is_some() {
        hover.row = on_row;
    } else {
        hover.row = None;
    }
    let hovered = hover.row.filter(|i| *i < rows.len());

    let mut first_model = true;
    let mut hot_bar = None;
    for (i, s) in rows.iter().enumerate() {
        let y = body.top() + ROW * i as f32;
        let row = egui::Rect::from_min_size(egui::pos2(body.left(), y), egui::vec2(w, ROW));
        if hovered == Some(i) {
            p.rect_filled(
                row,
                CornerRadius::same(4),
                Color32::from_rgba_unmultiplied(0xf2, 0x8b, 0x54, 26),
            );
        }
        // The label.
        let sub = s.kind == SpanKind::Http;
        let (font, ink, pad) = if sub {
            (FontId::monospace(11.0), MUTED, 22.0)
        } else if s.kind == SpanKind::Turn {
            (FontId::proportional(12.0), MUTED, 8.0)
        } else {
            (FontId::proportional(12.0), TEXT, 8.0)
        };
        let label = fit(ui, &row_label(s), &font, LABEL_W - pad - 8.0);
        p.text(
            egui::pos2(row.left() + pad, row.center().y),
            Align2::LEFT_CENTER,
            label,
            font,
            ink,
        );
        // The bar.
        let a = xof(s.start);
        let b = xof(end_of(s)).max(a + 3.0);
        let h = if sub { 6.0 } else { 14.0 };
        let bar = egui::Rect::from_min_max(
            egui::pos2(a, row.center().y - h / 2.0),
            egui::pos2(b, row.center().y + h / 2.0),
        );
        let color = bar_color(s.kind);
        p.rect_filled(bar, CornerRadius::same(3), color);
        if !s.ok {
            p.rect_stroke(
                bar,
                CornerRadius::same(3),
                Stroke::new(1.5, ERR),
                StrokeKind::Outside,
            );
        }
        if hovered == Some(i) {
            hot_bar = Some(bar);
        }
        // What it took: inside a long bar, after a short one, before one
        // that runs to the edge.
        let (note, note_ink) = bar_note(s, first_model && s.kind == SpanKind::Model);
        if s.kind == SpanKind::Model {
            first_model = false;
        }
        let nw = text_w(ui, &note, &font11);
        if !sub && bar.width() >= nw + 14.0 {
            let inside = match s.kind {
                SpanKind::Model | SpanKind::Turn => BONE,
                _ => TEXT,
            };
            p.text(
                egui::pos2(bar.left() + 6.0, row.center().y),
                Align2::LEFT_CENTER,
                note,
                font11.clone(),
                inside,
            );
        } else if bar.right() + 8.0 + nw <= row.right() {
            p.text(
                egui::pos2(bar.right() + 8.0, row.center().y),
                Align2::LEFT_CENTER,
                note,
                font11.clone(),
                note_ink,
            );
        } else {
            p.text(
                egui::pos2(bar.left() - 8.0, row.center().y),
                Align2::RIGHT_CENTER,
                note,
                font11.clone(),
                note_ink,
            );
        }
    }

    // The card for the span under the pointer.
    hover.card = None;
    if let (Some(i), Some(bar)) = (hovered, hot_bar) {
        let s = rows[i];
        let at = (s.start - start).max(0) as u64;
        let share =
            s.ms.map(|ms| (ms as f64 * 100.0 / span_ms).round() as u64)
                .filter(|_| s.kind != SpanKind::Turn);
        hover.card = Some(span_card(ui, s, bar, at, share, one_turn));
    }
    ui.ctx().data_mut(|d| d.insert_temp(hover_id(), hover));
}

/// The dark card beside a span: what it was, how it went, the numbers the
/// trace has for it, and a way to take it elsewhere.  Returns where it
/// was drawn.
fn span_card(
    ui: &egui::Ui,
    s: &Span,
    bar: egui::Rect,
    at: u64,
    share: Option<u64>,
    one_turn: bool,
) -> egui::Rect {
    const W: f32 = 300.0;
    let ctx = ui.ctx().clone();
    let screen = ctx.content_rect();
    let x = (bar.left() - 24.0).clamp(screen.left() + 8.0, screen.right() - W - 8.0);
    let below = bar.bottom() + 12.0;
    // Drawn once off-screen to learn its height, the first frame; after
    // that the last frame's height places it above when below won't fit.
    let id = egui::Id::new("span_card");
    let h = ctx
        .data(|d| d.get_temp::<f32>(id.with("h")))
        .unwrap_or(200.0);
    let up = below + h > screen.bottom() - 8.0;
    let y = if up { bar.top() - 12.0 - h } else { below };
    let arrow_x = (bar.left() + 6.0).clamp(x + 18.0, x + W - 18.0);

    let mut copy: Option<String> = None;
    let area = egui::Area::new(id)
        .order(egui::Order::Tooltip)
        .fixed_pos(egui::pos2(x, y))
        .interactable(true)
        .show(&ctx, |ui| {
            let frame = egui::Frame::new()
                .fill(WORKSHOP)
                .corner_radius(CornerRadius::same(14))
                .inner_margin(Margin::symmetric(16, 14))
                .shadow(Shadow {
                    offset: [0, 18],
                    blur: 40,
                    spread: 0,
                    color: Color32::from_rgba_unmultiplied(23, 29, 26, 110),
                });
            let r = frame.show(ui, |ui| {
                ui.set_width(W - 32.0);
                ui.spacing_mut().item_spacing.y = 10.0;
                // Kind and how it went.
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(spaced(kind_name(s.kind)))
                            .size(11.0)
                            .color(COPPER),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (text, fill) = status_pill(s);
                        egui::Frame::new()
                            .fill(fill)
                            .corner_radius(CornerRadius::same(255))
                            .inner_margin(Margin::symmetric(8, 0))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(text)
                                        .size(12.0)
                                        .strong()
                                        .variation(b"wght", 600.0)
                                        .color(WORKSHOP),
                                );
                            });
                    });
                });
                // What it was, in full.
                let title = match s.kind {
                    SpanKind::Http => {
                        let (m, host, path, _) = request_parts(&s.label);
                        format!("{m} {host}{path}")
                    }
                    SpanKind::Agent => detail(s, "session").unwrap_or(&s.label).to_string(),
                    SpanKind::Turn => format!("Turn {}", s.turn + 1),
                    _ => s.label.clone(),
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(title)
                            .font(FontId::monospace(12.0))
                            .color(BONE),
                    )
                    .wrap_mode(egui::TextWrapMode::Wrap),
                );
                // The numbers.
                let mut facts: Vec<(&str, String, bool)> = Vec::new();
                let from = if one_turn { "turn" } else { "session" };
                facts.push(("Started", format!("{} into the {from}", seconds(at)), false));
                facts.push((
                    "Took",
                    match (s.ms, share) {
                        (Some(ms), Some(pc)) if pc > 0 => {
                            format!("{} · {pc}% of the {from}", took(ms))
                        }
                        (Some(ms), _) => took(ms),
                        (None, _) => "still running".into(),
                    },
                    false,
                ));
                if s.kind == SpanKind::Model {
                    let [tin, tout, cached] = s.tokens;
                    facts.push((
                        "Tokens",
                        format!("{} in · {} out", group(tin), group(tout)),
                        false,
                    ));
                    if let Some(pc) = (cached * 100).checked_div(tin) {
                        facts.push((
                            "Cache hit",
                            format!("{pc}% · {} cached", group(cached)),
                            false,
                        ));
                    }
                }
                if s.kind == SpanKind::Http {
                    let (_, host, _, _) = request_parts(&s.label);
                    facts.push(("Host", host.to_string(), true));
                }
                for (k, v) in &s.detail {
                    let (key, mono) = match *k {
                        "first token" => ("First token", false),
                        "stopped for" => ("Stopped for", false),
                        "size" => ("Response", false),
                        "input" => ("Input", true),
                        "session" if s.kind == SpanKind::Agent => continue,
                        other => (other, false),
                    };
                    let v = if mono {
                        super::one_line(v, 120)
                    } else {
                        v.clone()
                    };
                    facts.push((key, v, mono));
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    for (k, v, mono) in facts {
                        // A long value, like a tool's input, gets its own
                        // lines under its name rather than running over it.
                        if mono && v.chars().count() > 28 {
                            ui.label(RichText::new(k).size(12.0).color(FAINT));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(v).font(FontId::monospace(11.0)).color(BONE),
                                )
                                .wrap(),
                            );
                            continue;
                        }
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(k).size(12.0).color(FAINT));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let t = if mono {
                                        RichText::new(v).font(FontId::monospace(11.0))
                                    } else {
                                        RichText::new(v).size(12.0)
                                    };
                                    ui.label(t.color(BONE));
                                },
                            );
                        });
                    }
                });
                // Take it elsewhere.
                let actions: Vec<(&str, String)> = match s.kind {
                    SpanKind::Http => {
                        let (m, host, path, _) = request_parts(&s.label);
                        let url = format!("https://{host}{path}");
                        let curl = if m.is_empty() || m == "GET" {
                            format!("curl '{url}'")
                        } else {
                            format!("curl -X {m} '{url}'")
                        };
                        vec![("Copy as curl", curl), ("Copy URL", url)]
                    }
                    SpanKind::Tool => match detail(s, "input") {
                        Some(input) => vec![("Copy input", input.to_string())],
                        None => vec![],
                    },
                    SpanKind::Agent => {
                        let session = detail(s, "session").unwrap_or(&s.label);
                        vec![("Copy session id", session.to_string())]
                    }
                    _ => vec![],
                };
                if !actions.is_empty() {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        for (n, (label, text)) in actions.into_iter().enumerate() {
                            let shown = if copied_lately(ui.ctx(), label) {
                                "Copied ✓"
                            } else {
                                label
                            };
                            if pill_button(ui, shown, n == 0) {
                                mark_copied(ui.ctx(), label);
                                copy = Some(text);
                            }
                        }
                    });
                }
            });
            // The arrow, at the bar.
            let rect = r.response.rect;
            let tip = if up {
                [
                    egui::pos2(arrow_x - 7.0, rect.bottom() - 0.5),
                    egui::pos2(arrow_x + 7.0, rect.bottom() - 0.5),
                    egui::pos2(arrow_x, rect.bottom() + 6.5),
                ]
            } else {
                [
                    egui::pos2(arrow_x - 7.0, rect.top() + 0.5),
                    egui::pos2(arrow_x + 7.0, rect.top() + 0.5),
                    egui::pos2(arrow_x, rect.top() - 6.5),
                ]
            };
            ui.painter().add(egui::Shape::convex_polygon(
                tip.to_vec(),
                WORKSHOP,
                Stroke::NONE,
            ));
            rect
        });
    let rect = area.inner;
    ctx.data_mut(|d| d.insert_temp(id.with("h"), rect.height()));
    if let Some(text) = copy {
        ctx.copy_text(text);
    }
    // The gap between the bar and the card counts as the card, so the
    // pointer can cross it.
    rect.union(egui::Rect::from_x_y_ranges(
        arrow_x - 20.0..=arrow_x + 20.0,
        bar.bottom().min(rect.top())..=bar.top().max(rect.bottom()),
    ))
}

fn status_pill(s: &Span) -> (String, Color32) {
    if s.ms.is_none() {
        return ("running".into(), FIELD_LINE);
    }
    if s.kind == SpanKind::Http {
        let status = request_parts(&s.label).3.unwrap_or("").to_string();
        let reason = match status.as_str() {
            "200" => " OK",
            "201" => " Created",
            "204" => " No Content",
            "301" | "302" => " Moved",
            "304" => " Not Modified",
            "400" => " Bad Request",
            "401" => " Unauthorized",
            "403" => " Forbidden",
            "404" => " Not Found",
            "429" => " Too Many",
            _ => "",
        };
        let fill = if s.ok { SAGE } else { FAIL_PILL };
        if status.is_empty() {
            return (if s.ok { "ok" } else { "failed" }.into(), fill);
        }
        return (format!("{status}{reason}"), fill);
    }
    if s.ok {
        ("ok".into(), SAGE)
    } else {
        ("failed".into(), FAIL_PILL)
    }
}

/// A pill on the dark card: copper for the first, outlined for the rest.
/// Says a copy happened, for a moment, where it was asked for.
pub(crate) fn mark_copied(ctx: &egui::Context, what: &str) {
    let now = ctx.input(|i| i.time);
    ctx.data_mut(|d| d.insert_temp(egui::Id::new(("copied", what)), now));
}

pub(crate) fn copied_lately(ctx: &egui::Context, what: &str) -> bool {
    let at: Option<f64> = ctx.data(|d| d.get_temp(egui::Id::new(("copied", what))));
    let now = ctx.input(|i| i.time);
    match at {
        Some(t) if now - t < 1.5 => {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            true
        }
        _ => false,
    }
}

fn pill_button(ui: &mut egui::Ui, label: &str, first: bool) -> bool {
    let font = FontId::proportional(12.0);
    let w = text_w(ui, label, &font) + 24.0;
    let (r, resp) = ui.allocate_exact_size(egui::vec2(w, 30.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    let p = ui.painter();
    if first {
        let fill = if resp.hovered() {
            Color32::from_rgb(0xf5, 0xa0, 0x72)
        } else {
            COPPER
        };
        p.rect_filled(r, CornerRadius::same(255), fill);
        p.text(r.center(), Align2::CENTER_CENTER, label, font, TEXT);
    } else {
        let fill = if resp.hovered() {
            Color32::from_white_alpha(14)
        } else {
            Color32::TRANSPARENT
        };
        p.rect(
            r,
            CornerRadius::same(255),
            fill,
            Stroke::new(1.0, TIP_LINE),
            StrokeKind::Inside,
        );
        p.text(r.center(), Align2::CENTER_CENTER, label, font, BONE);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// Each tool added up: calls, the total as a bar against the slowest,
/// the median and how many failed.
fn tool_table(ui: &mut egui::Ui, scope: &str, stats: &[crate::timeline::ToolStat]) {
    const H: f32 = 26.0;
    let w = ui.available_width();
    let font = FontId::proportional(12.0);
    let most = stats.iter().map(|s| s.total_ms).max().unwrap_or(1).max(1);
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(w, H * (stats.len() + 1) as f32), Sense::hover());
    let p = ui.painter();
    // Right edges of the columns, from the right.
    let errors_r = rect.right() - 8.0;
    let median_r = errors_r - 70.0;
    let total_r = median_r - 100.0;
    let calls_r = total_r - 200.0;
    let cols = [
        (calls_r, "calls"),
        (total_r, "total ms"),
        (median_r, "median ms"),
        (errors_r, "errors"),
    ];
    let y = rect.top() + H / 2.0;
    p.text(
        egui::pos2(rect.left() + 8.0, y),
        Align2::LEFT_CENTER,
        scope,
        font.clone(),
        MUTED,
    );
    for (x, h) in cols {
        p.text(
            egui::pos2(x, y),
            Align2::RIGHT_CENTER,
            h,
            font.clone(),
            MUTED,
        );
    }
    for (i, s) in stats.iter().enumerate() {
        let top = rect.top() + H * (i + 1) as f32;
        p.hline(rect.x_range(), top - 0.5, Stroke::new(1.0, BORDER));
        let y = top + H / 2.0;
        let name = fit(
            ui,
            &s.name,
            &FontId::monospace(12.0),
            calls_r - 60.0 - rect.left(),
        );
        p.text(
            egui::pos2(rect.left() + 8.0, y),
            Align2::LEFT_CENTER,
            name,
            FontId::monospace(12.0),
            TEXT,
        );
        p.text(
            egui::pos2(calls_r, y),
            Align2::RIGHT_CENTER,
            s.calls.to_string(),
            font.clone(),
            TEXT,
        );
        let track = egui::Rect::from_min_size(
            egui::pos2(total_r - 64.0 - 8.0 - 120.0, y - 3.0),
            egui::vec2(120.0, 6.0),
        );
        p.rect_filled(track, CornerRadius::same(3), PARCHMENT);
        let mut fill = track;
        fill.set_width((120.0 * s.total_ms as f32 / most as f32).max(3.0));
        p.rect_filled(fill, CornerRadius::same(3), COPPER);
        p.text(
            egui::pos2(total_r, y),
            Align2::RIGHT_CENTER,
            took(s.total_ms),
            font.clone(),
            TEXT,
        );
        p.text(
            egui::pos2(median_r, y),
            Align2::RIGHT_CENTER,
            took(s.median_ms),
            font.clone(),
            TEXT,
        );
        p.text(
            egui::pos2(errors_r, y),
            Align2::RIGHT_CENTER,
            s.errors.to_string(),
            font.clone(),
            if s.errors > 0 { ACCENT } else { MUTED },
        );
    }
}

/// A round step near `raw` milliseconds: 1, 2 or 5 times a power of ten.
pub(crate) fn nice_step(raw: f64) -> f64 {
    let raw = raw.max(1.0);
    let pow = 10f64.powf(raw.log10().floor());
    let f = raw / pow;
    let m = if f < 1.5 {
        1.0
    } else if f < 3.5 {
        2.0
    } else if f < 7.5 {
        5.0
    } else {
        10.0
    };
    m * pow
}

/// A tick's label: whole seconds when the step is, tenths when it isn't,
/// milliseconds when the whole axis is under a second or so.
fn axis_label(t: f64, step: f64) -> String {
    if step >= 1000.0 {
        if step % 1000.0 == 0.0 {
            format!("{} s", (t / 1000.0).round() as u64)
        } else {
            format!("{:.1} s", t / 1000.0)
        }
    } else if step >= 100.0 && step * 9.0 >= 1500.0 {
        format!("{:.1} s", t / 1000.0)
    } else {
        format!("{} ms", t.round() as u64)
    }
}

/// How long a span took, as the design writes it: 2,140 ms, then 12.3 s.
pub(crate) fn took(ms: u64) -> String {
    if ms < 10_000 {
        format!("{} ms", group(ms))
    } else {
        format!("{:.1} s", ms as f64 / 1000.0)
    }
}

/// 2140 as 2,140.
fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A tile's number and its unit.
fn num_unit(ms: u64) -> (String, &'static str) {
    if ms < 1000 {
        (ms.to_string(), "ms")
    } else {
        (format!("{:.1}", ms as f64 / 1000.0), "s")
    }
}

/// "41 seconds", "2 minutes 6 seconds", "640 milliseconds".
fn spoken_len(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms} milliseconds");
    }
    let secs = (ms + 500) / 1000;
    if secs < 120 {
        return plural(secs as usize, "second");
    }
    let (m, s) = (secs / 60, secs % 60);
    if s == 0 {
        plural(m as usize, "minute")
    } else {
        format!(
            "{} {}",
            plural(m as usize, "minute"),
            plural(s as usize, "second")
        )
    }
}

/// A session's length in the list: 41.2 s, 1 m 52 s.
pub(super) fn clock_len(ms: u64) -> String {
    if ms < 60_000 {
        seconds(ms)
    } else {
        let secs = ms / 1000;
        format!("{} m {:02} s", secs / 60, secs % 60)
    }
}

pub(super) fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

fn short_model(m: &str) -> String {
    m.rsplit('/').next().unwrap_or(m).to_string()
}

/// Small caps by hand: upper case with a little air between letters.
fn spaced(s: &str) -> String {
    let up = s.to_uppercase();
    let mut out = String::new();
    for (i, c) in up.chars().enumerate() {
        if i > 0 {
            out.push('\u{200a}');
        }
        out.push(c);
    }
    out
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The local day number of an instant.
fn day_of(ms: i64, offset: i64) -> i64 {
    (ms + offset * 1000).div_euclid(86_400_000)
}

fn day_heading(created: &str, today: i64, offset: i64) -> &'static str {
    match epoch_ms(created).map(|ms| today - day_of(ms, offset)) {
        None | Some(..=0) => "Today",
        Some(1) => "Yesterday",
        Some(2..=6) => "This week",
        _ => "Earlier",
    }
}

fn text_w(ui: &egui::Ui, s: &str, font: &FontId) -> f32 {
    ui.fonts_mut(|f| f.layout_no_wrap(s.to_string(), font.clone(), TEXT).size().x)
}

/// `text` cut with an ellipsis to fit `width`.
fn fit(ui: &egui::Ui, text: &str, font: &FontId, width: f32) -> String {
    if text_w(ui, text, font) <= width {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let s: String = chars[..mid].iter().collect::<String>() + "…";
        if text_w(ui, &s, font) <= width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    chars[..lo].iter().collect::<String>() + "…"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn axis_steps_are_round() {
        assert_eq!(nice_step(180.0), 200.0);
        assert_eq!(nice_step(4100.0), 5000.0);
        assert_eq!(nice_step(0.2), 1.0);
    }

    #[test]
    fn axis_reads_in_seconds_for_a_turn_and_ms_up_close() {
        assert_eq!(axis_label(0.0, 2000.0), "0 s");
        assert_eq!(axis_label(18_000.0, 2000.0), "18 s");
        assert_eq!(axis_label(100.0, 100.0), "100 ms");
        assert_eq!(axis_label(1500.0, 500.0), "1.5 s");
    }

    #[test]
    fn durations_read_as_the_design_writes_them() {
        assert_eq!(took(23), "23 ms");
        assert_eq!(took(2140), "2,140 ms");
        assert_eq!(took(18_600), "18.6 s");
        assert_eq!(spoken_len(41_200), "41 seconds");
        assert_eq!(spoken_len(126_000), "2 minutes 6 seconds");
        assert_eq!(clock_len(112_000), "1 m 52 s");
    }
}
