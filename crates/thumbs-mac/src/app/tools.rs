//! Tools: every tool the node has, grouped by the site it reaches, and the
//! picked one in full, laid out as the design's Tools board: a 288 px list
//! on parchment beside the tool, its numbers, what it takes and reaches, and
//! the Lua it runs.

use std::collections::BTreeMap;

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Layout, Margin, RichText, ScrollArea, Sense,
    Stroke, epaint::Shadow,
};
use thumbs_proto::{ClientMsg, ToolSpec};

use super::views::{View, WORKSHOP, lua_job};
use super::{ACCENT, App, BORDER, COPPER, MUTED, OK, TEXT, seconds, serif};
use crate::timeline::{SpanKind, ToolStat};

const PARCHMENT: Color32 = Color32::from_rgb(0xef, 0xeb, 0xe1);
const FIELD_LINE: Color32 = Color32::from_rgb(0xc9, 0xcf, 0xc3);
const TRACK: Color32 = Color32::from_rgb(0xe3, 0xde, 0xd1);
const SAGE: Color32 = Color32::from_rgb(0xa7, 0xc6, 0xa0);
const GUTTER: Color32 = Color32::from_rgb(0x7f, 0x8b, 0x80);
const SOURCE_HEAD: Color32 = Color32::from_rgb(0xa8, 0xb2, 0xa8);
const SOURCE_RULE: Color32 = Color32::from_rgb(0x2e, 0x38, 0x30);
const BUILT_IN: &str = "built in";
/// The most rows one open group of operations draws; search narrows it.
const OPS_SHOWN: usize = 300;

/// Which tools the list shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    Saved,
    Mapped,
}

/// A tool the model wrote and saved, as opposed to an operation mapped
/// from an API or one built into the node.
pub fn is_saved(t: &ToolSpec) -> bool {
    matches!(t.source.as_str(), "lua" | "script")
}

/// The site a tool belongs to: the host it reaches (api.github.com is
/// github), else its connection, else the node itself.  Several
/// connections to one site are one group.
pub fn group_of(t: &ToolSpec) -> String {
    match (t.domains.first(), &t.chest) {
        (Some(host), _) => site_of(host),
        (None, Some(c)) => c.clone(),
        (None, None) => BUILT_IN.into(),
    }
}

pub fn site_of(host: &str) -> String {
    let h = host
        .split(':')
        .next()
        .unwrap_or(host)
        .trim_start_matches("api.")
        .trim_start_matches("www.");
    h.strip_suffix(".com").unwrap_or(h).to_string()
}

/// A tool's name for people: its group's prefix gone, words spaced and
/// the first one capitalised.
pub fn title_of(t: &ToolSpec) -> String {
    let group = group_of(t);
    let short = t.name.strip_prefix(&format!("{group}_")).unwrap_or(&t.name);
    let words = short.replace('_', " ");
    let mut c = words.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => words,
    }
}

/// Every call of `name`, oldest first: other sessions' from the node's
/// traces, then this session's as they happen.  Each says where it ran.
pub(super) fn durations(app: &App, name: &str) -> Vec<(String, u64, bool)> {
    let here = &app.chat.session;
    let mut runs: Vec<(String, u64, bool)> = app
        .chat
        .runs
        .get(name)
        .into_iter()
        .flatten()
        .filter(|r| &r.session != here)
        .map(|r| (r.session.clone(), r.ms, r.ok))
        .collect();
    runs.extend(
        app.chat
            .timeline
            .spans
            .iter()
            .filter(|s| s.kind == SpanKind::Tool && s.label == name)
            .filter_map(|s| s.ms.map(|ms| (format!("turn {}", s.turn + 1), ms, s.ok))),
    );
    runs
}

fn p95(mut ms: Vec<u64>) -> Option<u64> {
    if ms.is_empty() {
        return None;
    }
    ms.sort_unstable();
    let i = ((ms.len() as f64) * 0.95).ceil() as usize;
    Some(ms[i.clamp(1, ms.len()) - 1])
}

