//! The window.  It reads [`Chat`] and turns clicks and keys into protocol
//! messages, and holds no conversation state of its own.

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Id, Key, KeyboardShortcut, Layout, Margin,
    Modifiers, RichText, ScrollArea, Stroke, TextStyle, TextWrapMode, WidgetText,
};
use thumbs_proto::ClientMsg;

use crate::conn::{Conn, Incoming};
use crate::state::{Chat, Item, ToolRow};

const ACCENT: Color32 = Color32::from_rgb(0x2f, 0x6f, 0xeb);
const USER_FILL: Color32 = Color32::from_rgb(0xdc, 0xe8, 0xff);
const ASSISTANT_FILL: Color32 = Color32::from_rgb(0xf3, 0xf3, 0xf5);
const INBOX_FILL: Color32 = Color32::from_rgb(0xff, 0xf4, 0xd6);
const ERROR_FILL: Color32 = Color32::from_rgb(0xfd, 0xe4, 0xe4);
const OK: Color32 = Color32::from_rgb(0x1f, 0x8a, 0x4c);
const ERR: Color32 = Color32::from_rgb(0xc6, 0x2b, 0x2b);
const BORDER: Color32 = Color32::from_rgb(0xe3, 0xe4, 0xe8);
const MUTED: Color32 = Color32::from_rgb(0x80, 0x84, 0x8c);
const TEXT: Color32 = Color32::from_rgb(0x1d, 0x1f, 0x23);
/// Bubbles stop short of the far edge so who said what reads at a glance.
const BUBBLE_SHARE: f32 = 0.78;

pub struct App {
    chat: Chat,
    conn: Conn,
    url: String,
    input: String,
    urgent: bool,
    status: String,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, url: String, session: String) -> App {
        style(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        let conn = Conn::spawn(url.clone(), session.clone(), move || ctx.request_repaint());
        App::with_conn(conn, url, session)
    }

    /// An app over a link someone else drives, for tests and embedding.
    pub fn with_conn(conn: Conn, url: String, session: String) -> App {
        App {
            chat: Chat::new(&session),
            conn,
            url,
            input: String::new(),
            urgent: false,
            status: "connecting".into(),
        }
    }

    fn pump(&mut self) {
        while let Ok(incoming) = self.conn.incoming.try_recv() {
            match incoming {
                Incoming::Connected { session } => {
                    self.chat.reset(&session);
                    self.chat.connected = true;
                    self.status = "connected".into();
                }
                Incoming::Disconnected { reason } => {
                    self.chat.connected = false;
                    self.status = format!("reconnecting: {reason}");
                }
                Incoming::Msg(msg) => self.chat.apply(msg),
            }
        }
    }

    fn submit(&mut self) {
        let text = self.input.trim().to_string();
        if text.is_empty() || !self.chat.connected {
            return;
        }
        let session = self.chat.session.clone();
        self.conn.send(if self.chat.working {
            ClientMsg::Steer {
                session,
                text,
                urgent: self.urgent,
            }
        } else {
            ClientMsg::Say { session, text }
        });
        self.input.clear();
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let mut picked = self.chat.session.clone();
            egui::ComboBox::from_id_salt("session")
                .selected_text(&picked)
                .width(140.0)
                .show_ui(ui, |ui| {
                    for s in &self.chat.sessions {
                        let label = match &s.name {
                            Some(n) if n != &s.id => format!("{}  ({n})", s.id),
                            _ => s.id.clone(),
                        };
                        ui.selectable_value(&mut picked, s.id.clone(), label);
                    }
                });
            if picked != self.chat.session {
                self.chat.reset(&picked);
                self.conn.switch(picked);
            }
            if !self.chat.model.is_empty() {
                ui.label(RichText::new(&self.chat.model).color(MUTED));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let color = if self.chat.connected { OK } else { ERR };
                let (rect, dot) =
                    ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                ui.painter().circle_filled(rect.center(), 4.5, color);
                dot.on_hover_text(format!("{} ({})", self.status, self.url));
                if self.chat.tokens_in > 0 {
                    let cache = self.chat.cache_pct().unwrap_or(0);
                    ui.label(
                        RichText::new(format!(
                            "{} in · {} out · {cache}% cached",
                            short(self.chat.tokens_in),
                            short(self.chat.tokens_out)
                        ))
                        .color(MUTED),
                    );
                }
                if self.chat.working {
                    ui.label(RichText::new("working").color(ACCENT));
                    ui.add(egui::Spinner::new().size(14.0).color(ACCENT));
                } else if self.chat.connected {
                    ui.label(RichText::new("idle").color(MUTED));
                } else {
                    ui.label(RichText::new("offline").color(MUTED));
                }
            });
        });
    }

    fn composer(&mut self, ui: &mut egui::Ui) {
        let id = Id::new("composer");
        let focused = ui.memory(|m| m.has_focus(id));
        let send = focused
            && ui.input_mut(|i| !i.modifiers.shift && i.consume_key(Modifiers::NONE, Key::Enter));
        let hint = if self.chat.working {
            "Steer the agent while it works…"
        } else {
            "Message the agent  (Enter sends, Shift+Enter adds a line)"
        };
        let edit = egui::TextEdit::multiline(&mut self.input)
            .id(id)
            .hint_text(hint)
            .desired_rows(3)
            .desired_width(f32::INFINITY)
            .margin(Margin::symmetric(12, 10))
            .frame(
                egui::Frame::new()
                    .fill(ASSISTANT_FILL)
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(CornerRadius::same(10)),
            )
            .return_key(KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter));
        let response = ui.add(edit);
        if !self.chat.connected && !focused && self.input.is_empty() {
            response.on_hover_text("Not connected to a node yet");
        }
        ui.add_space(6.0);
        let mut clicked_send = false;
        ui.horizontal(|ui| {
            let urgent = ui
                .checkbox(&mut self.urgent, "Urgent")
                .on_hover_text("An urgent steer cuts off the model call in progress");
            // Toggling mid-sentence shouldn't cost the user their place in the composer.
            if urgent.changed() {
                ui.memory_mut(|m| m.request_focus(id));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = if self.chat.working { "Steer" } else { "Send" };
                let button = egui::Button::new(RichText::new(label).color(Color32::WHITE))
                    .fill(ACCENT)
                    .corner_radius(CornerRadius::same(6));
                clicked_send = ui.add_enabled(self.chat.connected, button).clicked();
                let stop = ui.add_enabled(self.chat.working, egui::Button::new("Stop"));
                if stop.clicked() {
                    self.conn.send(ClientMsg::Cancel {
                        session: self.chat.session.clone(),
                    });
                }
            });
        });
        if send || clicked_send {
            self.submit();
            ui.memory_mut(|m| m.request_focus(id));
        }
    }

    fn transcript(&mut self, ui: &mut egui::Ui) {
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.add_space(8.0);
                if self.chat.items.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(40.0);
                        let text = if self.chat.connected {
                            format!("Session {} is empty.  Say something.", self.chat.session)
                        } else {
                            format!("Looking for a node at {}…", self.url)
                        };
                        ui.label(RichText::new(text).color(MUTED));
                    });
                }
                for (n, item) in self.chat.items.iter().enumerate() {
                    item_ui(ui, n, item);
                    ui.add_space(8.0);
                }
                ui.add_space(4.0);
            });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

