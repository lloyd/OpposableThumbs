//! The window.  It reads [`Chat`] and turns clicks and keys into protocol
//! messages, and holds no conversation state of its own.

use std::sync::Arc;

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Galley, Id, Key, KeyboardShortcut, Layout, Margin,
    Modifiers, RichText, ScrollArea, Stroke, TextStyle, TextWrapMode, WidgetText,
    text::{LayoutJob, TextFormat},
};
use thumbs_proto::{ClientMsg, ToolSpec};

mod connect;
mod face;
mod home;
mod sessions;
mod tools;
mod turn;
mod views;

pub use views::View;

use crate::conn::{Conn, Incoming};
use crate::md::{self, Block, Inline, Line};
use crate::state::{Chat, Item, ToolRow};

// The light "bone" appearance of the design guide.  Copper fills take ink
// labels; copper as text or a line is the darker copper, which reads on bone.
pub(crate) const ACCENT: Color32 = Color32::from_rgb(0x9b, 0x45, 0x24);
pub(crate) const COPPER: Color32 = Color32::from_rgb(0xf2, 0x8b, 0x54);
pub(crate) const BONE: Color32 = Color32::from_rgb(0xf4, 0xf1, 0xe9);
pub(crate) const USER_FILL: Color32 = Color32::from_rgb(0xe8, 0xe4, 0xd9);
pub(crate) const ASSISTANT_FILL: Color32 = Color32::from_rgb(0xff, 0xff, 0xff);
pub(crate) const INBOX_FILL: Color32 = Color32::from_rgb(0xf6, 0xeb, 0xcf);
pub(crate) const ERROR_FILL: Color32 = Color32::from_rgb(0xf8, 0xde, 0xdc);
pub(crate) const CODE_FILL: Color32 = Color32::from_rgb(0x20, 0x27, 0x22);
pub(crate) const CODE_TEXT: Color32 = Color32::from_rgb(0xf4, 0xf1, 0xe9);
pub(crate) const INLINE_CODE_FILL: Color32 = Color32::from_rgb(0xe8, 0xe4, 0xd9);
pub(crate) const OK: Color32 = Color32::from_rgb(0x35, 0x5c, 0x3d);
pub(crate) const ERR: Color32 = Color32::from_rgb(0x9e, 0x2f, 0x2a);
pub(crate) const BORDER: Color32 = Color32::from_rgb(0xd6, 0xdc, 0xd1);
pub(crate) const MUTED: Color32 = Color32::from_rgb(0x62, 0x6e, 0x63);
pub(crate) const TEXT: Color32 = Color32::from_rgb(0x20, 0x27, 0x22);
pub(crate) const STRONG: Color32 = Color32::from_rgb(0x17, 0x1d, 0x1a);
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
    /// Which place the window shows.
    view: View,
    /// What the Tools list is filtered by, and the tool picked in it.
    tool_query: String,
    tool_pick: Option<String>,
    /// Which tools the list shows: all, saved or mapped.
    tool_filter: tools::Filter,
    /// Groups opened or closed against their default.
    tool_flip: std::collections::BTreeSet<String>,
    /// Groups whose mapped operations are listed.
    tool_ops_open: std::collections::BTreeSet<String>,
    /// The args the Run field holds, and for which tool.
    run_args: String,
    run_for: Option<String>,
    /// Why the Run field's args can't be sent, until they're fixed.
    run_err: Option<String>,
    /// In a window too narrow for list and detail side by side, whether
    /// the detail has the room.
    pane_detail: bool,
    /// The New tool field, while it's open: the site it's for, if one, and
    /// what the tool should do.
    new_tool: Option<(Option<String>, String)>,
    /// A delete asked for once, waiting on the second click, and when.
    deleting: Option<(String, f64)>,
    /// Hosts whose icon was asked of the node, so each is asked once.
    icons_asked: std::cell::RefCell<std::collections::HashSet<String>>,
    /// The goal the Sessions view shows, as its turns `a..b`, when one is picked.
    goal_pick: Option<(usize, usize)>,
    /// The turn the Sessions waterfall shows; none for the whole session.
    turn_pick: Option<usize>,
    /// Ask shows home rather than the open session.
    home: bool,
    /// Tools whose runs home has asked the node for.
    asked_runs: std::collections::BTreeSet<String>,
    /// How long the node last took to answer.
    latency: Option<u64>,
    /// The height of the window's own buttons, which sit over the sidebar.
    titlebar: f32,
    /// The sheet connecting a model, when it's up.
    sheet: Option<connect::Sheet>,
    /// How a page opens in the browser.
    browse: fn(&str),
}

/// What drawing a site's mark needs, borrowed field by field so a view
/// can draw marks while it changes other parts of the app.
pub(crate) struct Marks<'a> {
    pub icons: &'a std::collections::BTreeMap<String, Option<crate::state::Icon>>,
    pub asked: &'a std::cell::RefCell<std::collections::HashSet<String>>,
    pub conn: &'a Conn,
}