impl App {
    pub(super) fn tools_view(&mut self, ui: &mut egui::Ui) {
        let full = ui.available_rect_before_wrap();
        let list = egui::Rect::from_min_size(full.min, egui::vec2(288.0, full.height()));
        ui.painter()
            .rect_filled(list, CornerRadius::ZERO, PARCHMENT);
        ui.painter()
            .vline(list.right(), list.y_range(), Stroke::new(1.0, BORDER));
        let mut picked = None;
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(list.shrink2(egui::vec2(12.0, 16.0))),
            |ui| picked = self.tool_list(ui),
        );
        if let Some(name) = picked {
            self.pick_tool(name);
        }
        let detail = egui::Rect::from_min_max(egui::pos2(list.right() + 1.0, full.top()), full.max);
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(detail.shrink2(egui::vec2(24.0, 20.0))),
            |ui| self.tool_detail(ui),
        );
        ui.allocate_rect(full, Sense::hover());
    }

    /// Picks a tool and asks the node for its source and its runs in every
    /// session, each time, so the numbers are fresh.
    pub(super) fn pick_tool(&mut self, name: String) {
        if self.tool_pick.as_ref() != Some(&name) {
            self.conn.send(ClientMsg::ToolSource { name: name.clone() });
        }
        self.tool_pick = Some(name);
    }

    fn tool_list(&mut self, ui: &mut egui::Ui) -> Option<String> {
        let total = self.chat.tools.len();
        search(ui, &mut self.tool_query, total);
        ui.add_space(8.0);
        let saved_n = self.chat.tools.iter().filter(|t| is_saved(t)).count();
        let mapped_n = self
            .chat
            .tools
            .iter()
            .filter(|t| !is_saved(t) && group_of(t) != BUILT_IN)
            .count();
        segmented(
            ui,
            &mut self.tool_filter,
            &[
                (Filter::All, "All".to_string()),
                (Filter::Saved, format!("Tools · {saved_n}")),
                (Filter::Mapped, format!("Building blocks · {mapped_n}")),
            ],
        );
        ui.add_space(6.0);
        legend(ui);
        ui.add_space(4.0);
        let r = ui.available_rect_before_wrap();
        ui.painter()
            .hline(r.x_range(), r.top(), Stroke::new(1.0, BORDER));
        ui.add_space(6.0);

        let query = self.tool_query.trim().to_lowercase();
        let mut groups: BTreeMap<String, Vec<&ToolSpec>> = BTreeMap::new();
        for t in &self.chat.tools {
            let keep = match self.tool_filter {
                Filter::All => true,
                Filter::Saved => is_saved(t),
                Filter::Mapped => !is_saved(t) && group_of(t) != BUILT_IN,
            };
            let hit = query.is_empty()
                || t.name.to_lowercase().contains(&query)
                || t.description.to_lowercase().contains(&query);
            if keep && hit {
                groups.entry(group_of(t)).or_default().push(t);
            }
        }
        // Sites with tools first, then the rest, the node's own last.
        let mut names: Vec<String> = groups.keys().cloned().collect();
        names.sort_by_key(|n| {
            let saved = groups[n].iter().any(|t| is_saved(t));
            (n == BUILT_IN, !saved, n.clone())
        });
        let stats: BTreeMap<String, ToolStat> = self
            .chat
            .timeline
            .tool_stats(None)
            .into_iter()
            .map(|s| (s.name.clone(), s))
            .collect();
        let mut picked = None;
        ScrollArea::vertical()
            .id_salt("tool_list")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // Room at the right for the bar when it shows.
                ui.set_max_width(ui.available_width() - 8.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                if self.chat.tools.is_empty() {
                    ui.label(RichText::new("Asking the node for its tools…").color(MUTED));
                }
                for name in &names {
                    let tools = &groups[name];
                    let (saved, rest): (Vec<&&ToolSpec>, Vec<&&ToolSpec>) =
                        tools.iter().partition(|t| is_saved(t));
                    let host = tools.iter().find_map(|t| t.domains.first()).cloned();
                    let count = if name == BUILT_IN {
                        format!("{} built in", rest.len())
                    } else if saved.is_empty() {
                        "no tools yet".into()
                    } else {
                        format!(
                            "{} {}",
                            saved.len(),
                            if saved.len() == 1 { "tool" } else { "tools" }
                        )
                    };
                    let default_open = name != BUILT_IN || !query.is_empty();
                    let open = default_open != self.tool_flip.contains(name);
                    if group_head(ui, name, host.as_deref(), &count, open)
                        && !self.tool_flip.remove(name)
                    {
                        self.tool_flip.insert(name.clone());
                    }
                    if !open {
                        continue;
                    }
                    // The group's rows hang off a rule under its chevron.
                    let body = egui::Frame::new()
                        .inner_margin(Margin {
                            left: 21,
                            right: 0,
                            top: 0,
                            bottom: 6,
                        })
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            for t in &saved {
                                let sub = match stats.get(&t.name) {
                                    Some(s) => format!(
                                        "used {} {} · {}",
                                        s.calls,
                                        if s.calls == 1 { "time" } else { "times" },
                                        seconds(s.median_ms)
                                    ),
                                    None => "not run yet".into(),
                                };
                                let on = self.tool_pick.as_deref() == Some(t.name.as_str());
                                if saved_row(ui, &title_of(t), &sub, on) {
                                    picked = Some(t.name.clone());
                                }
                            }
                            if rest.is_empty() {
                                return;
                            }
                            if name == BUILT_IN {
                                for t in &rest {
                                    let on = self.tool_pick.as_deref() == Some(t.name.as_str());
                                    if op_row(ui, &t.name, on) {
                                        picked = Some(t.name.clone());
                                    }
                                }
                                return;
                            }
                            let ops_open = !query.is_empty() || self.tool_ops_open.contains(name);
                            if blocks_row(ui, rest.len(), ops_open, !saved.is_empty())
                                && !self.tool_ops_open.remove(name)
                            {
                                self.tool_ops_open.insert(name.clone());
                            }
                            if ops_open {
                                for t in rest.iter().take(OPS_SHOWN) {
                                    let on = self.tool_pick.as_deref() == Some(t.name.as_str());
                                    if op_row(ui, &title_of(t), on) {
                                        picked = Some(t.name.clone());
                                    }
                                }
                                if rest.len() > OPS_SHOWN {
                                    ui.label(
                                        RichText::new(format!(
                                            "{} more: search to narrow",
                                            rest.len() - OPS_SHOWN
                                        ))
                                        .size(12.0)
                                        .color(MUTED),
                                    );
                                }
                            }
                        });
                    let r = body.response.rect;
                    ui.painter().vline(
                        r.left() + 13.0,
                        r.top()..=r.bottom() - 6.0,
                        Stroke::new(1.0, FIELD_LINE),
                    );
                }
            });
        picked
    }

    fn tool_detail(&mut self, ui: &mut egui::Ui) {
        let Some(name) = self.tool_pick.clone() else {
            ui.add_space(120.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("Pick a tool")
                        .font(serif(ui, 26.0))
                        .color(TEXT),
                );
                ui.label(
                    RichText::new("See what it does, how long it takes and the code it runs.")
                        .color(MUTED),
                );
            });
            return;
        };
        let Some(spec) = self.chat.tool(&name).cloned() else {
            ui.label(RichText::new(format!("{name} is gone from the node.")).color(MUTED));
            return;
        };
        let runs = durations(self, &name);
        let ms: Vec<u64> = runs.iter().map(|r| r.1).collect();
        let median = {
            let mut m = ms.clone();
            m.sort_unstable();
            m.get(m.len().saturating_sub(1) / 2).copied()
        };
        let group = group_of(&spec);
        let saved = is_saved(&spec);
        let mut run = false;
        ScrollArea::vertical()
            .id_salt("tool_detail")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                // Header: where it's from, what kind it is, then its name.
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    outline_pill(ui, &group);
                    let kind = if saved {
                        "TOOL · MADE BY THUMBS"
                    } else if group == BUILT_IN {
                        "BUILT IN"
                    } else {
                        "BUILDING BLOCK"
                    };
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if saved {
                        let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.0, COPPER);
                    }
                    ui.label(
                        RichText::new(kind)
                            .size(11.5)
                            .extra_letter_spacing(0.7)
                            .family(egui::FontFamily::Name("semibold".into()))
                            .color(ACCENT),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("Version {}", spec.version))
                            .size(12.0)
                            .color(MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let (text, fill) = if saved {
                            ("Ready", SAGE)
                        } else {
                            ("Available", BORDER)
                        };
                        egui::Frame::new()
                            .fill(fill)
                            .corner_radius(CornerRadius::same(255))
                            .inner_margin(Margin::symmetric(12, 2))
                            .show(ui, |ui| {
                                ui.label(RichText::new(text).size(12.0).color(TEXT));
                            });
                    });
                });
                ui.add_space(2.0);
                ui.label(
                    RichText::new(title_of(&spec))
                        .font(serif(ui, 30.0))
                        .color(TEXT),
                );
                ui.label(
                    RichText::new(&spec.name)
                        .font(FontId::monospace(12.0))
                        .color(MUTED),
                );
                ui.add_space(2.0);
                ui.label(RichText::new(&spec.description).size(14.0).color(TEXT));
                ui.add_space(14.0);

                // The numbers: how often and how fast.
                let last = runs.last().map(|r| r.1);
                ui.columns(4, |cols| {
                    stat(&mut cols[0], &runs.len().to_string(), "", "uses");
                    let (v, u) = split_ms(median);
                    stat(&mut cols[1], &v, u, "typical run");
                    let (v, u) = split_ms(p95(ms.clone()));
                    stat(&mut cols[2], &v, u, "slow runs (p95)");
                    let (v, u) = split_ms(last);
                    stat(&mut cols[3], &v, u, "last run");
                });
                ui.add_space(10.0);

                // What it takes, where it reaches, which version.
                ui.columns(3, |cols| {
                    box_card(&mut cols[0], "Inputs", |ui| inputs(ui, &spec));
                    box_card(&mut cols[1], "Can reach", |ui| {
                        if spec.domains.is_empty() {
                            ui.label(RichText::new("nothing outside the node").size(13.0));
                        } else {
                            for d in &spec.domains {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(d).font(FontId::monospace(12.0)),
                                    )
                                    .truncate(),
                                );
                            }
                        }
                        let ops = self
                            .chat
                            .sources
                            .get(&name)
                            .and_then(|(_, s)| s.as_ref())
                            .map(|s| s.matches("ops.").count());
                        let note = match ops {
                            Some(0) if saved => "makes its own requests".into(),
                            Some(n) if saved => format!(
                                "made from {n} building {} · the harness signs in",
                                if n == 1 { "block" } else { "blocks" }
                            ),
                            _ if group == BUILT_IN => "runs inside the node".into(),
                            _ => "one HTTP request a call".into(),
                        };
                        ui.label(RichText::new(note).size(12.0).color(MUTED));
                    });
                    box_card(&mut cols[2], "Version", |ui| {
                        let lines =
                            self.chat.sources.get(&name).and_then(|(l, s)| {
                                s.as_ref().map(|s| (l.clone(), s.lines().count()))
                            });
                        let text = match lines {
                            Some((lang, n)) => {
                                format!(
                                    "Version {} · {n} {} of {}",
                                    spec.version,
                                    if n == 1 { "line" } else { "lines" },
                                    lang_name(&lang)
                                )
                            }
                            None => format!("Version {}", spec.version),
                        };
                        ui.label(RichText::new(text).size(13.0));
                        let errors = runs.iter().filter(|r| !r.2).count();
                        let note = if errors > 0 {
                            format!("{errors} of {} runs failed", runs.len())
                        } else if runs.is_empty() {
                            "not run yet".into()
                        } else {
                            "every run worked".into()
                        };
                        ui.label(RichText::new(note).size(12.0).color(MUTED));
                    });
                });
                ui.add_space(14.0);

                match self.chat.sources.get(&name) {
                    Some((lang, Some(src))) => source_card(ui, lang, src),
                    Some((_, None)) => quiet(ui, "Built into the node: there's no script to show."),
                    None if group == BUILT_IN && !saved => {
                        quiet(ui, "Built into the node: there's no script to show.")
                    }
                    None => quiet(ui, "Asking the node for its source…"),
                }
                ui.add_space(14.0);

                if !runs.is_empty() {
                    runs_table(ui, &runs);
                    ui.add_space(14.0);
                }

                // Run it: the session calls it with these args.
                if self.run_for.as_deref() != Some(name.as_str()) {
                    self.run_for = Some(name.clone());
                    self.run_args = example_args(&spec);
                }
                let w = ui.available_width();
                ui.allocate_ui_with_layout(
                    egui::vec2(w, 40.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.label(RichText::new("Args").size(12.0).color(MUTED));
                        let w = (ui.available_width() - 110.0).max(120.0);
                        ui.add_sized(
                            [w, 36.0],
                            egui::TextEdit::singleline(&mut self.run_args)
                                .font(FontId::monospace(12.0))
                                .margin(Margin::symmetric(12, 9)),
                        );
                        let b = egui::Button::new(RichText::new("▶  Run").size(13.0).color(TEXT))
                            .fill(COPPER)
                            .corner_radius(CornerRadius::same(255))
                            .min_size(egui::vec2(88.0, 36.0));
                        run = ui.add(b).clicked();
                    },
                );
            });
        if run {
            let text = format!(
                "Call {name} with {} and show me what it returns.",
                self.run_args.trim()
            );
            self.conn.send(ClientMsg::Say {
                session: self.chat.session.clone(),
                text,
            });
            self.view = View::Ask;
        }
    }
}

