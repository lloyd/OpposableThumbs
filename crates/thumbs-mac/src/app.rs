//! The window.  It reads [`Chat`] and turns clicks and keys into protocol
//! messages, and holds no conversation state of its own.

use std::sync::Arc;

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Galley, Id, Key, KeyboardShortcut, Layout, Margin,
    Modifiers, RichText, ScrollArea, Stroke, TextStyle, TextWrapMode, WidgetText,
    text::{LayoutJob, TextFormat},
};
use thumbs_proto::{ClientMsg, ToolSpec};

use crate::conn::{Conn, Incoming};
use crate::md::{self, Block, Inline, Line};
use crate::state::{Chat, Item, Stage, ToolRow};

// The light "bone" appearance of the design guide.  Copper fills take ink
// labels; copper as text or a line is the darker copper, which reads on bone.
const ACCENT: Color32 = Color32::from_rgb(0x9b, 0x45, 0x24);
const COPPER: Color32 = Color32::from_rgb(0xf2, 0x8b, 0x54);
const ACCENT_SOFT: Color32 = Color32::from_rgb(0xf8, 0xe4, 0xd6);
const BONE: Color32 = Color32::from_rgb(0xf4, 0xf1, 0xe9);
const USER_FILL: Color32 = Color32::from_rgb(0xe8, 0xe4, 0xd9);
const ASSISTANT_FILL: Color32 = Color32::from_rgb(0xff, 0xff, 0xff);
const INBOX_FILL: Color32 = Color32::from_rgb(0xf6, 0xeb, 0xcf);
const ERROR_FILL: Color32 = Color32::from_rgb(0xf8, 0xde, 0xdc);
const CODE_FILL: Color32 = Color32::from_rgb(0x20, 0x27, 0x22);
const CODE_TEXT: Color32 = Color32::from_rgb(0xf4, 0xf1, 0xe9);
const INLINE_CODE_FILL: Color32 = Color32::from_rgb(0xe8, 0xe4, 0xd9);
const OK: Color32 = Color32::from_rgb(0x35, 0x5c, 0x3d);
const ERR: Color32 = Color32::from_rgb(0x9e, 0x2f, 0x2a);
const BORDER: Color32 = Color32::from_rgb(0xd6, 0xdc, 0xd1);
const MUTED: Color32 = Color32::from_rgb(0x62, 0x6e, 0x63);
const TEXT: Color32 = Color32::from_rgb(0x20, 0x27, 0x22);
const STRONG: Color32 = Color32::from_rgb(0x17, 0x1d, 0x1a);
/// Bubbles stop short of the far edge so who said what reads at a glance.
const BUBBLE_SHARE: f32 = 0.78;
const CODE_PAD: i8 = 10;