impl Marks<'_> {
    pub(crate) fn draw(&self, ui: &egui::Ui, rect: egui::Rect, host: &str) {
        let icon = match self.icons.get(host) {
            Some(i) => i.as_ref(),
            None => {
                if self.asked.borrow_mut().insert(host.to_string()) {
                    self.conn.send(ClientMsg::Icon {
                        host: host.to_string(),
                    });
                }
                None
            }
        };
        face::site_mark(ui, rect, &tools::site_of(host), icon);
    }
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
        app.home = true;
        app.browse = connect::browse;
        if cfg!(target_os = "macos") {
            app.titlebar = 28.0;
        }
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
            view: View::Ask,
            tool_query: String::new(),
            tool_pick: None,
            tool_filter: tools::Filter::All,
            tool_flip: Default::default(),
            tool_ops_open: Default::default(),
            run_args: String::new(),
            run_err: None,
            pane_detail: false,
            goal_pick: None,
            icons_asked: Default::default(),
            new_tool: None,
            deleting: None,
            run_for: None,
            turn_pick: None,
            home: false,
            asked_runs: Default::default(),
            latency: None,
            titlebar: 0.0,
            sheet: None,
            browse: |_| {},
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

    /// Opens a destination by its name in the sidebar, picking `tool` in
    /// Tools.  For pictures of the app taken without a pointer.
    pub fn open(&mut self, view: &str, tool: Option<String>) {
        self.view = match view {
            "tools" => View::Tools,
            "sessions" => View::Sessions,
            "models" => View::Models,
            _ => View::Ask,
        };
        if let Some(t) = tool {
            self.pick_tool(t);
        }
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
                    self.conn.send(ClientMsg::Tools);
                    self.conn
                        .send(ClientMsg::Account(thumbs_proto::AccountAsk::Status));
                }
                Incoming::Disconnected { reason } => {
                    self.chat.connected = false;
                    self.status = format!("reconnecting: {reason}");
                }
                Incoming::Answered { ms } => self.latency = Some(ms),
                Incoming::Msg(msg) => self.chat.apply(msg),
            }
        }
    }

    /// Starts a session of its own, the way this one was started, and shows
    /// it; with `first`, that is its first message.  With nothing to say and
    /// nothing said here yet, the empty chat already open will do.
    /// Draws `host`'s mark in `rect`, asking the node for its icon the first
    /// time; until it answers, or for a site without one, a letter tile.
    pub(crate) fn site_icon(&self, ui: &egui::Ui, rect: egui::Rect, host: &str) {
        Marks {
            icons: &self.chat.icons,
            asked: &self.icons_asked,
            conn: &self.conn,
        }
        .draw(ui, rect, host);
    }

    pub(crate) fn new_chat(&mut self, first: Option<String>) {
        if !self.chat.connected {
            return;
        }
        if first.is_none() && self.chat.items.is_empty() && !self.chat.busy() {
            self.view = View::Ask;
            return;
        }
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let id = format!("chat-{ms}");
        let (cwd, config) = match self.chat.opened.clone() {
            Some((cwd, config)) => (Some(cwd), Some(config)),
            None => (None, None),
        };
        self.conn.send(ClientMsg::Open {
            session: Some(id.clone()),
            cwd,
            config,
            env: None,
        });
        self.chat.reset(&id);
        self.conn.switch(id.clone());
        self.turn_pick = None;
        self.goal_pick = None;
        self.home = first.is_none();
        self.view = View::Ask;
        if let Some(text) = first {
            self.conn.send(ClientMsg::Say { session: id, text });
        }
        self.conn.send(ClientMsg::Sessions);
    }

    fn submit(&mut self) {
        let text = self.input.trim().to_string();
        if text.is_empty() || !self.chat.connected {
            return;
        }
        let mut session = self.chat.session.clone();
        if !(self.chat.working || self.urgent) {
            // A new question typed while watching a researcher that's done
            // goes to the session it works for, and the view follows.
            let to = self.chat.say_to();
            if to != session {
                self.chat.reset(&to);
                self.conn.switch(to.clone());
                session = to;
            }
        }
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
        self.home = false;
    }

    /// What the composer's text is set in, and its first line's inset.
    fn ask_face(home: bool) -> face::Face {
        face::sans(if home { 16.0 } else { 15.0 }, 400.0)
    }

    /// How wide the composer's text may run in a pill `w` wide.
    fn ask_width(&self, ui: &egui::Ui, w: f32, home: bool) -> f32 {
        let controls = if home {
            8.0 + keycap_width(ui) + 8.0 + 44.0 + 7.0
        } else if self.chat.working {
            150.0 + 8.0 + 40.0 + 7.0
        } else {
            8.0 + 40.0 + 7.0
        };
        let inset = if home { 25.0 } else { 23.0 };
        (w - inset - controls).max(40.0)
    }

    fn ask_galley(p: &egui::Painter, text: &str, wrap: f32, home: bool) -> Arc<Galley> {
        let mut job = LayoutJob::single_section(text.to_string(), App::ask_face(home).format(TEXT));
        job.wrap.max_width = wrap;
        p.layout_job(job)
    }

    /// How tall the composer is: one line in a pill, growing with the text.
    fn pill_height(&self, ui: &egui::Ui, w: f32, home: bool) -> f32 {
        let one = if home { 58.0 } else { 54.0 };
        let wrap = self.ask_width(ui, w, home);
        let p = ui.painter();
        let row = App::ask_galley(p, "x", wrap, home).size().y;
        let all = App::ask_galley(p, &self.input, wrap, home).size().y;
        one + (all - row).clamp(0.0, row * 7.0)
    }

    /// The pill the user types in.  Home's is larger, and casts a shadow.
    fn composer(&mut self, ui: &mut egui::Ui, rect: egui::Rect, home: bool) {
        use egui::{Align2, Rect, WidgetType, pos2, vec2};
        let id = Id::new("composer");
        if ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::K)) {
            ui.memory_mut(|m| m.request_focus(id));
        }
        let focused = ui.memory(|m| m.has_focus(id));
        let mut send = focused
            && ui.input_mut(|i| {
                let mut hit = false;
                i.events.retain(|e| {
                    let enter = matches!(
                        e,
                        egui::Event::Key {
                            key: Key::Enter,
                            pressed: true,
                            modifiers,
                            ..
                        } if modifiers.is_none()
                    );
                    hit |= enter;
                    !enter
                });
                hit
            });
        // A click on a button takes the focus from the text, so it goes
        // back once the text has been drawn.
        let mut refocus = false;
        let working = self.chat.working;
        let p = ui.painter().clone();
        let one = if home { 58.0 } else { 54.0 };
        let radius = one / 2.0;
        if home {
            let ink = |a: f32| TEXT.gamma_multiply(a);
            face::shadow(ui, rect, radius, (12.0, 32.0, -16.0), ink(0.25));
            face::shadow(ui, rect, radius, (1.0, 2.0, 0.0), ink(0.06));
        }
        let line = home::FIELD_LINE;
        face::boxed(&p, rect, radius, Color32::WHITE, line);

        // The button.
        let d = if home { 44.0 } else { 40.0 };
        let button = Rect::from_min_size(
            pos2(rect.right() - 7.0 - d, rect.bottom() - 7.0 - d),
            vec2(d, d),
        );
        let steer = working || self.urgent;
        let label = if steer { "Steer" } else { "Send" };
        let resp = home::clickable(ui, button, label, WidgetType::Button);
        let (fill, ink) = if self.urgent {
            (ERR, Color32::WHITE)
        } else if home {
            (COPPER, TEXT)
        } else {
            (TEXT, BONE)
        };
        let dim = if self.chat.connected { 1.0 } else { 0.5 };
        p.circle_filled(button.center(), d / 2.0, fill.gamma_multiply(dim));
        let size = if home { 18.0 } else { 16.0 };
        let icon = Rect::from_center_size(button.center(), vec2(size, size));
        face::art(ui, icon, face::UP, ink);
        send |= resp.clicked();

        let mid = rect.bottom() - one / 2.0;
        if home {
            let w = keycap_width(ui);
            let cap = Rect::from_min_size(pos2(button.left() - 8.0 - w, mid - 11.0), vec2(w, 22.0));
            face::boxed(&p, cap, 6.0, Color32::WHITE, BORDER);
            face::sans(12.0, 400.0).line(
                &p,
                "\u{2318}K",
                pos2(cap.center().x, cap.top() + 1.0),
                face::Side::Center,
                20.0,
                MUTED,
            );
        } else if working {
            // Two things only a turn under way needs, kept quiet.
            let f = face::sans(13.0, 500.0);
            let stop = Rect::from_center_size(pos2(button.left() - 30.0, mid), vec2(44.0, 28.0));
            let r = home::clickable(ui, stop, "Stop", WidgetType::Button);
            let color = if r.hovered() { TEXT } else { MUTED };
            let at = pos2(stop.center().x, mid - 10.5);
            f.line(&p, "Stop", at, face::Side::Center, 21.0, color);
            if r.clicked() {
                self.conn.send(ClientMsg::Cancel {
                    session: self.chat.session.clone(),
                });
            }
            let hot = Rect::from_center_size(pos2(button.left() - 95.0, mid), vec2(72.0, 26.0));
            let r = home::clickable(ui, hot, "Urgent", WidgetType::Button)
                .on_hover_text("Cuts off the model call in progress");
            let (fg, fill) = match (self.urgent, r.hovered()) {
                (true, _) => (ERR, ERROR_FILL),
                (_, true) => (TEXT, Color32::TRANSPARENT),
                _ => (MUTED, Color32::TRANSPARENT),
            };
            p.rect_filled(hot, CornerRadius::same(13), fill);
            let at = pos2(hot.center().x, mid - 10.5);
            f.line(&p, "Urgent", at, face::Side::Center, 21.0, fg);
            if r.clicked() {
                self.urgent = !self.urgent;
                refocus = true;
            }
        }

        // The text, on the pill's one line or growing up from it.
        let inset = if home { 25.0 } else { 23.0 };
        let wrap = self.ask_width(ui, rect.width(), home);
        let row = App::ask_galley(&p, "x", wrap, home).size().y;
        let pad = (one - row) / 2.0;
        let field = Rect::from_min_size(
            pos2(rect.left() + inset, rect.top() + pad),
            vec2(wrap, rect.height() - 2.0 * pad),
        );
        if self.input.is_empty() {
            let to = self.chat.say_to();
            let hint = if working {
                "Add a detail while it works…".to_string()
            } else if home {
                "What do you need?".to_string()
            } else if to != self.chat.session {
                format!("Ask {to}: this agent is done")
            } else {
                "What next?".to_string()
            };
            let gray = Color32::from_rgb(0x75, 0x75, 0x75);
            let g = App::ask_face(home).wrap(&p, &hint, gray, wrap, row, 1);
            let at = Align2::LEFT_CENTER.anchor_size(field.left_center(), g.size());
            p.galley(at.min, g, gray);
        }
        let mut layout = |ui: &egui::Ui, buf: &dyn egui::TextBuffer, wrap: f32| {
            App::ask_galley(ui.painter(), buf.as_str(), wrap, home)
        };
        ui.scope_builder(egui::UiBuilder::new().max_rect(field), |ui| {
            ScrollArea::vertical()
                .id_salt("composer-scroll")
                .max_height(field.height())
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut self.input)
                            .id(id)
                            .desired_rows(1)
                            .desired_width(wrap)
                            .frame(egui::Frame::NONE)
                            .margin(Margin::ZERO)
                            .layouter(&mut layout)
                            .return_key(KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter)),
                    );
                });
        });
        if send {
            self.submit();
        }
        if send || refocus {
            ui.memory_mut(|m| m.request_focus(id));
        }
    }

    fn transcript(&mut self, ui: &mut egui::Ui) {
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.add_space(24.0);
                if self.chat.items.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(40.0);
                        let text = if self.chat.connected {
                            format!("Session {} is empty.  Say something.", self.chat.session)
                        } else {
                            if self.url == thumbs_client::LOCAL {
                                "Starting the node…".to_string()
                            } else {
                                format!("Looking for a node at {}…", self.url)
                            }
                        };
                        ui.label(RichText::new(text).color(MUTED));
                        if !self.launch.is_empty() {
                            ui.label(RichText::new(&self.launch).small().color(MUTED));
                        }
                    });
                }
                // Each question, then one bubble for the work it set off,
                // then what came back.  The work's own lines live in the bubble.
                enum Block<'a> {
                    Item(usize, &'a Item),
                    Turn(usize),
                }
                let mut blocks = Vec::new();
                let mut turns: Vec<Vec<&Item>> = Vec::new();
                for (n, item) in self.chat.items.iter().enumerate() {
                    let work = matches!(
                        item,
                        Item::Tool(_)
                            | Item::Status { .. }
                            | Item::Requests { .. }
                            | Item::ToolsAdded { .. }
                            | Item::Note { .. }
                            | Item::ToolCard { .. }
                    );
                    let starts = matches!(item, Item::User { tag: None, .. });
                    if starts || work && turns.is_empty() {
                        if starts {
                            blocks.push(Block::Item(n, item));
                        }
                        turns.push(Vec::new());
                        blocks.push(Block::Turn(turns.len() - 1));
                        if starts {
                            continue;
                        }
                    }
                    if work {
                        turns.last_mut().expect("a turn").push(item);
                        if !matches!(item, Item::ToolCard { .. }) {
                            continue;
                        }
                    }
                    blocks.push(Block::Item(n, item));
                }
                let last_turn = turns.len().checked_sub(1);
                let idle = self.chat.connected && !self.chat.busy();
                let mut again = None;
                let mut toggle = None;
                let mut last_question = None;
                for block in blocks {
                    if matches!(block, Block::Item(_, Item::User { tag: None, .. })) {
                        last_question = Some(ui.cursor().top());
                    }
                    let (n, item) = match block {
                        Block::Turn(t) => {
                            let live = self.chat.busy() && Some(t) == last_turn;
                            if live || !turns[t].is_empty() {
                                self.turn_bubble(ui, t, &turns[t], live);
                                ui.add_space(8.0);
                            }
                            continue;
                        }
                        Block::Item(n, item) => (n, item),
                    };
                    match item {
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
                // Room under the newest question, so it rides at the top
                // while its answer comes in below it.
                if let Some(top) = last_question {
                    let used = ui.cursor().top() - top;
                    let room = ui.clip_rect().height() - used - 24.0;
                    if room > 0.0 {
                        ui.add_space(room);
                    }
                }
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
        if ui
            .ctx()
            .input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::N))
        {
            self.new_chat(None);
        }
        egui::Panel::left("places")
            .frame(egui::Frame::new().fill(views::WORKSHOP))
            .show_separator_line(false)
            .resizable(false)
            .exact_size(if ui.available_width() < NARROW {
                64.0
            } else {
                216.0
            })
            .show(ui, |ui| self.sidebar(ui));
        match self.view {
            View::Ask | View::Models => {
                let connect = self.view == View::Ask && self.needs_model();
                if self.view == View::Ask && !connect {
                    self.ask(ui);
                } else {
                    egui::CentralPanel::default_margins()
                        .frame(egui::Frame::new().fill(BONE))
                        .show(ui, |ui| match connect {
                            true => self.connect(ui),
                            false => self.models_view(ui),
                        });
                }
            }
            View::Tools | View::Sessions => {
                let pad = 0;
                let body = egui::Frame::new()
                    .fill(BONE)
                    .inner_margin(Margin::symmetric(pad, 0));
                egui::CentralPanel::default_margins()
                    .frame(body)
                    .show(ui, |ui| {
                        if self.view == View::Tools {
                            self.tools_view(ui)
                        } else {
                            self.sessions_view(ui)
                        }
                    });
            }
        }
        self.secret_sheet(ui.ctx());
        self.confirm_sheet(ui.ctx());
        self.connect_sheet(ui.ctx());
    }

    /// Which place the window shows.
    pub fn view(&self) -> View {
        self.view
    }

    fn ask(&mut self, ui: &mut egui::Ui) {
        if self.at_home() {
            egui::CentralPanel::default_margins()
                .frame(egui::Frame::new().fill(BONE))
                .show(ui, |ui| self.home(ui));
            return;
        }
        let frame = |top: i8, bottom: i8| {
            egui::Frame::new().fill(BONE).inner_margin(Margin {
                left: 36,
                right: 36,
                top,
                bottom,
            })
        };
        egui::Panel::bottom("composer")
            .frame(frame(18, 24))
            .show_separator_line(false)
            .resizable(false)
            .show(ui, |ui| {
                let w = ui.available_width();
                let h = self.pill_height(ui, w, false);
                let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
                self.composer(ui, rect, false);
            });
        if let Some((stage, _)) = self.chat.stage() {
            egui::Panel::top("stage")
                .frame(frame(24, 12))
                .show_separator_line(false)
                .show(ui, |ui| {
                    if views::build_panel(ui, self, stage) {
                        self.go(View::Sessions);
                    }
                });
        }
        egui::CentralPanel::default_margins()
            .frame(frame(0, 0))
            .show(ui, |ui| self.transcript(ui));
    }

    /// The harness's own prompt before a script changes something on a
    /// site.  Nothing is sent until someone allows it, here or in another
    /// client, and a secret's sheet goes first.
    fn confirm_sheet(&mut self, ctx: &egui::Context) {
        let Some(p) = self.chat.confirms.first().cloned() else {
            return;
        };
        if !self.chat.secrets.is_empty() {
            return;
        }
        let waiting = self.chat.confirms.len();
        let mut answer = None;
        egui::Modal::new(egui::Id::new("confirm-sheet"))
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
                    RichText::new(format!("Let {} make a change?", p.connection))
                        .size(18.0)
                        .strong()
                        .variation(b"wght", 600.0)
                        .color(TEXT),
                );
                let by = if waiting > 1 {
                    format!("Asked by thumbs, not by the model · 1 of {waiting}")
                } else {
                    "Asked by thumbs, not by the model".to_string()
                };
                ui.label(RichText::new(by).small().color(MUTED));
                ui.add_space(10.0);
                ui.label(RichText::new(&p.what).monospace().color(TEXT));
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "This request can change something on the site.                          Nothing is sent unless you allow it.",
                    )
                    .color(MUTED),
                );
                ui.add_space(14.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let allow = egui::Button::new(
                        RichText::new("Allow")
                            .color(TEXT)
                            .strong()
                            .variation(b"wght", 600.0),
                    )
                    .fill(COPPER)
                    .corner_radius(CornerRadius::same(16));
                    if ui.add(allow).clicked() {
                        answer = Some(true);
                    }
                    let no = egui::Button::new("Don't allow").corner_radius(CornerRadius::same(16));
                    let escaped = ui.input(|i| i.key_pressed(egui::Key::Escape));
                    if ui.add(no).clicked() || escaped {
                        answer = Some(false);
                    }
                });
            });
        if let Some(allow) = answer {
            self.conn.send(ClientMsg::Confirm {
                ask: p.ask.clone(),
                allow,
            });
            // Its `confirm.settled` finds the prompt gone, so say it here.
            let how = if allow { "Allowed" } else { "Refused" };
            self.chat.note(format!("{how}: {}", p.what));
            self.chat.confirms.retain(|q| q.ask != p.ask);
        }
    }

    /// The harness's own prompt for a token or password.  What is typed goes
    /// to the node in a `secret` message and nowhere else: not the
    /// transcript, not the model (rule 32).
    fn secret_sheet(&mut self, ctx: &egui::Context) {
        let Some(p) = self.chat.secrets.first().cloned() else {
            return;
        };
        let waiting = self.chat.secrets.len();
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
                        .variation(b"wght", 600.0)
                        .color(TEXT),
                );
                let by = if waiting > 1 {
                    format!("Asked by thumbs, not by the model · 1 of {waiting}")
                } else {
                    "Asked by thumbs, not by the model".to_string()
                };
                ui.label(RichText::new(by).small().color(MUTED));
                ui.add_space(10.0);
                if !p.why.is_empty() {
                    ui.label(RichText::new(&p.why).color(TEXT));
                }
                if let Some(url) = p.why.split_whitespace().find(|w| w.starts_with("https://")) {
                    ui.hyperlink_to("Open the page", url);
                }
                ui.label(
                    RichText::new(
                        "thumbs keeps it encrypted on this Mac and signs in for the tool. \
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
                    let save = egui::Button::new(
                        RichText::new("Save")
                            .color(TEXT)
                            .strong()
                            .variation(b"wght", 600.0),
                    )
                    .fill(COPPER)
                    .corner_radius(CornerRadius::same(16));
                    let filled = !self.secret.trim().is_empty();
                    if (ui.add_enabled(filled, save).clicked() || (entered && filled)) && filled {
                        answer = Some(Some(std::mem::take(&mut self.secret)));
                    }
                    let later = egui::Button::new("Not now").corner_radius(CornerRadius::same(16));
                    let escaped = ui.input(|i| i.key_pressed(egui::Key::Escape));
                    if ui.add(later).clicked() || escaped {
                        answer = Some(None);
                    }
                });
            });
        if let Some(value) = answer {
            self.secret.clear();
            self.conn.send(ClientMsg::Secret {
                ask: p.ask.clone(),
                value: value.map(thumbs_proto::Hidden),
            });
            self.chat.secrets.retain(|q| q.ask != p.ask);
        }
    }
}