fn quiet(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(13.0).color(MUTED));
}

fn lang_name(lang: &str) -> &str {
    match lang {
        "lua" => "Lua",
        "sh" => "shell",
        other => other,
    }
}

/// `{"username": ""}`-style args from the schema, to fill in.
fn example_args(spec: &ToolSpec) -> String {
    let props = spec.input_schema["properties"].as_object();
    let mut out = serde_json::Map::new();
    for (k, v) in props.into_iter().flatten() {
        let blank = match v["type"].as_str() {
            Some("integer" | "number") => serde_json::json!(0),
            Some("boolean") => serde_json::json!(false),
            _ => serde_json::json!(""),
        };
        out.insert(k.clone(), blank);
    }
    serde_json::Value::Object(out).to_string()
}

fn split_ms(ms: Option<u64>) -> (String, &'static str) {
    match ms {
        None => ("—".into(), ""),
        Some(ms) if ms < 1000 => (ms.to_string(), "ms"),
        Some(ms) => (format!("{:.1}", ms as f64 / 1000.0), "s"),
    }
}

fn white_card() -> egui::Frame {
    egui::Frame::new()
        .fill(Color32::WHITE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(14, 10))
}

fn stat(ui: &mut egui::Ui, value: &str, unit: &str, label: &str) {
    white_card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            ui.label(RichText::new(value).size(22.0).color(TEXT));
            if !unit.is_empty() {
                ui.label(RichText::new(unit).size(13.0).color(MUTED));
            }
        });
        ui.label(RichText::new(label).size(12.0).color(MUTED));
    });
}