impl App {
    pub fn draw(&mut self, ui: &mut egui::Ui) {
        self.pump();
        let bar = egui::Frame::new()
            .fill(Color32::WHITE)
            .inner_margin(Margin::symmetric(16, 10));
        egui::Panel::top("header")
            .frame(bar)
            .show(ui, |ui| self.header(ui));
        egui::Panel::bottom("composer")
            .frame(bar.inner_margin(Margin::same(14)))
            .resizable(false)
            .show(ui, |ui| self.composer(ui));
        let body = egui::Frame::new()
            .fill(Color32::from_rgb(0xfa, 0xfa, 0xfb))
            .inner_margin(Margin::symmetric(18, 0));
        egui::CentralPanel::default_margins()
            .frame(body)
            .show(ui, |ui| self.transcript(ui));
    }
}

fn item_ui(ui: &mut egui::Ui, n: usize, item: &Item) {
    match item {
        Item::User { text } => bubble(ui, true, USER_FILL, None, text),
        Item::Assistant { text, .. } => bubble(ui, false, ASSISTANT_FILL, None, text),
        Item::Inbox { from, text, urgent } => {
            let who = if *urgent {
                format!("{from} · urgent")
            } else {
                from.clone()
            };
            bubble(ui, false, INBOX_FILL, Some(&who), text)
        }
        Item::Ask { text } => bubble(ui, false, INBOX_FILL, Some("the agent asks"), text),
        Item::Error { text } => bubble(ui, false, ERROR_FILL, Some("error"), text),
        Item::Note { text } => {
            ui.label(RichText::new(text).small().color(MUTED));
        }
        Item::Tool(row) => tool_ui(ui, n, row),
    }
}

fn bubble(ui: &mut egui::Ui, mine: bool, fill: Color32, who: Option<&str>, text: &str) {
    let max = ui.available_width() * BUBBLE_SHARE;
    let body = WidgetText::from(RichText::new(text).color(TEXT)).into_galley(
        ui,
        Some(TextWrapMode::Wrap),
        max,
        TextStyle::Body,
    );
    let who = who.map(|w| {
        WidgetText::from(RichText::new(w).small().strong().color(MUTED)).into_galley(
            ui,
            Some(TextWrapMode::Truncate),
            max,
            TextStyle::Small,
        )
    });
    // Measured up front because a wrapping label otherwise takes every pixel it's offered.
    let width = who
        .as_ref()
        .map_or(0.0, |w| w.size().x)
        .max(body.size().x)
        .ceil();
    let layout = if mine {
        Layout::right_to_left(Align::Min)
    } else {
        Layout::left_to_right(Align::Min)
    };
    ui.with_layout(layout, |ui| {
        egui::Frame::new()
            .fill(fill)
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(width);
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    if let Some(who) = who {
                        ui.label(who);
                    }
                    ui.add(egui::Label::new(body).selectable(true));
                });
            });
    });
}