pub struct App {
    chat: Chat,
    conn: Conn,
    url: String,
    input: String,
    urgent: bool,
    status: String,
    /// How the app found its node: already running, or started by the app.
    launch: String,
    /// What the user is typing into the secret sheet; sent, then cleared.
    secret: String,
    /// The tool card whose Inspect is open, by the tool's full name.
    inspect: Option<String>,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        url: String,
        session: String,
        launch: String,
    ) -> App {
        style(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        let conn = Conn::spawn(url.clone(), session.clone(), move || ctx.request_repaint());
        let mut app = App::with_conn(conn, url, session);
        app.chat.offset = crate::clock::local_offset();
        app.launch = launch;
        app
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
            launch: String::new(),
            secret: String::new(),
            inspect: None,
        }
    }

    /// What the window shows, for tests that drive it against a real node.
    pub fn chat(&self) -> &Chat {
        &self.chat
    }

    /// Whether the replay has caught up and events arrive as they happen.
    pub fn is_live(&self) -> bool {
        self.chat.live
    }

    /// Message times show at `offset` seconds east of UTC.
    pub fn set_offset(&mut self, offset: i64) {
        self.chat.offset = offset;
    }

    pub fn set_launch(&mut self, launch: String) {
        self.launch = launch;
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
        self.conn.send(if self.chat.working || self.urgent {
            ClientMsg::Steer {
                session,
                text,
                urgent: self.urgent,
            }
        } else {
            ClientMsg::Say { session, text }
        });
        self.input.clear();
        self.urgent = false;
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let mut picked = self.chat.session.clone();
            egui::ComboBox::from_id_salt("session")
                .selected_text(&picked)
                .width(120.0)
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
                let model = ui.label(
                    RichText::new(&self.chat.model)
                        .font(FontId::monospace(13.0))
                        .color(TEXT),
                );
                if !self.chat.endpoint.is_empty() {
                    model.on_hover_text(format!("{} via {}", self.chat.model, self.chat.endpoint));
                    ui.label(RichText::new(&self.chat.endpoint).small().color(MUTED));
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let color = if self.chat.connected { OK } else { ERR };
                let (rect, dot) =
                    ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                ui.painter().circle_filled(rect.center(), 4.5, color);
                let mut about = format!("{} ({})", self.status, self.url);
                if !self.launch.is_empty() {
                    about = format!("{about}\n{}", self.launch);
                }
                dot.on_hover_text(about);
                if self.chat.tokens_in > 0 {
                    let cache = self.chat.cache_pct().unwrap_or(0);
                    ui.label(
                        RichText::new(format!(
                            "{} in · {} out · {cache}% cached",
                            short(self.chat.tokens_in),
                            short(self.chat.tokens_out)
                        ))
                        .small()
                        .color(MUTED),
                    );
                }
                if self.chat.working || self.chat.researching {
                    let what = if self.chat.working {
                        "working"
                    } else {
                        "researching"
                    };
                    pill(ui, what, ACCENT, ACCENT_SOFT);
                    ui.add(egui::Spinner::new().size(14.0).color(ACCENT));
                } else if self.chat.connected {
                    pill(ui, "idle", OK, Color32::from_rgb(0xdd, 0xe9, 0xd9));
                } else {
                    pill(ui, "offline", ERR, ERROR_FILL);
                }
            });
        });
    }

    fn composer(&mut self, ui: &mut egui::Ui) {
        let id = Id::new("composer");
        let focused = ui.memory(|m| m.has_focus(id));
        let send = focused
            && ui.input_mut(|i| !i.modifiers.shift && i.consume_key(Modifiers::NONE, Key::Enter));
        let working = self.chat.working;
        if working {
            ui.horizontal(|ui| {
                pill(ui, "agent working", ACCENT, ACCENT_SOFT);
                ui.label(
                    RichText::new(
                        "Enter steers it without stopping it.  Tick Urgent to cut off the model call now.",
                    )
                    .small()
                    .color(MUTED),
                );
            });
            ui.add_space(4.0);
        }
        let hint = if working {
            "Steer the agent while it works…"
        } else {
            "Message the agent  (Enter sends, Shift+Enter adds a line)"
        };
        let stroke = if working {
            Stroke::new(1.5, ACCENT)
        } else {
            Stroke::new(1.0, BORDER)
        };
        let edit = egui::TextEdit::multiline(&mut self.input)
            .id(id)
            .hint_text(hint)
            .desired_rows(3)
            .desired_width(f32::INFINITY)
            .frame(
                egui::Frame::new()
                    .fill(ASSISTANT_FILL)
                    .stroke(stroke)
                    .inner_margin(Margin::symmetric(12, 10))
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
            let label = if self.urgent {
                RichText::new("Urgent").color(ERR).strong()
            } else {
                RichText::new("Urgent")
            };
            let urgent = ui
                .checkbox(&mut self.urgent, label)
                .on_hover_text("An urgent steer cuts off the model call in progress");
            // Toggling mid-sentence shouldn't cost the user their place in the composer.
            if urgent.changed() {
                ui.memory_mut(|m| m.request_focus(id));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = if working || self.urgent {
                    "Steer"
                } else {
                    "Send"
                };
                let (fill, ink) = if self.urgent {
                    (ERR, Color32::WHITE)
                } else {
                    (COPPER, TEXT)
                };
                let button = egui::Button::new(RichText::new(label).color(ink).strong())
                    .fill(fill)
                    .corner_radius(CornerRadius::same(16));
                clicked_send = ui.add_enabled(self.chat.connected, button).clicked();
                let stop = ui.add_enabled(working, egui::Button::new("Stop"));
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
                ui.add_space(10.0);
                if self.chat.items.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(40.0);
                        let text = if self.chat.connected {
                            format!("Session {} is empty.  Say something.", self.chat.session)
                        } else {
                            format!("Looking for a node at {}…", self.url)
                        };
                        ui.label(RichText::new(text).color(MUTED));
                        if !self.launch.is_empty() {
                            ui.label(RichText::new(&self.launch).small().color(MUTED));
                        }
                    });
                }
                // The newest status line is the step under way while a turn runs.
                let current = self
                    .chat
                    .items
                    .iter()
                    .rposition(|i| matches!(i, Item::Status { .. }))
                    .filter(|_| self.chat.busy());
                let idle = self.chat.connected && !self.chat.busy();
                let mut again = None;
                let mut toggle = None;
                for (n, item) in self.chat.items.iter().enumerate() {
                    match item {
                        Item::Status { text } => {
                            status_ui(ui, text, current == Some(n));
                            ui.add_space(4.0);
                            continue;
                        }
                        Item::ToolCard { source, name } => {
                            let full = format!("{source}_{name}");
                            let open = self.inspect.as_deref() == Some(full.as_str());
                            let spec = open.then(|| self.chat.tool(&full)).flatten();
                            match tool_card_ui(ui, source, name, idle, open, spec) {
                                Card::Again => again = Some(full),
                                Card::Inspect => toggle = Some(full),
                                Card::Nothing => {}
                            }
                        }
                        _ => item_ui(ui, n, item),
                    }
                    ui.add_space(8.0);
                }
                ui.add_space(4.0);
                if let Some(tool) = again {
                    self.run_again(&tool);
                }
                if let Some(tool) = toggle {
                    if self.inspect.as_deref() == Some(tool.as_str()) {
                        self.inspect = None;
                    } else {
                        // Ask every time: a tool saved again since has a new version.
                        self.conn.send(ClientMsg::Tools);
                        self.inspect = Some(tool);
                    }
                }
            });
    }

    /// Asks the session to use a saved tool again, as if the user typed it.
    fn run_again(&mut self, tool: &str) {
        self.conn.send(ClientMsg::Say {
            session: self.chat.session.clone(),
            text: format!("Run {tool} again and tell me what changed."),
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
        if let Some((stage, detail)) = self.chat.stage() {
            egui::Panel::top("stage")
                .frame(
                    egui::Frame::new()
                        .fill(BONE)
                        .inner_margin(Margin::symmetric(18, 12)),
                )
                .show(ui, |ui| stage_ui(ui, stage, detail.as_deref()));
        }
        let body = egui::Frame::new()
            .fill(BONE)
            .inner_margin(Margin::symmetric(18, 0));
        egui::CentralPanel::default_margins()
            .frame(body)
            .show(ui, |ui| self.transcript(ui));
        self.secret_sheet(ui.ctx());
    }

    /// The harness's own prompt for a token or password.  What is typed goes
    /// to the node in a `secret` message and nowhere else: not the
    /// transcript, not the model (rule 32).
    fn secret_sheet(&mut self, ctx: &egui::Context) {
        let Some(p) = self.chat.secret.clone() else {
            return;
        };
        let mut answer: Option<Option<String>> = None;
        egui::Modal::new(egui::Id::new("secret-sheet"))
            .frame(
                egui::Frame::new()
                    .fill(Color32::WHITE)
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(CornerRadius::same(20))
                    .inner_margin(Margin::same(28)),
            )
            .show(ctx, |ui| {
                ui.set_width(380.0);
                ui.label(
                    RichText::new(format!("Your {} {}", p.connection, p.what))
                        .size(18.0)
                        .strong()
                        .color(TEXT),
                );
                ui.label(
                    RichText::new("Asked by thumbs, not by the model")
                        .small()
                        .color(MUTED),
                );
                ui.add_space(10.0);
                if !p.why.is_empty() {
                    ui.label(RichText::new(&p.why).color(TEXT));
                }
                ui.label(
                    RichText::new(
                        "thumbs keeps it in your Keychain and signs in for the tool. \
                         The model never sees it.",
                    )
                    .color(MUTED),
                );
                ui.add_space(10.0);
                let field = ui.add(
                    egui::TextEdit::singleline(&mut self.secret)
                        .password(p.hidden)
                        .hint_text(p.what.clone())
                        .desired_width(f32::INFINITY)
                        .margin(Margin::symmetric(10, 8)),
                );
                field.request_focus();
                let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.add_space(14.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let save = egui::Button::new(RichText::new("Save").color(TEXT).strong())
                        .fill(COPPER)
                        .corner_radius(CornerRadius::same(16));
                    let filled = !self.secret.trim().is_empty();
                    if (ui.add_enabled(filled, save).clicked() || (entered && filled)) && filled {
                        answer = Some(Some(std::mem::take(&mut self.secret)));
                    }
                    let later = egui::Button::new("Not now").corner_radius(CornerRadius::same(16));
                    if ui.add(later).clicked() {
                        answer = Some(None);
                    }
                });
            });
        if let Some(value) = answer {
            self.secret.clear();
            self.conn.send(ClientMsg::Secret {
                ask: p.ask,
                value: value.map(thumbs_proto::Hidden),
            });
            self.chat.secret = None;
        }
    }
}