fn box_card(ui: &mut egui::Ui, head: &str, add: impl FnOnce(&mut egui::Ui)) {
    white_card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.label(RichText::new(head).size(12.0).color(MUTED));
        add(ui);
    });
}

fn inputs(ui: &mut egui::Ui, spec: &ToolSpec) {
    let required: Vec<&str> = spec.input_schema["required"]
        .as_array()
        .map(|r| r.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let props = spec.input_schema["properties"].as_object();
    let mut any = false;
    for (k, v) in props.into_iter().flatten().take(6) {
        any = true;
        ui.horizontal(|ui| {
            ui.label(RichText::new(k).font(FontId::monospace(12.0)).color(TEXT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let ty = v["type"].as_str().unwrap_or("any");
                ui.label(RichText::new(ty).font(FontId::monospace(12.0)).color(OK));
            });
        });
    }
    let note = if !any {
        "takes nothing".to_string()
    } else if required.is_empty() {
        "all optional".into()
    } else {
        format!("{} required", required.join(", "))
    };
    ui.label(RichText::new(note).size(12.0).color(MUTED));
}

/// The source on the workshop dark: a head with Copy, line numbers, and
/// Lua in the design's colours.
fn source_card(ui: &mut egui::Ui, lang: &str, src: &str) {
    egui::Frame::new()
        .fill(WORKSHOP)
        .corner_radius(CornerRadius::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            egui::Frame::new()
                .inner_margin(Margin::symmetric(14, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("The script · {}", lang_name(lang)))
                                .size(12.0)
                                .color(SOURCE_HEAD),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let copy = ui.add(
                                egui::Label::new(RichText::new("Copy").size(12.0).color(COPPER))
                                    .sense(Sense::click()),
                            );
                            if copy.clicked() {
                                ui.ctx().copy_text(src.to_string());
                            }
                        });
                    });
                });
            let r = ui.min_rect();
            ui.painter()
                .hline(r.x_range(), r.bottom(), Stroke::new(1.0, SOURCE_RULE));
            egui::Frame::new()
                .inner_margin(Margin::symmetric(0, 12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        let n = src.lines().count().max(1);
                        let numbers: String = (1..=n).map(|i| format!("{i:>3}\n")).collect();
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(numbers.trim_end())
                                .font(FontId::monospace(11.5))
                                .line_height(Some(20.0))
                                .color(GUTTER),
                        );
                        ui.add_space(14.0);
                        let mut job = if lang == "lua" {
                            lua_job(src)
                        } else {
                            let mut j = egui::text::LayoutJob::default();
                            j.append(
                                src,
                                0.0,
                                egui::TextFormat {
                                    font_id: FontId::monospace(11.5),
                                    color: super::BONE,
                                    ..Default::default()
                                },
                            );
                            j
                        };
                        for s in &mut job.sections {
                            s.format.font_id.size = 11.5;
                            s.format.line_height = Some(20.0);
                        }
                        job.wrap.max_width = f32::INFINITY;
                        ScrollArea::horizontal().id_salt("source_x").show(ui, |ui| {
                            ui.add(egui::Label::new(job).selectable(true).extend());
                        });
                    });
                });
        });
}

