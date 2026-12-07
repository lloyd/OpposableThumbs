//! The app's three places, Ask, Tools and Sessions, and the build panel:
//! the moment thumbs makes a tool.  All of it reads [`Chat`]; nothing here
//! keeps state of its own beyond what the user picked.

use std::collections::BTreeMap;
use std::time::Duration;

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Layout, Margin, RichText, ScrollArea,
    Sense, Stroke, TextFormat, text::LayoutJob,
};
use thumbs_proto::{ClientMsg, ToolSpec};

use super::{
    ACCENT, ASSISTANT_FILL, App, BONE, BORDER, CODE_FILL, CODE_TEXT, COPPER, ERR, MUTED, OK,
    STRONG, TEXT, pill, seconds, short,
};
use crate::state::Stage;
use crate::timeline::{Span, SpanKind};

/// The workshop: the dark of the sidebar and the build panel.
pub(crate) const WORKSHOP: Color32 = Color32::from_rgb(0x17, 0x1d, 0x1a);
pub(crate) const RAISED: Color32 = Color32::from_rgb(0x22, 0x2b, 0x25);
const SAGE: Color32 = Color32::from_rgb(0xa7, 0xc6, 0xa0);
const DIM: Color32 = Color32::from_rgb(0x8a, 0x96, 0x8b);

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
        ui.add_space(14.0);
        ui.label(
            RichText::new("thumbs")
                .size(26.0)
                .strong()
                .color(BONE)
                .family(egui::FontFamily::Proportional),
        );
        ui.label(RichText::new("connect everything").small().color(DIM));
        ui.add_space(22.0);
        let saved = self.chat.tools.iter().filter(|t| t.source == "lua").count();
        let places = [
            (View::Ask, "Ask", String::new()),
            (
                View::Tools,
                "Tools",
                if saved > 0 {
                    saved.to_string()
                } else {
                    String::new()
                },
            ),
            (View::Sessions, "Sessions", {
                let open = &self.chat.session;
                let listed = self.chat.sessions.iter().any(|s| &s.id == open);
                let extra = usize::from(!open.is_empty() && !listed);
                (self.chat.sessions.len() + extra).to_string()
            }),
        ];
        for (view, name, count) in places {
            let on = self.view == view;
            let fill = if on { RAISED } else { WORKSHOP };
            let r = egui::Frame::new()
                .fill(fill)
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(12, 9))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let color = if on { BONE } else { DIM };
                        ui.label(RichText::new(name).size(15.0).color(color));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(RichText::new(count).small().color(DIM));
                        });
                    });
                })
                .response
                .interact(Sense::click());
            if on {
                let bar = egui::Rect::from_center_size(
                    egui::pos2(r.rect.left() + 1.5, r.rect.center().y),
                    egui::vec2(3.0, 16.0),
                );
                ui.painter().rect_filled(bar, CornerRadius::same(2), COPPER);
            }
            if r.clicked() {
                self.go(view);
            }
            ui.add_space(4.0);
        }
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            ui.add_space(12.0);
            if !self.chat.endpoint.is_empty() {
                ui.label(RichText::new(&self.chat.endpoint).small().color(DIM));
            }
            ui.horizontal(|ui| {
                let color = if self.chat.connected { SAGE } else { ERR };
                let (rect, dot) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
                ui.painter().circle_filled(rect.center(), 4.0, color);
                dot.on_hover_text(format!("{} ({})", self.status, self.url));
                let model = if self.chat.model.is_empty() {
                    "no model yet".to_string()
                } else {
                    self.chat.model.clone()
                };
                ui.label(RichText::new(model).small().monospace().color(BONE));
            });
        });
    }

    /// Moves to a place, asking the node for what it shows.
    pub(super) fn go(&mut self, view: View) {
        if view == View::Tools {
            self.conn.send(ClientMsg::Tools);
        }
        if view == View::Sessions {
            self.conn.send(ClientMsg::Sessions);
        }
        self.view = view;
    }

    /// Every tool the node has, by connection, and the picked one in full:
    /// what it does, what it takes, where it reaches, how it has run and
    /// the source it runs.
    pub(super) fn tools_view(&mut self, ui: &mut egui::Ui) {
        let width = ui.available_width();
        let list_w = (width * 0.34).clamp(260.0, 380.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(list_w, ui.available_height()),
                Layout::top_down(Align::Min),
                |ui| self.tool_list(ui),
            );
            ui.add_space(14.0);
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), ui.available_height()),
                Layout::top_down(Align::Min),
                |ui| self.tool_detail(ui),
            );
        });
    }

    fn tool_list(&mut self, ui: &mut egui::Ui) {
        ui.add_space(14.0);
        ui.label(RichText::new("Tools").size(22.0).strong().color(STRONG));
        ui.add_space(6.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.tool_query)
                .hint_text("Search tools")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(8.0);
        let query = self.tool_query.trim().to_lowercase();
        let mut groups: BTreeMap<String, Vec<&ToolSpec>> = BTreeMap::new();
        for t in &self.chat.tools {
            if !query.is_empty()
                && !t.name.to_lowercase().contains(&query)
                && !t.description.to_lowercase().contains(&query)
            {
                continue;
            }
            let group = match (&t.chest, t.source.as_str()) {
                (Some(c), "lua" | "api") => c.clone(),
                _ => "built in".to_string(),
            };
            groups.entry(group).or_default().push(t);
        }
        let mut picked = None;
        ScrollArea::vertical()
            .id_salt("tool_list")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.chat.tools.is_empty() {
                    ui.label(RichText::new("Asking the node for its tools…").color(MUTED));
                }
                // Connections first, the node's own tools last.
                let mut names: Vec<&String> = groups.keys().collect();
                names.sort_by_key(|n| (n.as_str() == "built in", n.as_str()));
                for name in names {
                    let tools = &groups[name];
                    let saved: Vec<&&ToolSpec> =
                        tools.iter().filter(|t| t.source == "lua").collect();
                    let ops: Vec<&&ToolSpec> = tools.iter().filter(|t| t.source != "lua").collect();
                    let head = format!("{name}  ·  {}", tools.len());
                    egui::CollapsingHeader::new(RichText::new(head).strong().color(TEXT))
                        .id_salt(("group", name))
                        .default_open(!saved.is_empty() || !query.is_empty())
                        .show(ui, |ui| {
                            for t in &saved {
                                if tool_row(ui, t, true, self.tool_pick.as_deref()) {
                                    picked = Some(t.name.clone());
                                }
                            }
                            if ops.is_empty() {
                                return;
                            }
                            let label = if name == "built in" {
                                format!("{} tools", ops.len())
                            } else {
                                format!("{} operations", ops.len())
                            };
                            egui::CollapsingHeader::new(RichText::new(label).color(MUTED))
                                .id_salt(("ops", name))
                                .default_open(!query.is_empty() || saved.is_empty())
                                .show(ui, |ui| {
                                    for t in ops.iter().take(400) {
                                        if tool_row(ui, t, false, self.tool_pick.as_deref()) {
                                            picked = Some(t.name.clone());
                                        }
                                    }
                                    if ops.len() > 400 {
                                        ui.label(
                                            RichText::new(format!(
                                                "{} more: search to narrow",
                                                ops.len() - 400
                                            ))
                                            .small()
                                            .color(MUTED),
                                        );
                                    }
                                });
                        });
                }
            });
        if let Some(name) = picked {
            self.pick_tool(name);
        }
    }

    /// Picks a tool and asks the node for its source, once.
    pub(super) fn pick_tool(&mut self, name: String) {
        if !self.chat.sources.contains_key(&name) {
            self.conn.send(ClientMsg::ToolSource { name: name.clone() });
        }
        self.tool_pick = Some(name);
    }

    fn tool_detail(&mut self, ui: &mut egui::Ui) {
        let Some(name) = self.tool_pick.clone() else {
            ui.add_space(80.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("Pick a tool to see what it does and the code it runs.")
                        .color(MUTED),
                );
            });
            return;
        };
        let Some(spec) = self.chat.tool(&name).cloned() else {
            ui.label(RichText::new(format!("{name} is gone from the node.")).color(MUTED));
            return;
        };
        let stats = self
            .chat
            .timeline
            .tool_stats(None)
            .into_iter()
            .find(|s| s.name == name);
        let mut use_it = false;
        ScrollArea::vertical()
            .id_salt("tool_detail")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(14.0);
                card(ui, |ui| {
                    ui.horizontal(|ui| {
                        let kind = match spec.source.as_str() {
                            "lua" => "TOOL",
                            "api" => "OPERATION",
                            _ => "BUILT IN",
                        };
                        ui.label(RichText::new(kind).small().strong().color(ACCENT));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let b =
                                egui::Button::new(RichText::new("Use in Ask").color(TEXT).strong())
                                    .fill(COPPER)
                                    .corner_radius(CornerRadius::same(16));
                            use_it = ui.add(b).clicked();
                            pill(ui, &format!("v{}", spec.version), TEXT, BONE);
                        });
                    });
                    ui.label(
                        RichText::new(title_of(&spec))
                            .size(22.0)
                            .strong()
                            .color(STRONG),
                    );
                    ui.label(RichText::new(&spec.name).monospace().color(MUTED));
                    ui.add_space(6.0);
                    ui.label(RichText::new(&spec.description).color(TEXT));
                    ui.add_space(10.0);
                    egui::Grid::new("tool_facts")
                        .num_columns(2)
                        .spacing([16.0, 6.0])
                        .show(ui, |ui| {
                            fact(ui, "TAKES", inputs_of(&spec));
                            fact(
                                ui,
                                "REACHES",
                                if spec.domains.is_empty() {
                                    "nothing outside the node".into()
                                } else {
                                    spec.domains.join(", ")
                                },
                            );
                            let runs = match &stats {
                                Some(s) => format!(
                                    "{} {} this session · median {} · {} in all{}",
                                    s.calls,
                                    if s.calls == 1 { "call" } else { "calls" },
                                    seconds(s.median_ms),
                                    seconds(s.total_ms),
                                    if s.errors > 0 {
                                        format!(" · {} failed", s.errors)
                                    } else {
                                        String::new()
                                    }
                                ),
                                None => "not run this session".into(),
                            };
                            fact(ui, "RUNS", runs);
                        });
                });
                ui.add_space(12.0);
                match self.chat.sources.get(&name) {
                    None => {
                        ui.label(RichText::new("Asking the node for its source…").color(MUTED));
                    }
                    Some((_, None)) => {
                        ui.label(
                            RichText::new("Built into the node: there's no script to show.")
                                .color(MUTED),
                        );
                    }
                    Some((lang, Some(src))) => source_panel(ui, lang, src),
                }
            });
        if use_it {
            self.input = format!("Use {name} to ");
            self.view = View::Ask;
        }
    }

    /// Every session the node has and, for the one open, how long things
    /// took: roll-up tiles, a waterfall of a turn, and each tool added up.
    pub(super) fn sessions_view(&mut self, ui: &mut egui::Ui) {
        let width = ui.available_width();
        let list_w = (width * 0.24).clamp(200.0, 280.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(list_w, ui.available_height()),
                Layout::top_down(Align::Min),
                |ui| self.session_list(ui),
            );
            ui.add_space(14.0);
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), ui.available_height()),
                Layout::top_down(Align::Min),
                |ui| self.session_detail(ui),
            );
        });
    }

    fn session_list(&mut self, ui: &mut egui::Ui) {
        ui.add_space(14.0);
        ui.label(RichText::new("Sessions").size(22.0).strong().color(STRONG));
        ui.add_space(8.0);
        let mut picked = None;
        ScrollArea::vertical()
            .id_salt("session_list")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut sessions = self.chat.sessions.clone();
                // Before the list arrives, the open session still shows.
                if !self.chat.session.is_empty()
                    && !sessions.iter().any(|s| s.id == self.chat.session)
                {
                    sessions.push(thumbs_proto::SessionInfo {
                        id: self.chat.session.clone(),
                        cwd: String::new(),
                        model: self.chat.model.clone(),
                        state: if self.chat.busy() {
                            thumbs_proto::SessionState::Working
                        } else {
                            thumbs_proto::SessionState::Idle
                        },
                        parent: None,
                        name: None,
                        created_at: String::new(),
                        last_seq: 0,
                    });
                }
                // Children right under their parent.
                sessions.sort_by(|a, b| {
                    let key = |s: &thumbs_proto::SessionInfo| {
                        s.parent.clone().unwrap_or_else(|| s.id.clone()) + "\u{0}" + &s.id
                    };
                    key(a).cmp(&key(b))
                });
                for s in &sessions {
                    let on = s.id == self.chat.session;
                    let fill = if on { ASSISTANT_FILL } else { BONE };
                    let r = egui::Frame::new()
                        .fill(fill)
                        .stroke(Stroke::new(1.0, if on { BORDER } else { BONE }))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                if s.parent.is_some() {
                                    ui.add_space(12.0);
                                    ui.label(RichText::new("\u{2514}").color(MUTED));
                                }
                                ui.vertical(|ui| {
                                    let name = s.name.clone().unwrap_or_else(|| s.id.clone());
                                    ui.label(RichText::new(name).strong().color(TEXT));
                                    let state = match s.state {
                                        thumbs_proto::SessionState::Working => "working",
                                        _ => "idle",
                                    };
                                    ui.label(
                                        RichText::new(format!("{} · {state}", s.model))
                                            .small()
                                            .color(MUTED),
                                    );
                                });
                            });
                        })
                        .response
                        .interact(Sense::click());
                    if r.clicked() && !on {
                        picked = Some(s.id.clone());
                    }
                    ui.add_space(4.0);
                }
            });
        if let Some(id) = picked {
            self.chat.reset(&id);
            self.conn.switch(id);
            self.turn_pick = None;
        }
    }

    fn session_detail(&mut self, ui: &mut egui::Ui) {
        let turns = self.chat.timeline.turns();
        let turn = self.turn_pick.filter(|t| *t < turns);
        let r = self.chat.timeline.rollup(turn);
        ScrollArea::vertical()
            .id_salt("session_detail")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(&self.chat.session)
                            .size(22.0)
                            .strong()
                            .color(STRONG),
                    );
                    if self.chat.busy() {
                        ui.add(egui::Spinner::new().size(14.0).color(ACCENT));
                    }
                });
                ui.add_space(10.0);
                let mut cells = vec![
                    ("WALL", seconds(r.wall_ms)),
                    ("MODEL", seconds(r.model_ms)),
                    ("TOOLS", seconds(r.tool_ms)),
                    ("MODEL CALLS", r.model_calls.to_string()),
                    ("TOOL CALLS", r.tool_calls.to_string()),
                    ("REQUESTS", r.requests.to_string()),
                ];
                if turn.is_none() {
                    cells.push((
                        "TOKENS IN / OUT",
                        format!(
                            "{} / {}",
                            short(self.chat.tokens_in),
                            short(self.chat.tokens_out)
                        ),
                    ));
                    cells.push(("CACHED", format!("{}%", self.chat.cache_pct().unwrap_or(0))));
                }
                if r.errors > 0 {
                    cells.push(("FAILED", r.errors.to_string()));
                }
                tiles(ui, &cells);
                ui.add_space(14.0);
                // Which turn the waterfall shows; the newest by default.
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .selectable_label(turn.is_none(), "Whole session")
                        .clicked()
                    {
                        self.turn_pick = None;
                    }
                    for t in 0..turns {
                        let ms = self
                            .chat
                            .timeline
                            .spans
                            .iter()
                            .find(|s| s.kind == SpanKind::Turn && s.turn == t)
                            .and_then(|s| s.ms);
                        let label = match ms {
                            Some(ms) => format!("Turn {} · {}", t + 1, seconds(ms)),
                            None => format!("Turn {} · running", t + 1),
                        };
                        if ui.selectable_label(turn == Some(t), label).clicked() {
                            self.turn_pick = Some(t);
                        }
                    }
                });
                ui.add_space(8.0);
                card(ui, |ui| {
                    let spans = self.chat.timeline.of_turn(turn);
                    if spans.is_empty() {
                        ui.label(
                            RichText::new("Nothing has run in this session yet.").color(MUTED),
                        );
                    } else {
                        waterfall(ui, &spans, self.chat.timeline.last);
                    }
                });
                ui.add_space(12.0);
                let stats = self.chat.timeline.tool_stats(turn);
                if !stats.is_empty() {
                    card(ui, |ui| {
                        ui.label(RichText::new("BY TOOL").small().strong().color(MUTED));
                        ui.add_space(4.0);
                        egui::Grid::new("by_tool")
                            .num_columns(5)
                            .striped(true)
                            .spacing([24.0, 6.0])
                            .show(ui, |ui| {
                                for h in ["tool", "calls", "total", "median", "failed"] {
                                    ui.label(RichText::new(h).small().strong().color(MUTED));
                                }
                                ui.end_row();
                                for s in &stats {
                                    ui.label(RichText::new(&s.name).monospace().color(TEXT));
                                    ui.label(s.calls.to_string());
                                    ui.label(seconds(s.total_ms));
                                    ui.label(seconds(s.median_ms));
                                    let color = if s.errors > 0 { ERR } else { MUTED };
                                    ui.label(RichText::new(s.errors.to_string()).color(color));
                                    ui.end_row();
                                }
                            });
                    });
                }
            });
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