fn pill(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    egui::Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(9, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).small().strong().color(fg));
        });
}

fn item_ui(ui: &mut egui::Ui, n: usize, item: &Item) {
    match item {
        Item::User { text, tag, at } => {
            let body = plain(ui, text);
            bubble(ui, true, USER_FILL, tag.as_deref(), body, at.as_deref())
        }
        Item::Assistant { text, at, .. } => {
            let body = rich(ui, text);
            bubble(ui, false, ASSISTANT_FILL, None, body, at.as_deref())
        }
        Item::Inbox { from, text, urgent } => {
            let who = if *urgent {
                format!("{from} · urgent")
            } else {
                from.clone()
            };
            let body = plain(ui, text);
            bubble(ui, false, INBOX_FILL, Some(&who), body, None)
        }
        Item::Ask { text } => {
            let body = rich(ui, text);
            bubble(ui, false, INBOX_FILL, Some("the agent asks"), body, None)
        }
        Item::Error { text } => {
            let body = plain(ui, text);
            bubble(ui, false, ERROR_FILL, Some("error"), body, None)
        }
        Item::Note { text } => {
            ui.label(RichText::new(text).small().color(MUTED));
        }
        Item::Status { text } => status_ui(ui, text, false),
        Item::SignIn { url, code, done } => sign_in_ui(ui, url, code, *done),
        Item::ToolCard { source, name } => {
            tool_card_ui(ui, source, name, false, false, None);
        }
        Item::ToolsAdded {
            count,
            last,
            change,
        } => {
            let text = if *count == 1 {
                format!("tool {last} {change}")
            } else {
                format!("{count} tools {change}")
            };
            ui.label(RichText::new(text).small().color(MUTED));
        }
        Item::Requests { count, last } => {
            let text = if *count == 1 {
                last.clone()
            } else {
                format!("{count} requests \u{b7} {last}")
            };
            ui.label(RichText::new(text).small().color(MUTED));
        }
        Item::Tool(row) => tool_ui(ui, n, row),
    }
}