/// Each call this session: which turn, how it went, how long.
fn runs_table(ui: &mut egui::Ui, runs: &[(String, u64, bool)]) {
    let cols = [110.0, 90.0];
    let head = |ui: &mut egui::Ui, a: &str, b: &str, c: &str, color: Color32| {
        ui.horizontal(|ui| {
            ui.add_sized(
                [cols[0], 18.0],
                egui::Label::new(RichText::new(a).size(12.0).color(color)),
            );
            ui.add_sized(
                [cols[1], 18.0],
                egui::Label::new(RichText::new(b).size(12.0).color(color)),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(c).size(12.0).color(color));
            });
        });
    };
    head(ui, "Recent runs", "status", "time", MUTED);
    let rule = |ui: &mut egui::Ui| {
        let r = ui.available_rect_before_wrap();
        ui.painter()
            .hline(r.x_range(), r.top(), Stroke::new(1.0, BORDER));
        ui.add_space(4.0);
    };
    rule(ui);
    for (at, ms, ok) in runs.iter().rev().take(6) {
        ui.horizontal(|ui| {
            ui.add_sized(
                [cols[0], 18.0],
                egui::Label::new(RichText::new(at.as_str()).size(12.0).color(MUTED)),
            );
            let (s, c) = if *ok {
                ("ok", OK)
            } else {
                ("failed", super::ERR)
            };
            ui.add_sized(
                [cols[1], 18.0],
                egui::Label::new(RichText::new(s).size(12.0).color(c)),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(seconds(*ms)).size(12.0).color(TEXT));
            });
        });
        rule(ui);
    }
}