/// Spans as bars on one time axis: a label column, then the bars.
fn waterfall(ui: &mut egui::Ui, spans: &[&Span], last: i64) {
    const ROW: f32 = 20.0;
    const LABEL: f32 = 250.0;
    let shown: Vec<&&Span> = spans.iter().take(500).collect();
    let start = shown.iter().map(|s| s.start).min().unwrap_or(0);
    let end = shown
        .iter()
        .map(|s| s.end().unwrap_or(last))
        .max()
        .unwrap_or(start)
        .max(start + 1);
    let total = (end - start) as f32;
    let w = ui.available_width();
    let bars = (w - LABEL - 70.0).max(120.0);
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(w, 22.0 + ROW * shown.len() as f32),
        Sense::hover(),
    );
    let p = ui.painter().clone();
    let x0 = rect.left() + LABEL;
    // The axis: four or five round ticks.
    let tick = nice_step(total as f64 / 5.0);
    let mut t = 0.0;
    while t <= total as f64 + 0.5 {
        let x = x0 + bars * (t as f32 / total);
        p.line_segment(
            [
                egui::pos2(x, rect.top() + 16.0),
                egui::pos2(x, rect.bottom()),
            ],
            Stroke::new(1.0, BORDER),
        );
        p.text(
            egui::pos2(x, rect.top()),
            Align2::CENTER_TOP,
            seconds(t as u64),
            FontId::proportional(11.0),
            MUTED,
        );
        t += tick;
    }
    for (row, s) in shown.iter().enumerate() {
        let y = rect.top() + 22.0 + ROW * row as f32;
        let indent = 14.0 * s.depth as f32;
        let (color, ink) = match s.kind {
            SpanKind::Turn => (BORDER, MUTED),
            SpanKind::Model => (TEXT, TEXT),
            SpanKind::Tool => (COPPER, ACCENT),
            SpanKind::Http => (SAGE, OK),
            SpanKind::Agent => (SAGE.gamma_multiply(0.6), OK),
        };
        let label = match s.kind {
            SpanKind::Turn => format!("Turn {}", s.turn + 1),
            _ => s.label.clone(),
        };
        p.text(
            egui::pos2(rect.left() + indent, y + ROW / 2.0),
            Align2::LEFT_CENTER,
            super::one_line(&label, 34 - 2 * s.depth as usize),
            if s.kind == SpanKind::Http {
                FontId::monospace(11.0)
            } else {
                FontId::proportional(12.5)
            },
            ink,
        );
        let a = x0 + bars * ((s.start - start) as f32 / total);
        let b = x0 + bars * ((s.end().unwrap_or(last) - start) as f32 / total);
        let h = if s.kind == SpanKind::Http { 6.0 } else { 12.0 };
        let bar = egui::Rect::from_min_max(
            egui::pos2(a, y + (ROW - h) / 2.0),
            egui::pos2(b.max(a + 2.0), y + (ROW + h) / 2.0),
        );
        p.rect_filled(bar, CornerRadius::same(3), color);
        if !s.ok {
            p.rect_stroke(
                bar,
                CornerRadius::same(3),
                Stroke::new(1.5, ERR),
                egui::StrokeKind::Outside,
            );
        }
        let took = match s.ms {
            Some(ms) => seconds(ms),
            None => "running".into(),
        };
        p.text(
            egui::pos2(bar.right() + 6.0, y + ROW / 2.0),
            Align2::LEFT_CENTER,
            took.clone(),
            FontId::proportional(11.0),
            MUTED,
        );
        let hit = egui::Rect::from_min_max(
            egui::pos2(rect.left(), y),
            egui::pos2(rect.right(), y + ROW),
        );
        ui.interact(hit, ui.id().with(("span", row)), Sense::hover())
            .on_hover_text(format!(
                "{label}\nstarts at {} · took {took}{}",
                seconds((s.start - start).max(0) as u64),
                if s.ok { "" } else { " · failed" }
            ));
    }
}