/// The one headline: what thumbs is doing for you right now, and the
/// newest thing the harness said under it.
fn stage_ui(ui: &mut egui::Ui, stage: Stage, detail: Option<&str>) {
    ui.horizontal(|ui| {
        ui.add(egui::Spinner::new().size(18.0).color(ACCENT));
        ui.vertical(|ui| {
            ui.label(
                RichText::new(stage.headline())
                    .size(20.0)
                    .strong()
                    .color(STRONG),
            );
            if let Some(d) = detail {
                ui.label(RichText::new(one_line(d, 90)).color(MUTED));
            }
        });
    });
}

/// A step of the harness's work: a spinner while it's under way, a check
/// once something has come after it.
fn status_ui(ui: &mut egui::Ui, text: &str, current: bool) {
    ui.horizontal(|ui| {
        if current {
            ui.add(egui::Spinner::new().size(13.0).color(ACCENT));
        } else {
            ui.label(RichText::new("\u{2714}").color(OK));
        }
        ui.label(RichText::new(text).color(if current { ACCENT } else { TEXT }));
    });
}

/// A tool thumbs made and kept: where it reaches, what it's called, and
/// that it's ready.  The design's tool card, without the inspector yet.
/// Run again only shows while nothing runs; Inspect opens what the node
/// says about the tool: what it does, what it takes and where it reaches.
fn tool_card_ui(
    ui: &mut egui::Ui,
    source: &str,
    name: &str,
    idle: bool,
    open: bool,
    spec: Option<&ToolSpec>,
) -> Card {
    let mut clicked = Card::Nothing;
    let mut title = name.replace('_', " ");
    if let Some(first) = title.get(..1) {
        title = format!("{}{}", first.to_uppercase(), &title[1..]);
    }
    egui::Frame::new()
        .fill(ASSISTANT_FILL)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(20))
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("NEW TOOL").small().strong().color(ACCENT));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    pill(
                        ui,
                        "\u{2714} Ready",
                        TEXT,
                        Color32::from_rgb(0xa7, 0xc6, 0xa0),
                    );
                });
            });
            ui.label(RichText::new(title).size(18.0).strong().color(TEXT));
            ui.horizontal(|ui| {
                pill(ui, source, TEXT, BONE);
                ui.label(
                    RichText::new(format!("{source}_{name}"))
                        .small()
                        .monospace()
                        .color(MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let button = |text: &str| {
                        egui::Button::new(RichText::new(text).color(TEXT))
                            .fill(BONE)
                            .stroke(Stroke::new(1.0, BORDER))
                            .corner_radius(CornerRadius::same(16))
                    };
                    if idle && ui.add(button("Run again")).clicked() {
                        clicked = Card::Again;
                    }
                    let label = if open { "Hide" } else { "Inspect" };
                    if ui.add(button(label)).clicked() {
                        clicked = Card::Inspect;
                    }
                });
            });
            if open {
                ui.add_space(8.0);
                match spec {
                    Some(spec) => inspect_ui(ui, spec),
                    None => {
                        ui.label(RichText::new("Asking the node…").small().color(MUTED));
                    }
                }
            }
        });
    clicked
}