/// The search field: white, rounded, a glass, and how many tools there are.
fn search(ui: &mut egui::Ui, query: &mut String, total: usize) {
    egui::Frame::new()
        .fill(Color32::WHITE)
        .stroke(Stroke::new(1.0, FIELD_LINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(10, 0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_height(36.0);
            ui.horizontal_centered(|ui| {
                let (r, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), Sense::hover());
                let p = ui.painter();
                let s = Stroke::new(1.8, MUTED);
                p.circle_stroke(r.center() - egui::vec2(1.5, 1.5), 4.5, s);
                p.line_segment([r.center() + egui::vec2(2.0, 2.0), r.max], s);
                ui.add(
                    egui::TextEdit::singleline(query)
                        .hint_text(format!("Search {total} tools"))
                        .frame(egui::Frame::NONE)
                        .font(FontId::proportional(13.0))
                        .desired_width(f32::INFINITY),
                );
            });
        });
}

/// The design's segmented control: one track, the picked part on white.
fn segmented(ui: &mut egui::Ui, value: &mut Filter, parts: &[(Filter, String)]) {
    let w = ui.available_width();
    let (track, _) = ui.allocate_exact_size(egui::vec2(w, 32.0), Sense::hover());
    ui.painter()
        .rect_filled(track, CornerRadius::same(9), TRACK);
    let font = FontId::proportional(12.0);
    let widths: Vec<f32> = parts
        .iter()
        .map(|(_, l)| {
            ui.fonts_mut(|f| f.layout_no_wrap(l.clone(), font.clone(), TEXT).size().x) + 16.0
        })
        .collect();
    let spare = ((track.width() - 4.0) - widths.iter().sum::<f32>()).max(0.0) / parts.len() as f32;
    let mut x = track.left() + 2.0;
    for ((f, label), w) in parts.iter().zip(widths) {
        let r = egui::Rect::from_min_size(
            egui::pos2(x, track.top() + 2.0),
            egui::vec2(w + spare, 28.0),
        );
        x += w + spare;
        let resp = ui.interact(r, ui.id().with(label), Sense::click());
        let on = *value == *f;
        if on {
            ui.painter().add(
                Shadow {
                    offset: [0, 1],
                    blur: 2,
                    spread: 0,
                    color: Color32::from_black_alpha(30),
                }
                .as_shape(r, CornerRadius::same(7)),
            );
            ui.painter()
                .rect_filled(r, CornerRadius::same(7), Color32::WHITE);
        } else if resp.hovered() {
            ui.painter()
                .rect_filled(r, CornerRadius::same(7), Color32::from_white_alpha(90));
        }
        ui.painter().text(
            r.center(),
            egui::Align2::CENTER_CENTER,
            label,
            font.clone(),
            TEXT,
        );
        if resp.clicked() {
            *value = *f;
        }
    }
}

/// What the two kinds are, once, above the list.
fn legend(ui: &mut egui::Ui) {
    let line = |ui: &mut egui::Ui, square: bool, head: &str, rest: &str| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, 16.0), Sense::hover());
            let c = egui::pos2(r.center().x, r.top() + 9.0);
            if square {
                ui.painter().rect_stroke(
                    egui::Rect::from_center_size(c, egui::vec2(7.0, 7.0)),
                    CornerRadius::same(2),
                    Stroke::new(1.5, MUTED),
                    egui::StrokeKind::Inside,
                );
            } else {
                ui.painter().circle_filled(c, 4.0, COPPER);
            }
            let mut job = egui::text::LayoutJob::default();
            let fmt = |color| egui::TextFormat {
                font_id: FontId::proportional(12.0),
                color,
                line_height: Some(17.0),
                ..Default::default()
            };
            job.append(head, 0.0, fmt(TEXT));
            job.append(rest, 0.0, fmt(MUTED));
            job.wrap.max_width = ui.available_width();
            ui.add(egui::Label::new(job).wrap());
        });
    };
    egui::Frame::new()
        .inner_margin(Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            line(
                ui,
                false,
                "Tools",
                " do a whole job for you. thumbs makes them and keeps them.",
            );
            line(
                ui,
                true,
                "Building blocks",
                " are the single steps a site offers. Tools are made from them.",
            );
        });
}