pub(crate) fn pill(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    egui::Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(9, 2))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .small()
                    .strong()
                    .variation(b"wght", 600.0)
                    .color(fg),
            );
        });
}

/// The width of home's ⌘K.
fn keycap_width(ui: &egui::Ui) -> f32 {
    face::sans(12.0, 400.0).width(ui.painter(), "\u{2318}K") + 14.0
}

fn item_ui(ui: &mut egui::Ui, n: usize, item: &Item) {
    match item {
        Item::User { text, tag, at } => {
            let body = plain(ui, text);
            bubble(
                ui,
                true,
                Color32::WHITE,
                tag.as_deref(),
                body,
                at.as_deref(),
            )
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
        .inner_margin(Margin::symmetric(22, 18))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("NEW TOOL")
                        .small()
                        .strong()
                        .variation(b"wght", 600.0)
                        .color(ACCENT),
                );
                pill(ui, source, TEXT, BONE);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    pill(
                        ui,
                        "\u{2714} Ready",
                        TEXT,
                        Color32::from_rgb(0xa7, 0xc6, 0xa0),
                    );
                });
            });
            ui.label(
                RichText::new(title)
                    .size(20.0)
                    .strong()
                    .variation(b"wght", 600.0)
                    .color(TEXT),
            );
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("{source}_{name}"))
                        .small()
                        .monospace()
                        .color(MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let button = |text: &str, main: bool| {
                        let (fill, line) = if main {
                            (COPPER, COPPER)
                        } else {
                            (Color32::WHITE, home::FIELD_LINE)
                        };
                        let weight = if main { 600.0 } else { 500.0 };
                        let label = RichText::new(text).color(TEXT);
                        egui::Button::new(label.variation(b"wght", weight))
                            .fill(fill)
                            .stroke(Stroke::new(1.0, line))
                            .corner_radius(CornerRadius::same(20))
                            .min_size(egui::vec2(if main { 103.0 } else { 82.0 }, 40.0))
                    };
                    let label = if open { "Hide" } else { "Inspect" };
                    if ui.add(button(label, false)).clicked() {
                        clicked = Card::Inspect;
                    }
                    if idle && ui.add(button("Run again", true)).clicked() {
                        clicked = Card::Again;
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
            ui.label(
                RichText::new(head)
                    .small()
                    .strong()
                    .variation(b"wght", 600.0)
                    .color(MUTED),
            );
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
            ui.label(
                RichText::new(head)
                    .small()
                    .strong()
                    .variation(b"wght", 600.0)
                    .color(MUTED),
            );
            ui.label(
                RichText::new(code)
                    .font(FontId::monospace(28.0))
                    .strong()
                    .variation(b"wght", 600.0)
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
    let mut f = face::sans(size, 400.0).format(color);
    f.line_height = Some((size * 1.5).round());
    f
}

/// Text exactly as typed, for what people write.
fn plain(ui: &egui::Ui, text: &str) -> Vec<Piece> {
    let mut job = LayoutJob::single_section(text.to_string(), format(14.0, TEXT));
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
                let lines: Vec<&str> = t.lines().collect();
                let mut i = 0;
                while i < lines.len() {
                    let l = lines[i];
                    if i > 0 {
                        job.append("\n", 0.0, format(14.0, TEXT));
                    }
                    // A table: its rows in columns, the head in bold.
                    let head = md::row(l).filter(|_| {
                        lines
                            .get(i + 1)
                            .and_then(|n| md::row(n))
                            .is_some_and(|r| md::rule(&r))
                    });
                    if let Some(head) = head {
                        let mut rows = vec![head];
                        let mut j = i + 2;
                        while let Some(r) = lines.get(j).and_then(|n| md::row(n)) {
                            rows.push(r);
                            j += 1;
                        }
                        table_job(ui, &mut job, &rows);
                        i = j;
                        continue;
                    }
                    i += 1;
                    match md::line(l) {
                        Line::Heading(h) => inline_job(&mut job, h, 16.5, STRONG),
                        Line::Bullet(indent, item) => {
                            job.append(&format!("{indent}• "), 0.0, format(14.0, MUTED));
                            inline_job(&mut job, item, 14.0, TEXT);
                        }
                        Line::Plain(p) => inline_job(&mut job, p, 14.0, TEXT),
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

/// Lays a table's rows out in columns as wide as their widest cell.
fn table_job(ui: &egui::Ui, job: &mut LayoutJob, rows: &[Vec<&str>]) {
    const GAP: f32 = 28.0;
    let cell = |text: &str, head: bool| {
        let mut one = LayoutJob::default();
        let text = if head {
            format!("**{}**", text.trim_matches('*'))
        } else {
            text.to_string()
        };
        inline_job(&mut one, &text, 14.0, TEXT);
        one
    };
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut wide = vec![0.0_f32; cols];
    let mut sizes = Vec::new();
    for (r, cells) in rows.iter().enumerate() {
        let mut ws = Vec::new();
        for (c, text) in cells.iter().enumerate() {
            let w = ui.painter().layout_job(cell(text, r == 0)).size().x;
            wide[c] = wide[c].max(w);
            ws.push(w);
        }
        sizes.push(ws);
    }
    for (r, cells) in rows.iter().enumerate() {
        if r > 0 {
            job.append("\n", 0.0, format(14.0, TEXT));
        }
        let mut lead = 0.0;
        for (c, text) in cells.iter().enumerate() {
            let one = cell(text, r == 0);
            for (k, sec) in one.sections.iter().enumerate() {
                let at = if k == 0 { lead } else { 0.0 };
                job.append(
                    &one.text[sec.byte_range.start.0..sec.byte_range.end.0],
                    at,
                    sec.format.clone(),
                );
            }
            if one.sections.is_empty() {
                lead += wide[c] + GAP;
            } else {
                lead = wide[c] - sizes[r][c] + GAP;
            }
        }
    }
}

fn inline_job(job: &mut LayoutJob, s: &str, size: f32, color: Color32) {
    for run in md::inline(s) {
        match run {
            // A link reads as its text, in the accent and underlined.
            Inline::Plain(t) => {
                for (text, url) in md::links(t) {
                    let mut f = format(size, color);
                    if url.is_some() {
                        f.color = ACCENT;
                        f.underline = Stroke::new(1.0, ACCENT.gamma_multiply(0.5));
                    }
                    job.append(text, 0.0, f);
                }
            }
            Inline::Bold(t) => {
                for (text, url) in md::links(t) {
                    let mut f = face::sans(size, 600.0).format(STRONG);
                    f.line_height = Some((size * 1.5).round());
                    if url.is_some() {
                        f.color = ACCENT;
                        f.underline = Stroke::new(1.0, ACCENT.gamma_multiply(0.5));
                    }
                    job.append(text, 0.0, f);
                }
            }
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
        WidgetText::from(
            RichText::new(w)
                .small()
                .strong()
                .variation(b"wght", 600.0)
                .color(MUTED),
        )
        .into_galley(ui, Some(TextWrapMode::Truncate), max, TextStyle::Small)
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
        let radius = CornerRadius {
            nw: 18,
            ne: 18,
            sw: if mine { 18 } else { 4 },
            se: if mine { 4 } else { 18 },
        };
        let shown = egui::Frame::new()
            .fill(fill)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(radius)
            .inner_margin(Margin::symmetric(16, 10))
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
                            .variation(b"wght", 600.0)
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
                                ui.label(
                                    RichText::new(word)
                                        .strong()
                                        .variation(b"wght", 600.0)
                                        .color(color),
                                );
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

/// The serif the design sets titles in, or egui's own face without one.
/// Under this window width the sidebar keeps only its icons.
pub(crate) const NARROW: f32 = 900.0;
/// A detail pane narrower than this takes the place of its list instead.
pub(crate) const DETAIL_MIN: f32 = 460.0;

/// "‹ label": back from a detail to its list, in a narrow window.
pub(crate) fn back_link(ui: &mut egui::Ui, label: &str) -> bool {
    let r = ui.add(
        egui::Label::new(RichText::new(format!("‹  {label}")).size(13.0).color(MUTED))
            .sense(egui::Sense::click()),
    );
    ui.add_space(8.0);
    r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

/// `n` cards in rows of equal columns, as many to a row as keep each at
/// least `min` wide, so a narrow window stacks them rather than squeezing.
/// Each column lays out from the left: justified, wrapped text would spread
/// its letters apart.
pub(crate) fn card_rows(
    ui: &mut egui::Ui,
    n: usize,
    min: f32,
    mut add: impl FnMut(&mut egui::Ui, usize),
) {
    if n == 0 {
        return;
    }
    let gap = ui.spacing().item_spacing.x;
    let per = (((ui.available_width() + gap) / (min + gap)).floor() as usize).clamp(1, n);
    let mut i = 0;
    while i < n {
        let take = per.min(n - i);
        ui.columns(per, |cols| {
            for (k, col) in cols.iter_mut().enumerate().take(take) {
                col.with_layout(Layout::top_down(Align::Min), |ui| add(ui, i + k));
            }
        });
        i += take;
        if i < n {
            ui.add_space(gap);
        }
    }
}

pub(crate) fn serif(ui: &egui::Ui, size: f32) -> FontId {
    let family = egui::FontFamily::Name("serif".into());
    let bound = ui
        .ctx()
        .fonts(|f| f.definitions().families.contains_key(&family));
    if bound {
        FontId::new(size, egui::FontFamily::Name("serif".into()))
    } else {
        FontId::proportional(size)
    }
}

/// The design's faces: SF for text, Menlo for code, Fraunces for titles.
/// A face that isn't there falls back to the next, then to egui's.
fn mac_fonts(ctx: &egui::Context) {
    use egui::epaint::text::VariationCoords;
    use egui::{FontData, FontFamily};
    let mut fonts = egui::FontDefinitions::default();
    let mut load = |name: &str, paths: &[std::path::PathBuf], coords: VariationCoords| -> bool {
        for p in paths {
            if let Ok(bytes) = std::fs::read(p) {
                let mut data = FontData::from_owned(bytes);
                data.tweak.coords = coords;
                // Browsers on a Mac don't hint.
                data.tweak.hinting = Some(false);
                fonts.font_data.insert(name.into(), Arc::new(data));
                return true;
            }
        }
        false
    };
    let system = |names: &[&str]| -> Vec<std::path::PathBuf> {
        names
            .iter()
            .map(|n| std::path::Path::new("/System/Library/Fonts").join(n))
            .collect()
    };
    // SF's own defaults are its display cut; this is its text one.
    let text = VariationCoords::new([(b"wght", 400.0), (b"opsz", 17.0)]);
    let sans = load("sf", &system(&["SFNS.ttf", "SFNSText.ttf"]), text);
    let semi = VariationCoords::new([(b"wght", 600.0), (b"opsz", 17.0)]);
    let semibold = load("sf-semibold", &system(&["SFNS.ttf", "SFNSText.ttf"]), semi);
    let mono = load(
        "menlo",
        &system(&["Menlo.ttc", "SFNSMono.ttf"]),
        VariationCoords::default(),
    );
    let mut titles = bundled("Fraunces.ttf");
    titles.extend(system(&["NewYork.ttf", "Supplemental/Georgia.ttf"]));
    let title = VariationCoords::new([
        (b"wght", 500.0),
        (b"opsz", 34.0),
        (b"SOFT", 0.0),
        (b"WONK", 0.0),
    ]);
    let serif = load("serif", &titles, title);
    let families = &mut fonts.families;
    if sans {
        families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "sf".into());
    }
    if mono {
        families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "menlo".into());
    }
    let mut serif_list = families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    if serif {
        serif_list.insert(0, "serif".into());
    }
    families.insert(FontFamily::Name("serif".into()), serif_list);
    let mut semi_list = families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    if semibold {
        semi_list.insert(0, "sf-semibold".into());
    }
    families.insert(FontFamily::Name("semibold".into()), semi_list);
    ctx.set_fonts(fonts);
}

/// Where a font the bundler fetched may be: the app's Resources, or the
/// `fonts` folder of the target directory a development build runs from.
fn bundled(name: &str) -> Vec<std::path::PathBuf> {
    let Ok(exe) = std::env::current_exe() else {
        return Vec::new();
    };
    exe.ancestors()
        .skip(1)
        .take(6)
        .flat_map(|d| [d.join("Resources").join(name), d.join("fonts").join(name)])
        .collect()
}

/// The app's look, for anything that draws an [`App`] outside `eframe`.
pub fn style(ctx: &egui::Context) {
    mac_fonts(ctx);
    ctx.set_theme(egui::Theme::Light);
    ctx.all_styles_mut(|s| {
        s.text_styles
            .insert(TextStyle::Body, FontId::proportional(14.0));
        s.text_styles
            .insert(TextStyle::Button, FontId::proportional(13.0));
        s.text_styles
            .insert(TextStyle::Small, FontId::proportional(12.0));
        s.text_styles
            .insert(TextStyle::Monospace, FontId::monospace(13.0));
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(12.0, 5.0);
        // macOS draws text a little heavier than its outlines.
        s.visuals.text_options.color_transfer_function =
            egui::epaint::FontColorTransferFunction::Gamma(0.5);
        s.visuals.selection.bg_fill = USER_FILL;
        s.visuals.selection.stroke.color = TEXT;
        s.visuals.panel_fill = BONE;
        s.visuals.window_fill = ASSISTANT_FILL;
        s.visuals.extreme_bg_color = ASSISTANT_FILL;
        s.visuals.hyperlink_color = ACCENT;
        // A quiet floating bar in ink at low strength: egui's default draws
        // its handle in full ink over whatever the list puts at its edge.
        s.spacing.scroll = egui::style::ScrollStyle {
            bar_width: 6.0,
            floating_width: 3.0,
            bar_inner_margin: 2.0,
            dormant_background_opacity: 0.0,
            active_background_opacity: 0.0,
            interact_background_opacity: 0.0,
            dormant_handle_opacity: 0.0,
            active_handle_opacity: 0.22,
            interact_handle_opacity: 0.4,
            ..egui::style::ScrollStyle::floating()
        };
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

pub(crate) fn seconds(ms: u64) -> String {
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
        while sent.try_recv().is_ok() {}

        h.get_by_role(Role::MultilineTextInput).focus();
        h.step();
        h.get_by_role(Role::MultilineTextInput).type_text("hello");
        h.step();
        h.key_press_modifiers(Modifiers::SHIFT, Key::Enter);
        h.step();
        assert!(sent.try_recv().is_err(), "Shift+Enter inserts a newline");
        h.get_by_role(Role::MultilineTextInput).type_text("world");
        h.step();
        assert_eq!(h.state().input, "hello\nworld");
        h.key_press(Key::Enter);
        h.step();
        let say = ClientMsg::Say {
            session: "main".into(),
            text: "hello\nworld".into(),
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
        h.run_steps(3);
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
            keywords: String::new(),
        };
        node.send(Incoming::Msg(ServerMsg::Tools { tools: vec![spec] }))
            .unwrap();
        h.run_steps(3);
        assert!(h.query_by_label("team (string)").is_some());
        assert!(h.query_by_label("club.example").is_some());
        h.get_by_label("Hide").click();
        h.run_steps(3);
        assert!(h.query_by_label("club.example").is_none());
    }

    /// The three places drawn from a canned run, to PNGs under
    /// `THUMBS_VIEWS_DIR`: the build moment, Tools with a source open, and
    /// the Sessions waterfall.
    #[test]
    fn the_places_render() {
        let Some(dir) = std::env::var_os("THUMBS_VIEWS_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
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
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let mut seq = 0;
        // Each event at `ms` after a start nine seconds ago.
        let mut send = |ms: i64, kind: EventKind| {
            seq += 1;
            let t = now - 9_000 + ms;
            let secs = t / 1000;
            let (days, rem) = (secs / 86_400, secs % 86_400);
            // Civil date from days (Hinnant), for an RFC 3339 stamp.
            let z = days + 719_468;
            let era = z.div_euclid(146_097);
            let doe = z - era * 146_097;
            let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            let y = yoe + era * 400 + i64::from(m <= 2);
            let at = format!(
                "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
                rem / 3600,
                rem / 60 % 60,
                rem % 60,
                t % 1000
            );
            let e = Event {
                seq,
                parent: None,
                session: "main".into(),
                at,
                kind,
            };
            node.send(Incoming::Msg(ServerMsg::Event(e))).unwrap();
        };
        let step = |what: &str, text: &str| EventKind::ScriptStep {
            what: what.into(),
            text: text.into(),
            body: None,
        };
        let model = |ms: u64| EventKind::ModelCalled {
            model: "claude-haiku-5-5".into(),
            req: String::new(),
            resp: String::new(),
            tokens_in: 16_000,
            tokens_out: 300,
            cached: 11_000,
            ms,
            ttft_ms: 0,
            finish: "tool_use".into(),
        };
        let call = |id: &str, tool: &str, args: &str| EventKind::ToolCalled {
            call_id: id.into(),
            tool: tool.into(),
            version: 1,
            args: args.into(),
            input: String::new(),
        };
        let ret = |id: &str, tool: &str, ms: u64| EventKind::ToolReturned {
            call_id: id.into(),
            tool: tool.into(),
            ok: true,
            ms,
            preview: "ok".into(),
            output: String::new(),
            bytes: 2,
            effect: String::new(),
        };
        send(
            0,
            EventKind::Message {
                role: "user".into(),
                text: "analyze my github activity for the last week".into(),
                from: None,
            },
        );
        send(10, EventKind::TurnStarted {});
        send(900, model(890));
        send(
            910,
            call("a", "tool_search", r#"{"looking_for":"github activity"}"#),
        );
        send(935, ret("a", "tool_search", 23));
        send(1700, model(760));
        send(
            1710,
            call(
                "b",
                "adapter_map",
                r#"{"name":"github","site":"github.com"}"#,
            ),
        );
        send(1800, step("status", "Building a connector for github"));
        send(
            1900,
            step("status", "Mapping 1288 operations from api.github.com"),
        );
        send(2090, ret("b", "adapter_map", 378));
        send(3000, model(900));
        send(
            3010,
            call("c", "adapter_test", r#"{"adapter":"github","live":true}"#),
        );
        send(3020, step("status", "Trying a new tool on github"));
        send(
            3660,
            step(
                "http",
                "GET api.github.com/users/lloyd/events/public -> 200  640ms  44665B",
            ),
        );
        send(3670, step("status", "It works: 1 call to github"));
        send(3680, ret("c", "adapter_test", 670));
        send(4600, model(910));
        send(
            4610,
            call("d", "adapter_test", r#"{"adapter":"github","live":true}"#),
        );
        send(
            4660,
            step(
                "http",
                "GET api.github.com/users/lloyd/events/public -> 200  47ms  44665B",
            ),
        );
        send(4670, ret("d", "adapter_test", 60));
        send(
            4700,
            EventKind::AgentSpawned {
                name: "research_github".into(),
                session: "main.research_github".into(),
            },
        );
        send(
            7800,
            EventKind::InboxReceived {
                from: "agent:research_github".into(),
                text: "done".into(),
                urgent: false,
            },
        );
        send(9900, model(2050));
        send(
            9910,
            EventKind::TurnEnded {
                reason: "done".into(),
                ms: 9900,
                steps: 5,
                tokens_in: 0,
                tokens_out: 0,
                cached: 0,
            },
        );
        let mut h = Harness::builder()
            .with_size(egui::vec2(1280.0, 800.0))
            .with_pixels_per_point(2.0)
            .build_ui_state(
                |ui, app: &mut App| {
                    style(ui.ctx());
                    app.draw(ui)
                },
                app,
            );
        h.run_steps(4);
        let shot = |h: &mut Harness<'_, App>, name: &str| {
            let image = h.render().expect("a GPU adapter to render with");
            image.save(dir.join(name)).unwrap();
        };
        shot(&mut h, "build.png");
        h.state_mut().chat.working = true;
        h.run_steps(3);
        shot(&mut h, "building.png");
        h.state_mut().chat.working = false;

        node.send(Incoming::Msg(ServerMsg::Tools {
            tools: vec![
                ToolSpec {
                    name: "github_user_public_activity_summary".into(),
                    description: "Summarize a GitHub user's recent public activity: event counts by repo and by type, with the time range covered. Input username.".into(),
                    input_schema: serde_json::json!({"type":"object","properties":{"username":{"type":"string"}},"required":["username"]}),
                    version: 1,
                    source: "lua".into(),
                    domains: vec!["api.github.com".into()],
                    chest: Some("github".into()),
                    keywords: String::new(),
                },
                ToolSpec {
                    name: "github_activity_list_public_events_for_user".into(),
                    description: "List public events for a user".into(),
                    input_schema: serde_json::json!({"type":"object","properties":{"username":{"type":"string"},"per_page":{"type":"string"}}}),
                    version: 1,
                    source: "api".into(),
                    domains: vec!["api.github.com".into()],
                    chest: Some("github".into()),
                    keywords: String::new(),
                },
            ],
        }))
        .unwrap();
        // A site's icon as the node sends one: a small PNG, base64.
        let png = {
            use base64::Engine;
            let img = image::RgbaImage::from_fn(32, 32, |x, y| {
                let d = (x as f32 - 15.5).hypot(y as f32 - 15.5);
                if d < 14.0 {
                    image::Rgba([0x24, 0x29, 0x2f, 255])
                } else {
                    image::Rgba([0, 0, 0, 0])
                }
            });
            let mut out = std::io::Cursor::new(Vec::new());
            img.write_to(&mut out, image::ImageFormat::Png).unwrap();
            base64::engine::general_purpose::STANDARD.encode(out.into_inner())
        };
        node.send(Incoming::Msg(ServerMsg::Icon {
            host: "api.github.com".into(),
            mime: "image/png".into(),
            data: png,
        }))
        .unwrap();
        node.send(Incoming::Msg(ServerMsg::ToolSource {
            name: "github_user_public_activity_summary".into(),
            language: "lua".into(),
            source: Some(
                "-- Counts a user's public events by repo and by type.\nlocal r = ops.activity_list_public_events_for_user{username = args.username, per_page = 100}\nlocal by_repo, by_type = {}, {}\nfor _, e in ipairs(r.body) do\n  by_repo[e.repo.name] = (by_repo[e.repo.name] or 0) + 1\n  by_type[e.type] = (by_type[e.type] or 0) + 1\nend\nreturn {events = #r.body, by_repo = by_repo, by_type = by_type}\n".into(),
            ),
            runs: [(410, true), (380, true), (1240, false), (355, true)]
                .into_iter()
                .enumerate()
                .map(|(i, (ms, ok))| thumbs_proto::ToolRun {
                    session: "soccer".into(),
                    at: format!("2026-12-07T1{i}:02:00.000Z"),
                    ms,
                    ok,
                })
                .collect(),
        }))
        .unwrap();
        h.state_mut().go(View::Tools);
        h.state_mut().tool_pick = Some("github_user_public_activity_summary".into());
        h.run_steps(4);
        shot(&mut h, "tools.png");

        h.state_mut().go(View::Sessions);
        h.state_mut().turn_pick = Some(0);
        h.run_steps(4);
        shot(&mut h, "sessions.png");

        // The card for the first request, as the pointer would bring it up.
        h.ctx.data_mut(|d| {
            d.insert_temp(
                sessions::hover_id(),
                sessions::Hover {
                    row: Some(6),
                    card: None,
                    pin: true,
                },
            )
        });
        h.run_steps(4);
        shot(&mut h, "sessions-hover.png");

        // Its first action copies, as a click on it would.
        use egui_kittest::kittest::Queryable;
        h.get_by_label("Copy as curl").click();
        h.step();
        let copied = h
            .output()
            .platform_output
            .commands
            .iter()
            .any(|c| matches!(c, egui::OutputCommand::CopyText(t) if t.starts_with("curl")));
        assert!(copied, "Copy as curl copied nothing");
        h.step();
        assert!(
            h.query_by_label("Copied ✓").is_some(),
            "no word that it copied"
        );

        // The turn's bubble opens on its waterfall.
        h.ctx
            .data_mut(|d| d.remove::<sessions::Hover>(sessions::hover_id()));
        h.state_mut().go(View::Ask);
        h.run_steps(4);
        shot(&mut h, "turn.png");
        h.get_all_by_label("Turn details").next().unwrap().click();
        h.run_steps(20);
        shot(&mut h, "turn-open.png");
    }

    /// The connect flow, driven as a user would, with each step drawn under
    /// `THUMBS_VIEWS_DIR` to lay over the design's boards.
    #[test]
    fn a_first_run_connects_a_key() {
        use egui_kittest::kittest::Queryable;
        use thumbs_proto::{Account, AccountAsk, Accounts, Attempt, FoundKey, ModelChoice};
        let dir = std::env::var_os("THUMBS_VIEWS_DIR").map(std::path::PathBuf::from);
        let (commands, sent) = mpsc::channel();
        let (node, incoming) = mpsc::channel();
        let app = App::with_conn(
            Conn::from_channels(commands, incoming),
            "ws://127.0.0.1:7878".into(),
            "main".into(),
        );
        let tell = |a: &Accounts| {
            let msg = ServerMsg::Accounts(Box::new(a.clone()));
            node.send(Incoming::Msg(msg)).unwrap();
        };
        let asked = || -> Vec<AccountAsk> {
            let mut all = Vec::new();
            while let Ok(c) = sent.try_recv() {
                if let Command::Send(ClientMsg::Account(a)) = c {
                    all.push(a);
                }
            }
            all
        };
        node.send(Incoming::Connected {
            session: "main".into(),
        })
        .unwrap();
        node.send(Incoming::Answered { ms: 12 }).unwrap();
        let mut a = Accounts {
            managed: true,
            found: vec![FoundKey {
                provider: "anthropic".into(),
                var: "ANTHROPIC_API_KEY".into(),
                ends: "AbQx".into(),
            }],
            ..Accounts::default()
        };
        tell(&a);
        let mut h = Harness::builder()
            .with_size(egui::vec2(1296.0, 816.0))
            .with_pixels_per_point(2.0)
            .build_ui_state(
                |ui, app: &mut App| {
                    style(ui.ctx());
                    app.draw(ui)
                },
                app,
            );
        h.run_steps(4);
        let shot = |h: &mut Harness<'_, App>, name: &str| {
            if let Some(dir) = &dir {
                let image = h.render().expect("a GPU adapter to render with");
                image.save(dir.join(name)).unwrap();
            }
        };
        shot(&mut h, "connect.png");
        assert_eq!(asked(), [AccountAsk::Status]);

        h.get_by_label("I already have a key").click();
        h.run_steps(4);
        let key = format!("sk-ant-api03-{}", "x".repeat(60));
        h.state_mut().sheet.as_mut().unwrap().type_key(&key);
        h.run_steps(2);
        shot(&mut h, "key.png");
        h.get_by_label("Check key").click();
        h.run_steps(2);
        assert_eq!(
            asked(),
            [AccountAsk::Key {
                provider: "anthropic".into(),
                key: thumbs_proto::Hidden(key),
            }]
        );
        a.attempt = Some(Attempt {
            id: 1,
            provider: "anthropic".into(),
            state: "failed".into(),
            error: Some("Anthropic didn't accept that key.".into()),
            ..Attempt::default()
        });
        tell(&a);
        h.run_steps(2);
        h.get_by_label("Anthropic didn't accept that key.");
        shot(&mut h, "key-failed.png");
        h.get_by_label("Check key").click();
        h.run_steps(2);
        assert_eq!(asked().len(), 1);

        let models = ["Opus 5.5", "Sonnet 5.5", "Haiku 5.5"].map(|n| ModelChoice {
            id: format!("claude-{}", n.to_lowercase()),
            name: n.into(),
            ..ModelChoice::default()
        });
        a.connected.push(Account {
            provider: "anthropic".into(),
            label: "key ends AbQx".into(),
            model: models[0].id.clone(),
            models: models.to_vec(),
        });
        a.active = "anthropic".into();
        a.found.clear();
        a.attempt = Some(Attempt {
            id: 2,
            provider: "anthropic".into(),
            state: "done".into(),
            ms: Some(400),
            ..Attempt::default()
        });
        tell(&a);
        h.run_steps(4);
        shot(&mut h, "key-done.png");
        h.get_by_label("Start asking").click();
        h.run_steps(4);
        assert!(h.state().sheet.is_none() && h.state().at_home());
        assert_eq!(h.state().model_line(), "Claude \u{b7} Opus 5.5");
        h.state_mut().go(View::Models);
        h.run_steps(4);
        shot(&mut h, "models.png");
        h.get_by_label("Continue with ChatGPT").click();
        h.run_steps(2);
        assert!(asked().contains(&AccountAsk::SignIn));
        a.attempt = Some(Attempt {
            id: 3,
            provider: "chatgpt".into(),
            state: "browser".into(),
            url: Some("https://auth.openai.com/x".into()),
            ..Attempt::default()
        });
        tell(&a);
        h.run_steps(3);
        shot(&mut h, "chatgpt.png");
        h.get_by_label("Cancel").click();
        h.run_steps(2);
        assert!(h.state().sheet.is_none());
        assert!(asked().contains(&AccountAsk::Stop));
    }

    /// Home with the design's own words on it, to `home.png` under
    /// `THUMBS_VIEWS_DIR`, to lay over the design's board.
    #[test]
    fn home_renders() {
        let Some(dir) = std::env::var_os("THUMBS_VIEWS_DIR") else {
            return;
        };
        let (commands, _sent) = mpsc::channel();
        let (node, incoming) = mpsc::channel();
        let mut app = App::with_conn(
            Conn::from_channels(commands, incoming),
            "ws://127.0.0.1:7878".into(),
            "main".into(),
        );
        app.input = "What has lloyd been up to on GitHub this week?".into();
        app.chat.model = "claude-opus-4-5".into();
        let send = |m| node.send(m).unwrap();
        send(Incoming::Connected {
            session: "main".into(),
        });
        send(Incoming::Answered { ms: 12 });
        let now = home::now_ms();
        let stamp = |ago: i64| {
            let out = std::process::Command::new("date")
                .args(["-u", "-r", &((now - ago) / 1000).to_string()])
                .arg("+%Y-%m-%dT%H:%M:%S.000Z")
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let day = 86_400_000;
        let mut sessions: Vec<thumbs_proto::SessionInfo> = [
            (
                "main",
                "What has lloyd been up to on GitHub this week?",
                3,
                41_200,
                130_000,
            ),
            (
                "soccer",
                "When is my kid's next soccer game?",
                4,
                112_000,
                day,
            ),
            (
                "lantern-pulls",
                "Open pulls in lantern, oldest first",
                2,
                22_700,
                3 * day,
            ),
        ]
        .into_iter()
        .map(|(id, asked, turns, ms, ago)| thumbs_proto::SessionInfo {
            id: id.into(),
            cwd: String::new(),
            model: "claude-opus-4-5".into(),
            state: thumbs_proto::SessionState::Idle,
            parent: None,
            name: None,
            created_at: stamp(ago),
            last_seq: 0,
            work: Box::new(thumbs_proto::Work {
                asked: Some(asked.into()),
                turns,
                ms,
                at: stamp(ago),
                goals: if id == "soccer" {
                    vec![
                        thumbs_proto::GoalWork {
                            title: "Next soccer game".into(),
                            first_turn: 0,
                            turns: 3,
                            ms: 90_000,
                            at: stamp(ago + 40 * 60_000),
                        },
                        thumbs_proto::GoalWork {
                            title: "Carpool for Saturday".into(),
                            first_turn: 3,
                            turns: 1,
                            ms: 22_000,
                            at: stamp(ago),
                        },
                    ]
                } else {
                    Vec::new()
                },
            }),
        })
        .collect();
        for i in 0..6 {
            let mut s = sessions[0].clone();
            s.id = format!("old{i}");
            s.work = Default::default();
            sessions.push(s);
        }
        send(Incoming::Msg(ServerMsg::Sessions { sessions }));
        let spec = |name: String, source: &str, chest: &str| ToolSpec {
            name,
            description: String::new(),
            input_schema: serde_json::json!({}),
            version: 1,
            source: source.into(),
            domains: vec![],
            chest: Some(chest.into()),
            keywords: String::new(),
        };
        let kept = [
            ("github", "open_pulls", 31, 212),
            ("github", "repo_recent_activity", 18, 240),
            ("club", "next_games", 9, 1400),
            ("weather.gov", "forecast_for_a_place", 6, 310),
        ];
        let mut tools: Vec<ToolSpec> = kept
            .iter()
            .map(|(site, name, ..)| spec(format!("{site}_{name}"), "lua", site))
            .collect();
        tools.extend((0..1302).map(|i| spec(format!("github_op{i}"), "api", "github")));
        send(Incoming::Msg(ServerMsg::Tools { tools }));
        for (site, name, calls, ms) in kept {
            send(Incoming::Msg(ServerMsg::ToolSource {
                name: format!("{site}_{name}"),
                language: "lua".into(),
                source: None,
                runs: vec![
                    thumbs_proto::ToolRun {
                        session: "soccer".into(),
                        at: String::new(),
                        ms,
                        ok: true,
                    };
                    calls
                ],
            }));
        }
        // The harness draws inside an 8 point margin.
        let mut h = Harness::builder()
            .with_size(egui::vec2(1296.0, 816.0))
            .with_pixels_per_point(2.0)
            .build_ui_state(
                |ui, app: &mut App| {
                    style(ui.ctx());
                    app.draw(ui)
                },
                app,
            );
        h.run_steps(5);
        let image = h.render().expect("a GPU adapter to render with");
        image
            .save(std::path::PathBuf::from(&dir).join("home.png"))
            .unwrap();
        // The same sessions, listed goal by goal where the node named them.
        h.state_mut().go(View::Sessions);
        h.run_steps(4);
        let image = h.render().expect("a GPU adapter to render with");
        image
            .save(std::path::PathBuf::from(dir).join("goals.png"))
            .unwrap();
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