fn tool_ui(ui: &mut egui::Ui, n: usize, row: &ToolRow) {
    let id = Id::new(("tool", n, &row.call_id));
    let state =
        egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, false);
    let mono = FontId::monospace(12.5);
    egui::Frame::new()
        .stroke(Stroke::new(1.0, BORDER))
        .fill(Color32::WHITE)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            state
                .show_header(ui, |ui| {
                    ui.label(
                        RichText::new(&row.tool)
                            .font(mono.clone())
                            .strong()
                            .color(TEXT),
                    );
                    let args = one_line(&row.args, 60);
                    ui.label(RichText::new(args).font(mono.clone()).color(MUTED));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        match &row.result {
                            Some(r) => {
                                ui.label(
                                    RichText::new(format!("{} ms", r.ms)).small().color(MUTED),
                                );
                                let (word, color) = if r.ok { ("ok", OK) } else { ("err", ERR) };
                                ui.label(RichText::new(word).strong().color(color));
                                ui.label(
                                    RichText::new(one_line(&r.preview, 36))
                                        .font(mono.clone())
                                        .color(MUTED),
                                );
                            }
                            None => {
                                ui.add(egui::Spinner::new().size(12.0));
                            }
                        }
                    });
                })
                .body(|ui| {
                    ui.label(RichText::new("args").small().color(MUTED));
                    ui.add(
                        egui::Label::new(RichText::new(&row.args).font(mono.clone()))
                            .wrap()
                            .selectable(true),
                    );
                    if let Some(r) = &row.result {
                        ui.add_space(4.0);
                        ui.label(RichText::new("result").small().color(MUTED));
                        ui.add(
                            egui::Label::new(RichText::new(&r.preview).font(mono.clone()))
                                .wrap()
                                .selectable(true),
                        );
                    }
                });
        });
}

fn style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Light);
    ctx.all_styles_mut(|s| {
        s.text_styles
            .insert(TextStyle::Body, FontId::proportional(15.0));
        s.text_styles
            .insert(TextStyle::Button, FontId::proportional(14.0));
        s.text_styles
            .insert(TextStyle::Small, FontId::proportional(12.0));
        s.text_styles
            .insert(TextStyle::Monospace, FontId::monospace(13.0));
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(12.0, 5.0);
        s.visuals.selection.bg_fill = USER_FILL;
    });
}

/// The first line of `s`, cut to `max` characters, for row previews.
pub fn one_line(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// Token counts as people say them: 950, 12.3k, 4.1M.
pub fn short(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conn::Command;
    use egui::accesskit::Role;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::sync::mpsc;
    use thumbs_proto::{Event, EventKind, ServerMsg};

    #[test]
    fn enter_says_when_idle_steers_when_working_and_stop_cancels() {
        let (commands, sent) = mpsc::channel();
        let (node, incoming) = mpsc::channel();
        node.send(Incoming::Connected {
            session: "main".into(),
        })
        .unwrap();
        let app = App::with_conn(
            Conn::from_channels(commands, incoming),
            "ws://test".into(),
            "main".into(),
        );
        let mut h = Harness::new_ui_state(|ui, app: &mut App| app.draw(ui), app);
        h.step();

        h.get_by_role(Role::MultilineTextInput).focus();
        h.step();
        h.get_by_role(Role::MultilineTextInput).type_text("hello");
        h.step();
        h.key_press(Key::Enter);
        h.step();
        let say = ClientMsg::Say {
            session: "main".into(),
            text: "hello".into(),
        };
        assert_eq!(sent.try_recv().unwrap(), Command::Send(say));
        assert!(h.state().input.is_empty());

        let started = Event {
            seq: 1,
            parent: None,
            session: "main".into(),
            at: String::new(),
            kind: EventKind::TurnStarted {},
        };
        node.send(Incoming::Msg(ServerMsg::Event(started))).unwrap();
        h.step();
        h.get_by_label("Urgent").click();
        h.step();
        h.get_by_role(Role::MultilineTextInput)
            .type_text("stop that");
        h.step();
        h.key_press(Key::Enter);
        h.step();
        let steer = ClientMsg::Steer {
            session: "main".into(),
            text: "stop that".into(),
            urgent: true,
        };
        assert_eq!(sent.try_recv().unwrap(), Command::Send(steer));

        h.get_by_label("Stop").click();
        h.step();
        assert_eq!(
            sent.try_recv().unwrap(),
            Command::Send(ClientMsg::Cancel {
                session: "main".into()
            })
        );
    }

    #[test]
    fn previews_fold_whitespace_and_cut_on_characters() {
        assert_eq!(one_line("a\n  b", 10), "a b");
        assert_eq!(one_line("ééééé", 3), "éé…");
    }

    #[test]
    fn token_counts_read_short() {
        assert_eq!(short(950), "950");
        assert_eq!(short(12_345), "12.3k");
        assert_eq!(short(4_100_000), "4.1M");
    }
}