/// What a tool card's buttons asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Card {
    Nothing,
    Again,
    Inspect,
}

/// A tool as the model sees it: its description, its inputs and the hosts
/// it may reach, which is all it can touch (rule 28).
fn inspect_ui(ui: &mut egui::Ui, spec: &ToolSpec) {
    let row = |ui: &mut egui::Ui, head: &str, text: String| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(head).small().strong().color(MUTED));
            ui.label(RichText::new(text).color(TEXT));
        });
    };
    row(ui, "DOES", spec.description.clone());
    let inputs: Vec<String> = spec.input_schema["properties"]
        .as_object()
        .map(|p| {
            p.iter()
                .map(|(k, v)| match v["type"].as_str() {
                    Some(t) => format!("{k} ({t})"),
                    None => k.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    let inputs = if inputs.is_empty() {
        "nothing".to_string()
    } else {
        inputs.join(", ")
    };
    row(ui, "TAKES", inputs);
    let hosts = if spec.domains.is_empty() {
        "no hosts".to_string()
    } else {
        spec.domains.join(", ")
    };
    row(ui, "REACHES", hosts);
    row(ui, "VERSION", spec.version.to_string());
}

/// The code to type on the site, big enough to read across a room, and the
/// page to type it on.  Greys out once the site has said yes.
fn sign_in_ui(ui: &mut egui::Ui, url: &str, code: &str, done: bool) {
    let (fill, fg) = if done {
        (ASSISTANT_FILL, MUTED)
    } else {
        (INBOX_FILL, TEXT)
    };
    egui::Frame::new()
        .fill(fill)
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            let head = if done { "signed in" } else { "sign in" };
            ui.label(RichText::new(head).small().strong().color(MUTED));
            ui.label(
                RichText::new(code)
                    .font(FontId::monospace(28.0))
                    .strong()
                    .color(fg),
            );
            if !url.is_empty() {
                if done {
                    ui.label(RichText::new(url).small().color(MUTED));
                } else {
                    ui.hyperlink_to(RichText::new(url).color(ACCENT), url);
                }
            }
        });
}

/// A laid-out piece of a bubble: prose, or a code block on a dark panel.
enum Piece {
    Text(Arc<Galley>),
    Code(Arc<Galley>, String),
}

impl Piece {
    fn width(&self) -> f32 {
        match self {
            Piece::Text(g) => g.size().x,
            Piece::Code(g, _) => g.size().x + 2.0 * CODE_PAD as f32,
        }
    }
}

fn max_width(ui: &egui::Ui) -> f32 {
    ui.available_width() * BUBBLE_SHARE
}

fn format(size: f32, color: Color32) -> TextFormat {
    TextFormat {
        font_id: FontId::proportional(size),
        color,
        ..Default::default()
    }
}

/// Text exactly as typed, for what people write.
fn plain(ui: &egui::Ui, text: &str) -> Vec<Piece> {
    let mut job = LayoutJob::single_section(text.to_string(), format(15.0, TEXT));
    job.wrap.max_width = max_width(ui);
    vec![Piece::Text(ui.painter().layout_job(job))]
}

/// Model text: code fences on dark panels, inline code, bold, headings, bullets.
fn rich(ui: &egui::Ui, text: &str) -> Vec<Piece> {
    let max = max_width(ui);
    let mut pieces = Vec::new();
    for block in md::blocks(text) {
        match block {
            Block::Text(t) => {
                let mut job = LayoutJob::default();
                for (i, l) in t.lines().enumerate() {
                    if i > 0 {
                        job.append("\n", 0.0, format(15.0, TEXT));
                    }
                    match md::line(l) {
                        Line::Heading(h) => inline_job(&mut job, h, 16.5, STRONG),
                        Line::Bullet(indent, item) => {
                            job.append(&format!("{indent}• "), 0.0, format(15.0, MUTED));
                            inline_job(&mut job, item, 15.0, TEXT);
                        }
                        Line::Plain(p) => inline_job(&mut job, p, 15.0, TEXT),
                    }
                }
                job.wrap.max_width = max;
                pieces.push(Piece::Text(ui.painter().layout_job(job)));
            }
            Block::Code { lang, body, .. } => {
                let mut job = LayoutJob::single_section(
                    body.to_string(),
                    TextFormat {
                        font_id: FontId::monospace(13.0),
                        color: CODE_TEXT,
                        ..Default::default()
                    },
                );
                job.wrap.max_width = max - 2.0 * CODE_PAD as f32;
                pieces.push(Piece::Code(ui.painter().layout_job(job), lang.to_string()));
            }
        }
    }
    if pieces.is_empty() {
        pieces = plain(ui, "");
    }
    pieces
}

fn inline_job(job: &mut LayoutJob, s: &str, size: f32, color: Color32) {
    for run in md::inline(s) {
        match run {
            Inline::Plain(t) => job.append(t, 0.0, format(size, color)),
            Inline::Bold(t) => job.append(t, 0.0, format(size, STRONG)),
            Inline::Code(t) => job.append(
                t,
                0.0,
                TextFormat {
                    font_id: FontId::monospace(size - 1.5),
                    color: TEXT,
                    background: INLINE_CODE_FILL,
                    ..Default::default()
                },
            ),
        }
    }
}

fn bubble(
    ui: &mut egui::Ui,
    mine: bool,
    fill: Color32,
    who: Option<&str>,
    body: Vec<Piece>,
    at: Option<&str>,
) {
    let max = max_width(ui);
    let who = who.map(|w| {
        WidgetText::from(RichText::new(w).small().strong().color(MUTED)).into_galley(
            ui,
            Some(TextWrapMode::Truncate),
            max,
            TextStyle::Small,
        )
    });
    // Measured up front because a wrapping label otherwise takes every pixel it's offered.
    let width = body
        .iter()
        .map(Piece::width)
        .fold(who.as_ref().map_or(0.0, |w| w.size().x), f32::max)
        .ceil();
    let layout = if mine {
        Layout::right_to_left(Align::Min)
    } else {
        Layout::left_to_right(Align::Min)
    };
    ui.with_layout(layout, |ui| {
        let shown = egui::Frame::new()
            .fill(fill)
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(width);
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    if let Some(who) = who {
                        ui.label(who);
                    }
                    for piece in body {
                        match piece {
                            Piece::Text(g) => {
                                ui.add(egui::Label::new(g).selectable(true));
                            }
                            Piece::Code(g, lang) => code_panel(ui, g, &lang),
                        }
                    }
                });
            });
        if let Some(at) = at {
            shown.response.on_hover_text(at);
        }
    });
}