/// A round step near `raw` milliseconds: 1, 2 or 5 times a power of ten.
fn nice_step(raw: f64) -> f64 {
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

/// Tiles in rows of equal width, as many to a row as fit.
fn tiles(ui: &mut egui::Ui, cells: &[(&str, String)]) {
    const GAP: f32 = 10.0;
    const MIN: f32 = 120.0;
    let w = ui.available_width();
    let per = (((w + GAP) / (MIN + GAP)).floor() as usize).clamp(1, cells.len().max(1));
    let tile_w = (w - GAP * (per - 1) as f32) / per as f32;
    for row in cells.chunks(per) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = GAP;
            for (label, value) in row {
                ui.allocate_ui_with_layout(
                    egui::vec2(tile_w, 64.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(tile_w);
                        tile(ui, label, value);
                    },
                );
            }
        });
        ui.add_space(GAP);
    }
}

fn tile(ui: &mut egui::Ui, label: &str, value: &str) {
    egui::Frame::new()
        .fill(ASSISTANT_FILL)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                ui.label(RichText::new(label).small().strong().color(MUTED));
                ui.label(RichText::new(value).size(19.0).strong().color(STRONG));
            });
        });
}

fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(ASSISTANT_FILL)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        });
}

fn fact(ui: &mut egui::Ui, head: &str, text: String) {
    ui.label(RichText::new(head).small().strong().color(MUTED));
    ui.label(RichText::new(text).color(TEXT));
    ui.end_row();
}