/// A site: chevron, its name, the host it reaches, and how many tools.
fn group_head(ui: &mut egui::Ui, name: &str, host: Option<&str>, count: &str, open: bool) -> bool {
    let w = ui.available_width();
    let (r, resp) = ui.allocate_exact_size(egui::vec2(w, 30.0), Sense::click());
    let y = r.center().y;
    let color = if resp.hovered() { TEXT } else { MUTED };
    chevron(ui, egui::pos2(r.left() + 13.0, y), open, 7.0, color);
    let p = ui.painter();
    let count_w = p
        .text(
            egui::pos2(r.right() - 4.0, y),
            egui::Align2::RIGHT_CENTER,
            count,
            FontId::proportional(12.0),
            MUTED,
        )
        .width();
    let room = r.width() - 26.0 - count_w - 16.0;
    let title = one_line(ui, name, 13.0, room);
    let title_w = ui
        .painter()
        .text(
            egui::pos2(r.left() + 26.0, y),
            egui::Align2::LEFT_CENTER,
            &title,
            FontId::new(13.0, egui::FontFamily::Name("semibold".into())),
            TEXT,
        )
        .width();
    if let Some(h) = host {
        let left = room - title_w - 8.0;
        if left > 40.0 {
            let h = one_mono(ui, h, 11.0, left);
            ui.painter().text(
                egui::pos2(r.left() + 26.0 + title_w + 8.0, y),
                egui::Align2::LEFT_CENTER,
                h,
                FontId::monospace(11.0),
                MUTED,
            );
        }
    }
    resp.clicked()
}

/// The way to a site's building blocks: a square, how many, and Browse.
/// Under the site's tools a dashed rule sets it off.
fn blocks_row(ui: &mut egui::Ui, n: usize, open: bool, under_tools: bool) -> bool {
    let w = ui.available_width();
    let (r, resp) = ui.allocate_exact_size(egui::vec2(w, 30.0), Sense::click());
    let p = ui.painter();
    if under_tools {
        p.extend(egui::Shape::dashed_line(
            &[
                r.left_top() + egui::vec2(4.0, 1.0),
                r.right_top() + egui::vec2(-4.0, 1.0),
            ],
            Stroke::new(1.0, FIELD_LINE),
            3.0,
            3.0,
        ));
    }
    if resp.hovered() {
        p.rect_filled(
            r.shrink2(egui::vec2(0.0, 2.0)),
            CornerRadius::same(8),
            Color32::from_white_alpha(120),
        );
    }
    let y = r.center().y + 1.0;
    p.rect_stroke(
        egui::Rect::from_center_size(egui::pos2(r.left() + 14.5, y), egui::vec2(7.0, 7.0)),
        CornerRadius::same(2),
        Stroke::new(1.5, MUTED),
        egui::StrokeKind::Inside,
    );
    let mut job = egui::text::LayoutJob::default();
    let fmt = |color| egui::TextFormat {
        font_id: FontId::proportional(12.0),
        color,
        ..Default::default()
    };
    job.append(&n.to_string(), 0.0, fmt(TEXT));
    job.append(
        if n == 1 {
            " building block"
        } else {
            " building blocks"
        },
        0.0,
        fmt(MUTED),
    );
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    ui.painter().galley(
        egui::pos2(r.left() + 26.0, y - galley.size().y / 2.0),
        galley,
        TEXT,
    );
    let color = if resp.hovered() { TEXT } else { MUTED };
    chevron(ui, egui::pos2(r.right() - 10.0, y), open, 7.0, color);
    ui.painter().text(
        egui::pos2(r.right() - 20.0, y),
        egui::Align2::RIGHT_CENTER,
        if open { "Hide" } else { "Browse" },
        FontId::proportional(12.0),
        color,
    );
    resp.clicked()
}

fn chevron(ui: &egui::Ui, at: egui::Pos2, open: bool, size: f32, color: Color32) {
    let h = size / 2.0;
    let pts = if open {
        vec![
            at + egui::vec2(-h, -h / 2.0),
            at + egui::vec2(0.0, h / 2.0),
            at + egui::vec2(h, -h / 2.0),
        ]
    } else {
        vec![
            at + egui::vec2(-h / 2.0, -h),
            at + egui::vec2(h / 2.0, 0.0),
            at + egui::vec2(-h / 2.0, h),
        ]
    };
    ui.painter()
        .add(egui::Shape::line(pts, Stroke::new(1.8, color)));
}