fn code_panel(ui: &mut egui::Ui, galley: Arc<Galley>, lang: &str) {
    egui::Frame::new()
        .fill(CODE_FILL)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(CODE_PAD))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if !lang.is_empty() {
                ui.label(RichText::new(lang).small().color(MUTED));
            }
            ui.add(egui::Label::new(galley).selectable(true));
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
                            .color(ACCENT),
                    );
                    ui.label(
                        RichText::new(one_line(&args_summary(&row.args), 64))
                            .font(mono.clone())
                            .color(TEXT),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        match &row.result {
                            Some(r) => {
                                ui.label(RichText::new(seconds(r.ms)).small().color(MUTED));
                                let (word, color) = if r.ok { ("ok", OK) } else { ("failed", ERR) };
                                ui.label(RichText::new(word).strong().color(color));
                            }
                            None => {
                                ui.label(RichText::new("running").small().color(MUTED));
                                ui.add(egui::Spinner::new().size(12.0));
                            }
                        }
                    });
                })
                .body(|ui| {
                    ui.label(RichText::new("arguments").small().color(MUTED));
                    ui.add(
                        egui::Label::new(RichText::new(args_pretty(&row.args)).font(mono.clone()))
                            .wrap()
                            .selectable(true),
                    );
                    if let Some(r) = &row.result {
                        ui.add_space(4.0);
                        ui.label(RichText::new("result").small().color(MUTED));
                        egui::Frame::new()
                            .fill(BONE)
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(RichText::new(&r.preview).font(mono.clone()))
                                        .wrap()
                                        .selectable(true),
                                );
                            });
                    }
                });
        });
}

/// The app's look, for anything that draws an [`App`] outside `eframe`.
pub fn style(ctx: &egui::Context) {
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
        s.visuals.panel_fill = BONE;
        s.visuals.window_fill = ASSISTANT_FILL;
        s.visuals.extreme_bg_color = ASSISTANT_FILL;
        s.visuals.hyperlink_color = ACCENT;
    });
}

/// The interesting part of a tool's arguments: the command for bash, the
/// path for read, and so on.
pub fn args_summary(args: &str) -> String {
    let value: Option<serde_json::Value> = serde_json::from_str(args).ok();
    let picked = value.as_ref().and_then(|v| v.as_object()).and_then(|o| {
        [
            "command",
            "path",
            "file_path",
            "pattern",
            "query",
            "looking_for",
            "name",
            "text",
        ]
        .iter()
        .find_map(|k| o.get(*k).and_then(|v| v.as_str()))
        .or_else(|| o.values().find_map(|v| v.as_str()))
    });
    picked.unwrap_or(args).to_string()
}