/// One row in the tool list; true when clicked.
fn tool_row(ui: &mut egui::Ui, t: &ToolSpec, saved: bool, picked: Option<&str>) -> bool {
    let on = picked == Some(t.name.as_str());
    let short_name = match &t.chest {
        Some(c) => t.name.strip_prefix(&format!("{c}_")).unwrap_or(&t.name),
        None => &t.name,
    };
    let r = ui
        .horizontal(|ui| {
            if saved {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), Sense::hover());
                ui.painter().circle_filled(rect.center(), 3.5, COPPER);
            }
            let text = RichText::new(short_name).color(if saved { TEXT } else { MUTED });
            ui.selectable_label(on, text)
        })
        .inner;
    let clicked = r.clicked();
    r.on_hover_text(&t.description);
    clicked
}

fn title_of(spec: &ToolSpec) -> String {
    let short = match &spec.chest {
        Some(c) => spec
            .name
            .strip_prefix(&format!("{c}_"))
            .unwrap_or(&spec.name),
        None => &spec.name,
    };
    let t = short.replace('_', " ");
    let mut c = t.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => t,
    }
}

fn inputs_of(spec: &ToolSpec) -> String {
    let required: Vec<&str> = spec.input_schema["required"]
        .as_array()
        .map(|r| r.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let names: Vec<String> = spec.input_schema["properties"]
        .as_object()
        .map(|p| {
            p.iter()
                .map(|(k, v)| {
                    let ty = v["type"].as_str().unwrap_or("any");
                    let opt = if required.contains(&k.as_str()) {
                        ""
                    } else {
                        "?"
                    };
                    format!("{k}{opt}: {ty}")
                })
                .collect()
        })
        .unwrap_or_default();
    if names.is_empty() {
        "nothing".into()
    } else {
        names.join(", ")
    }
}

/// A tool's source in the dark, Lua coloured.
fn source_panel(ui: &mut egui::Ui, lang: &str, src: &str) {
    egui::Frame::new()
        .fill(CODE_FILL)
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("SOURCE").small().strong().color(DIM));
                ui.label(RichText::new(lang).small().color(DIM));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{} lines", src.lines().count()))
                            .small()
                            .color(DIM),
                    );
                });
            });
            ui.add_space(6.0);
            let job = if lang == "lua" {
                lua_job(src)
            } else {
                let mut j = LayoutJob::default();
                j.append(src, 0.0, code_format(CODE_TEXT));
                j
            };
            ui.add(egui::Label::new(job).selectable(true));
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

    #[test]
    fn axis_steps_are_round() {
        assert_eq!(nice_step(180.0), 200.0);
        assert_eq!(nice_step(4100.0), 5000.0);
        assert_eq!(nice_step(0.2), 1.0);
    }
}