/// A saved tool: copper dot, its name, and how it has run.  The picked one
/// sits on a white card.
fn saved_row(ui: &mut egui::Ui, title: &str, sub: &str, on: bool) -> bool {
    let w = ui.available_width();
    let (r, resp) = ui.allocate_exact_size(egui::vec2(w, 46.0), Sense::click());
    let p = ui.painter();
    if on {
        p.add(
            Shadow {
                offset: [0, 1],
                blur: 2,
                spread: 0,
                color: Color32::from_black_alpha(14),
            }
            .as_shape(r, CornerRadius::same(8)),
        );
        p.rect(
            r,
            CornerRadius::same(8),
            Color32::WHITE,
            Stroke::new(1.0, BORDER),
            egui::StrokeKind::Inside,
        );
    } else if resp.hovered() {
        p.rect_filled(r, CornerRadius::same(8), Color32::from_white_alpha(120));
    }
    p.circle_filled(egui::pos2(r.left() + 14.5, r.top() + 15.5), 3.5, COPPER);
    let x = r.left() + 26.0;
    let title = one_line(ui, title, 13.0, r.width() - 36.0);
    p.text(
        egui::pos2(x, r.top() + 15.5),
        egui::Align2::LEFT_CENTER,
        title,
        FontId::proportional(13.0),
        TEXT,
    );
    p.text(
        egui::pos2(x, r.top() + 33.0),
        egui::Align2::LEFT_CENTER,
        sub,
        FontId::proportional(12.0),
        MUTED,
    );
    ui.add_space(2.0);
    resp.clicked()
}

fn op_row(ui: &mut egui::Ui, label: &str, on: bool) -> bool {
    let w = ui.available_width();
    let (r, resp) = ui.allocate_exact_size(egui::vec2(w, 24.0), Sense::click());
    let p = ui.painter();
    if on {
        p.rect(
            r,
            CornerRadius::same(6),
            Color32::WHITE,
            Stroke::new(1.0, BORDER),
            egui::StrokeKind::Inside,
        );
    } else if resp.hovered() {
        p.rect_filled(r, CornerRadius::same(6), Color32::from_white_alpha(120));
    }
    let text = one_line(ui, label, 12.0, r.width() - 40.0);
    p.text(
        egui::pos2(r.left() + 26.0, r.center().y),
        egui::Align2::LEFT_CENTER,
        text,
        FontId::proportional(12.0),
        if on { TEXT } else { MUTED },
    );
    resp.clicked()
}

fn outline_pill(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new()
        .fill(Color32::WHITE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(255))
        .inner_margin(Margin::symmetric(10, 0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(12.0).color(TEXT));
        });
}

/// `text` in monospace, cut at the front so the end of a host shows.
fn one_mono(ui: &egui::Ui, text: &str, size: f32, width: f32) -> String {
    let font = FontId::monospace(size);
    let w =
        |s: &str| ui.fonts_mut(|f| f.layout_no_wrap(s.to_string(), font.clone(), TEXT).size().x);
    if w(text) <= width {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    for i in 1..chars.len() {
        let s = format!("…{}", chars[i..].iter().collect::<String>());
        if w(&s) <= width {
            return s;
        }
    }
    String::new()
}

/// `text` cut with an ellipsis to fit `width` at `size`.
fn one_line(ui: &egui::Ui, text: &str, size: f32, width: f32) -> String {
    let font = FontId::proportional(size);
    let fits = |s: &str| {
        ui.fonts_mut(|f| f.layout_no_wrap(s.to_string(), font.clone(), TEXT).size().x) <= width
    };
    if fits(text) {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let s: String = chars[..mid].iter().collect::<String>() + "…";
        if fits(&s) {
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

    fn spec(name: &str, source: &str, domains: &[&str], chest: Option<&str>) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: String::new(),
            input_schema: serde_json::json!({}),
            version: 1,
            source: source.into(),
            domains: domains.iter().map(|d| d.to_string()).collect(),
            chest: chest.map(str::to_string),
            keywords: String::new(),
        }
    }

    #[test]
    fn tools_group_by_the_site_they_reach() {
        let op = spec("github_repos_get", "api", &["api.github.com"], None);
        assert_eq!(group_of(&op), "github");
        assert_eq!(title_of(&op), "Repos get");
        let saved = spec(
            "weather_forecast",
            "lua",
            &["api.weather.gov"],
            Some("weather"),
        );
        assert_eq!(group_of(&saved), "weather.gov");
        let other = spec(
            "x",
            "lua",
            &["www.homeaglow.com"],
            Some("homeaglow_recurring"),
        );
        assert_eq!(group_of(&other), "homeaglow");
        assert_eq!(group_of(&spec("y", "lua", &[], Some("mine"))), "mine");
        assert!(is_saved(&saved));
        assert_eq!(site_of("api.weather.gov"), "weather.gov");
        assert_eq!(group_of(&spec("bash", "", &[], None)), BUILT_IN);
    }

    #[test]
    fn p95_reads_the_slow_end() {
        assert_eq!(p95(vec![]), None);
        assert_eq!(p95(vec![5]), Some(5));
        let ms: Vec<u64> = (1..=100).collect();
        assert_eq!(p95(ms), Some(95));
    }
}
