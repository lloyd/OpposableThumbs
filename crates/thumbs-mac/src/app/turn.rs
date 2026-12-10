//! One bubble per turn, under the question that started it: what ran, rolled
//! up by the kind of tool it was, what is running now, and the turn's
//! waterfall when it is opened.  Every call stays one click away, so the
//! harness is as easy to debug as before; it just isn't in the way.

use eframe::egui::{self, Color32, CornerRadius, FontId, Margin, RichText, Sense, Stroke};

use super::tools::{BUILT_IN, group_of, is_saved};
use super::{ACCENT, App, BORDER, COPPER, ERR, MUTED, TEXT, args_summary, one_line, seconds};

const SAGE: Color32 = Color32::from_rgb(0xa7, 0xc6, 0xa0);
use crate::state::{Item, ToolRow};

/// The kinds the bubble counts.  A tool's kind comes from the node's own
/// list, so it holds for any tool any node has, not just the demo's.
#[derive(Default)]
pub(super) struct Tally {
    pub blocks: usize,
    pub tools: usize,
    pub other: usize,
    pub failed: usize,
    pub saved: usize,
}

impl App {
    fn tally(&self, items: &[&Item]) -> Tally {
        let mut t = Tally::default();
        for item in items {
            match item {
                Item::Tool(row) => {
                    match self.chat.tool(&row.tool) {
                        Some(s) if is_saved(s) => t.tools += 1,
                        Some(s) if group_of(s) != BUILT_IN => t.blocks += 1,
                        _ => t.other += 1,
                    }
                    t.failed += usize::from(row.result.as_ref().is_some_and(|r| !r.ok));
                }
                Item::ToolCard { .. } => t.saved += 1,
                _ => {}
            }
        }
        t
    }

    /// The bubble for turn `turn`, from the workspace items it gathered.
    /// `live` while the turn runs.
    pub(super) fn turn_bubble(&self, ui: &mut egui::Ui, turn: usize, items: &[&Item], live: bool) {
        let tally = self.tally(items);
        let rows: Vec<&ToolRow> = items
            .iter()
            .filter_map(|i| match i {
                Item::Tool(r) => Some(r),
                _ => None,
            })
            .collect();
        let running: Vec<&ToolRow> = rows
            .iter()
            .copied()
            .filter(|r| r.result.is_none())
            .collect();
        let step = items.iter().rev().find_map(|i| match i {
            Item::Status { text } => Some(text.as_str()),
            _ => None,
        });
        let tl = &self.chat.timeline;
        let wall = tl.rollup(Some(turn)).wall_ms;
        let elapsed = if live {
            let started = tl
                .of_turn(Some(turn))
                .first()
                .and_then(|s| tl.origin.map(|o| o + s.start));
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
            started.map_or(wall, |s| (now - s).max(0) as u64)
        } else {
            wall
        };

        let id = egui::Id::new(("turn_bubble", &self.chat.session, turn));
        let mut open: bool = ui.ctx().data(|d| d.get_temp(id)).unwrap_or(false);
        let shown = ui.ctx().animate_bool_with_time(id.with("anim"), open, 0.18);

        let frame = egui::Frame::new()
            .fill(Color32::WHITE)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 4.0;
                // The line that says it all.
                let head = ui.horizontal(|ui| {
                    let color = if live {
                        COPPER
                    } else if tally.failed > 0 {
                        ERR
                    } else {
                        SAGE
                    };
                    let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 4.0, color);
                    let lead = if live {
                        format!("Working · {}", seconds(elapsed))
                    } else {
                        format!("Done in {}", seconds(elapsed))
                    };
                    ui.label(RichText::new(lead).size(13.0).color(TEXT));
                    let mut parts = Vec::new();
                    let n = |k: usize, one: &str, many: &str| {
                        format!("{k} {}", if k == 1 { one } else { many })
                    };
                    if tally.blocks > 0 {
                        parts.push(n(tally.blocks, "building block", "building blocks"));
                    }
                    if tally.tools > 0 {
                        parts.push(n(tally.tools, "tool", "tools"));
                    }
                    if tally.other > 0 {
                        parts.push(n(tally.other, "other step", "other steps"));
                    }
                    if parts.is_empty() && !live {
                        parts.push("no tools".into());
                    }
                    if !parts.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("· {}", parts.join(" · ")))
                                    .size(13.0)
                                    .color(MUTED),
                            )
                            .truncate(),
                        );
                    }
                    if tally.saved > 0 {
                        ui.label(
                            RichText::new(format!("+{} saved", tally.saved))
                                .size(13.0)
                                .color(ACCENT),
                        );
                    }
                    if tally.failed > 0 {
                        ui.label(
                            RichText::new(format!("{} failed", tally.failed))
                                .size(13.0)
                                .color(ERR),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let word = if open { "Hide ⌃" } else { "Details ›" };
                        ui.label(RichText::new(word).size(12.0).color(MUTED));
                    });
                });
                // What is running now: every call still out, then the step.
                if live {
                    for r in &running {
                        ui.horizontal(|ui| {
                            ui.add_space(18.0);
                            ui.add(egui::Spinner::new().size(10.0).color(COPPER));
                            // Which site it reaches, at a glance.
                            let host = self
                                .chat
                                .tools
                                .iter()
                                .find(|t| t.name == r.tool)
                                .and_then(|t| t.domains.first());
                            if let Some(h) = host {
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(14.0, 14.0),
                                    egui::Sense::hover(),
                                );
                                self.site_icon(ui, rect, h);
                            }
                            ui.label(
                                RichText::new(&r.tool)
                                    .font(FontId::monospace(12.0))
                                    .color(ACCENT),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(one_line(&args_summary(&r.args), 80))
                                        .font(FontId::monospace(12.0))
                                        .color(MUTED),
                                )
                                .truncate(),
                            );
                        });
                    }
                    if running.is_empty()
                        && let Some(step) = step
                    {
                        ui.horizontal(|ui| {
                            ui.add_space(18.0);
                            ui.add(
                                egui::Label::new(RichText::new(step).size(12.0).color(MUTED))
                                    .truncate(),
                            );
                        });
                    }
                }
                // The deep view: the waterfall, then every call.
                if shown > 0.0 {
                    ui.add_space(6.0 * shown);
                    ui.multiply_opacity(shown);
                    let spans = tl.of_turn(Some(turn));
                    if !spans.is_empty() {
                        let heading = (format!("Turn {} waterfall", turn + 1), None);
                        super::sessions::waterfall(ui, &spans, tl.last, true, &heading);
                        ui.add_space(6.0);
                    }
                    for (n, r) in rows.iter().enumerate() {
                        super::tool_ui(ui, n, r);
                    }
                    for item in items {
                        match item {
                            Item::Requests { .. } | Item::ToolsAdded { .. } | Item::Note { .. } => {
                                super::item_ui(ui, 0, item)
                            }
                            _ => {}
                        }
                    }
                }
                head.response
            });
        // The head line opens and closes the details.
        let head = frame.inner;
        let hit = ui
            .interact(head.rect, id.with("click"), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        hit.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Turn details")
        });
        if hit.clicked() {
            open = !open;
            ui.ctx().data_mut(|d| d.insert_temp(id, open));
        }
    }
}