/// Arguments as indented JSON when they parse, as sent when they don't.
fn args_pretty(args: &str) -> String {
    serde_json::from_str::<serde_json::Value>(args)
        .ok()
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_else(|| args.to_string())
}

fn seconds(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", ms as f64 / 1000.0)
    }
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
        // The composer grows a line explaining steering, so let the layout settle.
        h.run_steps(3);
        assert!(h.query_by_label("agent working").is_some());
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
        assert!(!h.state().urgent, "urgent is for one message");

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
    fn run_again_on_a_saved_tool_asks_the_session_to_use_it() {
        let (commands, sent) = mpsc::channel();
        let (node, incoming) = mpsc::channel();
        node.send(Incoming::Connected {
            session: "main".into(),
        })
        .unwrap();
        let saved = Event {
            seq: 1,
            parent: None,
            session: "main".into(),
            at: String::new(),
            kind: EventKind::ScriptStep {
                what: "status".into(),
                text: "Saved club_next_game".into(),
                body: None,
            },
        };
        node.send(Incoming::Msg(ServerMsg::Event(saved))).unwrap();
        let app = App::with_conn(
            Conn::from_channels(commands, incoming),
            "ws://test".into(),
            "main".into(),
        );
        let mut h = Harness::new_ui_state(|ui, app: &mut App| app.draw(ui), app);
        h.run_steps(3);
        while sent.try_recv().is_ok() {}
        h.get_by_label("Run again").click();
        h.step();
        let say = ClientMsg::Say {
            session: "main".into(),
            text: "Run club_next_game again and tell me what changed.".into(),
        };
        assert_eq!(sent.try_recv().unwrap(), Command::Send(say));
    }

    #[test]
    fn inspect_asks_the_node_and_shows_what_the_tool_takes_and_reaches() {
        let (commands, sent) = mpsc::channel();
        let (node, incoming) = mpsc::channel();
        node.send(Incoming::Connected {
            session: "main".into(),
        })
        .unwrap();
        let saved = Event {
            seq: 1,
            parent: None,
            session: "main".into(),
            at: String::new(),
            kind: EventKind::ScriptStep {
                what: "status".into(),
                text: "Saved club_next_game".into(),
                body: None,
            },
        };
        node.send(Incoming::Msg(ServerMsg::Event(saved))).unwrap();
        let app = App::with_conn(
            Conn::from_channels(commands, incoming),
            "ws://test".into(),
            "main".into(),
        );
        let mut h = Harness::new_ui_state(|ui, app: &mut App| app.draw(ui), app);
        h.run_steps(3);
        while sent.try_recv().is_ok() {}
        h.get_by_label("Inspect").click();
        h.step();
        assert_eq!(sent.try_recv().unwrap(), Command::Send(ClientMsg::Tools));
        let spec = ToolSpec {
            name: "club_next_game".into(),
            description: "The team's next game: opponent, time and field.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"team": {"type": "string"}}
            }),
            version: 2,
            source: "script".into(),
            domains: vec!["club.example".into()],
            chest: None,
        };
        node.send(Incoming::Msg(ServerMsg::Tools { tools: vec![spec] }))
            .unwrap();
        h.run_steps(3);
        assert!(h.query_by_label("team (string)").is_some());
        assert!(h.query_by_label("club.example").is_some());
        h.get_by_label("Hide").click();
        h.step();
        assert!(h.query_by_label("club.example").is_none());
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

    /// The research demo at its key moment, the harness's password sheet
    /// open over the researcher's lines, written to the PNG that
    /// THUMBS_RESEARCH_PNG names.  Needs a GPU adapter, so it does nothing
    /// unless asked.
    #[test]
    fn the_research_demo_renders() {
        let Some(out) = std::env::var_os("THUMBS_RESEARCH_PNG") else {
            return;
        };
        let (commands, _sent) = mpsc::channel();
        let (node, incoming) = mpsc::channel();
        node.send(Incoming::Connected {
            session: "main".into(),
        })
        .unwrap();
        let app = App::with_conn(
            Conn::from_channels(commands, incoming),
            "ws://127.0.0.1:7878".into(),
            "main".into(),
        );
        let mut seq = 0;
        let mut send = |kind: EventKind| {
            seq += 1;
            let e = Event {
                seq,
                parent: None,
                session: "main".into(),
                at: "2026-12-08T09:30:01.120Z".into(),
                kind,
            };
            node.send(Incoming::Msg(ServerMsg::Event(e))).unwrap();
        };
        let step = |what: &str, text: &str| EventKind::ScriptStep {
            what: what.into(),
            text: text.into(),
            body: None,
        };
        send(EventKind::Message {
            role: "user".into(),
            text: "When is my kid's next soccer game?".into(),
            from: None,
        });
        send(EventKind::TurnStarted {});
        send(EventKind::ToolCalled {
            call_id: "c1".into(),
            tool: "adapter_research".into(),
            version: 1,
            args: r#"{"site":"teamworks.com"}"#.into(),
            input: String::new(),
        });
        send(step("status", "Looking for teamworks.com's published API"));
        send(step("status", "Researching how to connect teamworks.com"));
        send(step(
            "status",
            "No public API; reading an open source client",
        ));
        send(step("status", "It signs in with email and password"));
        send(step("status", "Asking you for your teamworks password"));
        send(EventKind::SecretAsked {
            ask: "secret-7".into(),
            connection: "teamworks".into(),
            name: "cred:password".into(),
            why: "The password you sign in to Teamworks with.".into(),
            hidden: true,
        });
        let mut h = Harness::builder()
            .with_size(egui::vec2(760.0, 900.0))
            .with_pixels_per_point(2.0)
            .build_ui_state(
                |ui, app: &mut App| {
                    style(ui.ctx());
                    app.draw(ui)
                },
                app,
            );
        h.run_steps(4);
        let image = h.render().expect("a GPU adapter to render with");
        image.save(&out).unwrap();
    }

    /// The connect demo as the app shows it, written to the PNG that
    /// THUMBS_DEMO_PNG names, for looking at without a Mac.  Needs a GPU
    /// adapter, so it does nothing unless asked.
    #[test]
    fn the_connect_demo_renders() {
        let Some(out) = std::env::var_os("THUMBS_DEMO_PNG") else {
            return;
        };
        let (commands, _sent) = mpsc::channel();
        let (node, incoming) = mpsc::channel();
        node.send(Incoming::Connected {
            session: "main".into(),
        })
        .unwrap();
        let app = App::with_conn(
            Conn::from_channels(commands, incoming),
            "ws://127.0.0.1:7878".into(),
            "main".into(),
        );
        let mut seq = 0;
        let mut send = |kind: EventKind| {
            seq += 1;
            let e = Event {
                seq,
                parent: None,
                session: "main".into(),
                at: "2026-12-08T09:30:01.120Z".into(),
                kind,
            };
            node.send(Incoming::Msg(ServerMsg::Event(e))).unwrap();
        };
        let step = |what: &str, text: &str| EventKind::ScriptStep {
            what: what.into(),
            text: text.into(),
            body: None,
        };
        send(EventKind::Message {
            role: "user".into(),
            text: "What's going on in lloyd/lantern lately?".into(),
            from: None,
        });
        send(step("status", "Building a connector for github"));
        send(step(
            "status",
            "Mapping 1288 operations from api.github.com",
        ));
        for n in 0..1288 {
            send(EventKind::ToolsChanged {
                name: format!("github_op_{n}"),
                version: 1,
                change: "added".into(),
            });
        }
        send(step("status", "Connected github: 1288 tools"));
        send(step(
            "sign_in",
            "Sign in at https://github.com/login/device with code WDJB-MJHT",
        ));
        send(step("status", "Signed in to github"));
        send(step("status", "Looking through github for list commits"));
        send(step("status", "Trying a new tool on github"));
        for path in [
            "commits?per_page=5",
            "pulls?state=open",
            "issues?state=open",
        ] {
            send(step(
                "http",
                &format!("GET api.github.com/repos/lloyd/lantern/{path} -> 200  180ms  4KB"),
            ));
        }
        send(step("status", "It works: 3 calls to github"));
        send(step("status", "Saved github_repo_pulse"));
        send(EventKind::TurnStarted {});
        send(EventKind::Message {
            role: "assistant".into(),
            text: "Quiet on issues and pull requests (none open). The last five commits \
                   finish the int64 and fuel work: **40be13b** merged async embedding with \
                   integers, varargs and the fuel rework into main."
                .into(),
            from: None,
        });
        let mut h = Harness::builder()
            .with_size(egui::vec2(760.0, 900.0))
            .with_pixels_per_point(2.0)
            .build_ui_state(
                |ui, app: &mut App| {
                    style(ui.ctx());
                    app.draw(ui)
                },
                app,
            );
        h.run_steps(4);
        let image = h.render().expect("a GPU adapter to render with");
        image.save(&out).unwrap();
    }
}
