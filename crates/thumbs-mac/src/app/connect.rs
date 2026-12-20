//! Connecting a model: the board a first run opens on, the sheets that take
//! a key or wait on a ChatGPT sign-in, and the Models page.  The node checks
//! and keeps everything; what shows here is what it last said (rule 30).

use eframe::egui::{
    self, Color32, CornerRadius, Id, Key, Margin, Pos2, Rect, ScrollArea, Stroke, WidgetType, pos2,
    vec2,
};
use thumbs_proto::{Account, AccountAsk, Accounts, Attempt, ClientMsg, FoundKey, Hidden};

use super::face::{self, Face, Side, art, boxed, sans, serif};
use super::home::{FIELD_LINE, clickable};
use super::{ACCENT, App, BONE, BORDER, COPPER, ERR, MUTED, TEXT, USER_FILL, View};

const ANTHROPIC: &str = "anthropic";
const OPENAI: &str = "openai";
const CHATGPT: &str = "chatgpt";
const GEMINI: &str = "gemini";
const READY: Color32 = Color32::from_rgb(0x35, 0x5c, 0x3d);
const COLUMN: f32 = 760.0;
const LH: f32 = 21.0;

const USAGE: &str = "https://chatgpt.com/settings/usage";

/// The sheet that's up, and what's typed in it.
#[derive(Default)]
pub(crate) struct Sheet {
    provider: String,
    key: String,
    /// The last attempt before the sheet opened: its own come after.
    since: u64,
    /// A key went to the node, which hasn't said it has it.
    sent: bool,
    /// The attempt whose url the browser has been sent to.
    opened: u64,
}

#[cfg(test)]
impl Sheet {
    pub(crate) fn type_key(&mut self, key: &str) {
        self.key = key.into();
    }
}

struct Words {
    title: &'static str,
    how: &'static str,
    looks: &'static str,
    /// How its keys start, the newest kind first.
    prefix: &'static [&'static str],
    keys: &'static str,
    limits: &'static str,
    limits_label: &'static str,
}

fn words(provider: &str) -> Words {
    if provider == ANTHROPIC {
        Words {
            title: "Add your Claude API key",
            how: "In Console: API keys \u{203a} Create key \u{203a} Copy",
            looks: "Looks like an Anthropic key",
            prefix: &["sk-ant-"],
            keys: "https://platform.claude.com/settings/keys",
            limits: "https://platform.claude.com/settings/limits",
            limits_label: "Set a spend limit in Console \u{2197}",
        }
    } else if provider == GEMINI {
        Words {
            title: "Add your Gemini API key",
            how: "In Google AI Studio: Get API key \u{203a} Create API key \u{203a} Copy",
            looks: "Looks like a Gemini key",
            prefix: &["AQ.", "AIza"],
            keys: "https://aistudio.google.com/apikey",
            limits: "https://aistudio.google.com/usage",
            limits_label: "See usage and limits in AI Studio \u{2197}",
        }
    } else {
        Words {
            title: "Add your OpenAI API key",
            how: "On the OpenAI Platform: API keys \u{203a} Create \u{203a} Copy",
            looks: "Looks like an OpenAI key",
            prefix: &["sk-"],
            keys: "https://platform.openai.com/api-keys",
            limits: "https://platform.openai.com/settings/organization/limits",
            limits_label: "Set a spend limit on OpenAI \u{2197}",
        }
    }
}

/// A connected account by its brand, and a provider from the config by
/// the name the config gives it.
fn name_of(provider: &str) -> String {
    match provider {
        ANTHROPIC => "Claude".into(),
        CHATGPT => "ChatGPT".into(),
        OPENAI => "OpenAI".into(),
        GEMINI => "Gemini".into(),
        other => other.into(),
    }
}

/// The name of the model an account answers with.
fn model_name(a: &Account) -> &str {
    let m = a.models.iter().find(|m| m.id == a.model);
    m.map_or(&a.model, |m| &m.name)
}

/// Opens a page in the user's browser.
pub(super) fn browse(url: &str) {
    if url.starts_with("https://") {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
}

impl App {
    fn accounts(&self) -> Option<&Accounts> {
        self.chat.accounts.as_ref()
    }

    /// Whether nothing can answer until the user connects something.
    pub(super) fn needs_model(&self) -> bool {
        self.accounts()
            .is_some_and(|a| a.managed && !a.local && a.connected.is_empty())
    }

    /// What answers, for the sidebar's foot.
    pub(super) fn model_line(&self) -> String {
        let a = self.accounts().filter(|a| a.managed);
        let active = a.and_then(|a| a.connected.iter().find(|c| c.provider == a.active));
        match active {
            Some(c) if c.provider == CHATGPT => "ChatGPT plan".into(),
            Some(c) => format!("{} \u{b7} {}", name_of(&c.provider), model_name(c)),
            None if self.needs_model() => "no model connected".into(),
            None if self.chat.model.is_empty() => "no model yet".into(),
            None => self.chat.model.clone(),
        }
    }

    fn account(&self, ask: AccountAsk) {
        self.conn.send(ClientMsg::Account(ask));
    }

    fn open_sheet(&mut self, provider: &str) {
        let last = self.accounts().and_then(|a| a.attempt.as_ref());
        self.sheet = Some(Sheet {
            provider: provider.into(),
            since: last.map_or(0, |a| a.id),
            ..Sheet::default()
        });
    }

    fn sign_in(&mut self) {
        self.open_sheet(CHATGPT);
        self.account(AccountAsk::SignIn);
    }

    /// The board a first run opens on.
    pub(super) fn connect(&mut self, ui: &mut egui::Ui) {
        let found = self.accounts().and_then(|a| a.found.first().cloned());
        let full = ui.available_rect_before_wrap();
        ScrollArea::vertical().show(ui, |ui| self.connect_board(ui, full, found));
    }

    fn connect_board(&mut self, ui: &mut egui::Ui, full: Rect, found: Option<FoundKey>) {
        let p = ui.painter().clone();
        let w = (full.width() - 64.0).clamp(240.0, COLUMN);
        let across = if w >= 616.0 { 2 } else { 1 };
        let card_w = (w - 16.0 * (across - 1) as f32) / across as f32;
        let cards = [
            Offer {
                label: "OPENAI",
                title: "Use your ChatGPT plan",
                text: "On Plus or Pro, thumbs runs on your plan's included usage. No key to copy, no second bill.",
                button: "Continue with ChatGPT",
                fill: TEXT,
                fg: Color32::WHITE,
                out: false,
                link: "Use an OpenAI API key instead",
                note: "Opens your browser. You approve what thumbs can use, and can cap it or turn it off in ChatGPT settings.",
            },
            Offer {
                label: "ANTHROPIC",
                title: "Use a Claude API key",
                text: "Pay as you go through the Claude Console. Takes about a minute: make a key, paste it, done.",
                button: "Get a key in Console",
                fill: COPPER,
                fg: TEXT,
                out: true,
                link: "I already have a key",
                note: "Claude Pro and Max plans only work in Anthropic's own apps, so thumbs can't sign in with Claude.",
            },
        ];
        let sub = sans(16.0, 400.0);
        let about =
            "thumbs runs on your account, not ours. Connect one now; add the other any time.";
        let sub_g = sub.wrap(&p, about, MUTED, w.min(520.0), 22.0, 4);
        let sub_h = 22.0 * sub_g.rows.len() as f32;
        let tall = cards
            .iter()
            .map(|c| c.height(&p, card_w))
            .fold(0.0, f32::max);
        let cards_h = if across == 2 { tall } else { 2.0 * tall + 16.0 };
        let strip_h = if found.is_some() { 28.0 + 68.0 } else { 0.0 };
        let all = 46.0 + 8.0 + sub_h + 28.0 + cards_h + strip_h;
        let h = full.height().max(all + 96.0);
        let (board, _) = ui.allocate_exact_size(vec2(full.width(), h), egui::Sense::hover());
        let mid = board.center().x;
        let left = mid - w / 2.0;
        let mut y = board.top() + (h - all) / 2.0;

        let title = serif(40.0, 500.0).spaced(-0.02);
        title.line(
            &p,
            "Connect a model.",
            pos2(mid, y),
            Side::Center,
            46.0,
            TEXT,
        );
        y += 54.0;
        let mut at = y;
        for row in &sub_g.rows {
            sub.line(
                &p,
                row.text().trim(),
                pos2(mid, at),
                Side::Center,
                22.0,
                MUTED,
            );
            at += 22.0;
        }
        y += sub_h + 28.0;
        for (i, c) in cards.iter().enumerate() {
            let (dx, dy) = if across == 2 {
                (i as f32 * (card_w + 16.0), 0.0)
            } else {
                (0.0, i as f32 * (tall + 16.0))
            };
            let r = Rect::from_min_size(pos2(left + dx, y + dy), vec2(card_w, tall));
            let (go, other) = c.show(ui, r);
            match (i, go, other) {
                (0, true, _) => self.sign_in(),
                (0, _, true) => self.open_sheet(OPENAI),
                (1, true, _) => {
                    (self.browse)(words(ANTHROPIC).keys);
                    self.open_sheet(ANTHROPIC);
                }
                (1, _, true) => self.open_sheet(ANTHROPIC),
                _ => {}
            }
        }
        y += cards_h + 28.0;
        if let Some(f) = found {
            let r = Rect::from_min_size(pos2(left, y), vec2(w, 68.0));
            p.rect_filled(r, CornerRadius::same(14), USER_FILL);
            let icon = Rect::from_min_size(pos2(left + 18.0, y + 23.5), vec2(20.0, 20.0));
            art(ui, icon, face::KEY, TEXT);
            let use_w = pill_width(&p, "Check and use it", 600.0);
            let no_w = pill_width(&p, "Ignore", 500.0);
            let size = |w| vec2(w, 44.0);
            let b = Rect::from_min_size(pos2(r.right() - 12.0 - use_w, y + 12.0), size(use_w));
            if pill(ui, b, "Check and use it", Look::Copper) {
                self.open_sheet(&f.provider);
                self.account(AccountAsk::Found {
                    provider: f.provider.clone(),
                });
            }
            let b = Rect::from_min_size(pos2(b.left() - 8.0 - no_w, y + 12.0), size(no_w));
            if pill(ui, b, "Ignore", Look::Line) {
                self.account(AccountAsk::Ignore {
                    provider: f.provider.clone(),
                });
            }
            let (strong, text) = (sans(13.0, 600.0), sans(13.0, 400.0));
            let at = pos2(left + 48.0, y + 23.5);
            let lead = strong.line(&p, "Found in your shell:", at, Side::Left, LH, TEXT);
            let what = format!(" {} (ends {})", f.var, f.ends);
            let at = pos2(lead.right(), at.y);
            let room = b.left() - 12.0 - at.x;
            text.fit(&p, &what, at, Side::Left, LH, TEXT, room);
        }
    }

    /// The sheet that takes a key or waits on a sign-in.
    pub(super) fn connect_sheet(&mut self, ctx: &egui::Context) {
        let Some(mut s) = self.sheet.take() else {
            return;
        };
        let attempt: Option<Attempt> = self
            .accounts()
            .and_then(|a| a.attempt.clone())
            .filter(|a| a.id > s.since && a.provider == s.provider);
        if let Some(a) = &attempt {
            s.sent = false;
            if let Some(url) = a.url.as_ref().filter(|_| s.opened != a.id) {
                (self.browse)(url);
                s.opened = a.id;
            }
            if a.state == "done" {
                s.key.clear();
            }
        }
        let mut out = Out::default();
        let modal = egui::Modal::new(Id::new("connect-sheet"))
            .backdrop_color(BONE.gamma_multiply(0.55))
            .frame(
                egui::Frame::new()
                    .fill(Color32::WHITE)
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(CornerRadius::same(20))
                    .shadow(egui::Shadow {
                        offset: [0, 18],
                        blur: 44,
                        spread: 0,
                        color: TEXT.gamma_multiply(0.18),
                    })
                    .inner_margin(Margin::same(28)),
            )
            .show(ctx, |ui| {
                let room = ctx.content_rect().width() - 2.0 * 28.0 - 32.0;
                ui.set_width(room.clamp(200.0, 422.0));
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                if s.provider == CHATGPT {
                    self.chatgpt_sheet(ui, attempt.as_ref(), &mut out);
                } else {
                    self.key_sheet(ui, &mut s, attempt.as_ref(), &mut out);
                }
            });
        if let Some(url) = out.browse {
            (self.browse)(&url);
        }
        for ask in out.asks {
            self.account(ask);
        }
        let done = attempt.as_ref().is_some_and(|a| a.state == "done");
        if modal.should_close() || out.close {
            self.account(AccountAsk::Stop);
            if done && out.close {
                self.home = true;
                self.go(View::Ask);
            }
        } else if let Some(to) = out.switch {
            self.account(AccountAsk::Stop);
            self.open_sheet(to);
        } else {
            self.sheet = Some(s);
        }
    }

    fn key_sheet(&self, ui: &mut egui::Ui, s: &mut Sheet, a: Option<&Attempt>, out: &mut Out) {
        let w = words(&s.provider);
        let state = a.map_or("", |a| a.state.as_str());
        let done = state == "done";
        let busy = state == "checking" || s.sent;
        header(ui, face::KEY, w.title, w.how);
        if done {
            let account = self.connected(&s.provider);
            ticks(
                ui,
                &[
                    w.looks.to_string(),
                    answered(a),
                    models(account),
                    "Saved, encrypted, on this Mac. The model never sees it.".into(),
                ],
            );
        } else {
            let before = s.key.clone();
            // The clipboard is read when asked, not watched.
            let (r, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 52.0), egui::Sense::hover());
            ui.painter()
                .rect_filled(r, CornerRadius::same(10), USER_FILL);
            let p = ui.painter().clone();
            let at = pos2(r.left() + 14.0, r.center().y - LH / 2.0);
            sans(13.0, 400.0).line(&p, "Copied your key?", at, Side::Left, LH, TEXT);
            let pw = pill_width(&p, "Paste it", 500.0);
            let b = Rect::from_min_size(pos2(r.right() - 8.0 - pw, r.top() + 8.0), vec2(pw, 36.0));
            if pill(ui, b, "Paste it", Look::Line)
                && let Ok(o) = std::process::Command::new("pbpaste").output()
            {
                s.key = String::from_utf8_lossy(&o.stdout).trim().to_string();
            }
            ui.add_space(16.0);
            para(ui, sans(13.0, 500.0), "API key", TEXT, LH);
            ui.add_space(6.0);
            let id = Id::new("connect-key");
            let looks = w.prefix.iter().any(|p| s.key.trim().starts_with(p));
            let field = ui
                .scope(|ui| {
                    let line = Stroke::new(1.0, if looks { READY } else { FIELD_LINE });
                    let v = &mut ui.visuals_mut().widgets;
                    for state in [&mut v.inactive, &mut v.hovered, &mut v.active] {
                        state.bg_stroke = line;
                        state.corner_radius = CornerRadius::same(8);
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut s.key)
                            .id(id)
                            .password(true)
                            .hint_text(format!("{}\u{2026}", w.prefix[0]))
                            .desired_width(f32::INFINITY)
                            .margin(Margin::symmetric(12, 10)),
                    )
                })
                .inner;
            let entered = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if !field.has_focus() && !busy {
                field.request_focus();
            }
            // A whole key that lands at once was pasted: check it now.
            let looks = w.prefix.iter().any(|p| s.key.trim().starts_with(p));
            let pasted = s.key.len() > before.len() + 30 && looks;
            if !busy && !s.key.trim().is_empty() && (entered || pasted) {
                out.check = true;
            }
            ui.add_space(16.0);
            if busy {
                waiting(ui, "Checking it with a real request\u{2026}");
            } else if let Some(e) = a.and_then(|a| a.error.as_deref()) {
                failed(ui, e);
            }
        }
        let label = match (done, busy) {
            (true, _) => "Start asking",
            (_, true) => "Checking\u{2026}",
            _ => "Check key",
        };
        let ready = done || (!busy && !s.key.trim().is_empty());
        let (link, url) = if done {
            (w.limits_label, w.limits)
        } else {
            ("Get a key \u{2197}", w.keys)
        };
        match footer(ui, link, Some((label, ready))) {
            Some(Hit::Link) => out.browse = Some(url.into()),
            Some(Hit::Button) if done => out.close = true,
            Some(Hit::Button) => out.check = true,
            None => {}
        }
        if out.check {
            s.sent = true;
            out.asks.push(AccountAsk::Key {
                provider: s.provider.clone(),
                key: Hidden(s.key.trim().to_string()),
            });
            // The next attempt is this key's.
            s.since = a.map_or(s.since, |a| a.id);
        }
    }

    fn chatgpt_sheet(&self, ui: &mut egui::Ui, a: Option<&Attempt>, out: &mut Out) {
        let state = a.map_or("", |a| a.state.as_str());
        let account = self.connected(CHATGPT);
        match state {
            "done" => {
                let who = account.map_or("", |c| c.label.as_str());
                header(ui, face::LOCK, "ChatGPT is connected", who);
                ticks(
                    ui,
                    &[
                        "You approved sign-in and plan usage".into(),
                        "Token saved, encrypted, on this Mac. The model never sees it.".into(),
                        answered(a),
                        models(account),
                    ],
                );
                match footer(
                    ui,
                    "Limits live in ChatGPT settings \u{2197}",
                    Some(("Start asking", true)),
                ) {
                    Some(Hit::Link) => out.browse = Some(USAGE.into()),
                    Some(Hit::Button) => out.close = true,
                    None => {}
                }
            }
            "failed" => {
                header(
                    ui,
                    face::LOCK,
                    "ChatGPT isn't connected",
                    "Nothing was saved",
                );
                failed(ui, a.and_then(|a| a.error.as_deref()).unwrap_or_default());
                match footer(ui, "Use an OpenAI API key", Some(("Try again", true))) {
                    Some(Hit::Link) => out.switch = Some(OPENAI),
                    Some(Hit::Button) => out.asks.push(AccountAsk::SignIn),
                    None => {}
                }
            }
            "checking" if a.is_some_and(|a| a.url.is_none()) => {
                header(
                    ui,
                    face::LOCK,
                    "Finishing up",
                    "You can come back from the browser",
                );
                waiting(ui, "Asking ChatGPT for a first answer\u{2026}");
                if footer(ui, "Cancel", None).is_some() {
                    out.close = true;
                }
            }
            _ => {
                header(
                    ui,
                    face::LOCK,
                    "Continue in your browser",
                    "Sign in to ChatGPT and allow plan usage",
                );
                waiting(ui, "Waiting for ChatGPT\u{2026}");
                let url = a.and_then(|a| a.url.clone());
                match footer(ui, "Cancel", Some(("Open it again", url.is_some()))) {
                    Some(Hit::Link) => out.close = true,
                    Some(Hit::Button) => out.browse = url,
                    None => {}
                }
            }
        }
        if state != "done" {
            ui.add_space(16.0);
            let note = "On Free or Go? Sign-in still works, but requests need an OpenAI API key.";
            para(ui, sans(12.0, 400.0), note, MUTED, 18.0);
        }
    }

    fn connected(&self, provider: &str) -> Option<&Account> {
        self.accounts()?
            .connected
            .iter()
            .find(|c| c.provider == provider)
    }

    /// The accounts, what each answers with, and which one does.
    pub(super) fn models_view(&mut self, ui: &mut egui::Ui) {
        let full = ui.available_rect_before_wrap();
        let p = ui.painter().clone();
        let left = full.left() + 40.0;
        let w = (full.width() - 80.0).max(300.0);
        let mut y = full.top() + 40.0;
        let title = serif(32.0, 500.0).spaced(-0.02);
        title.line(&p, "Models", pos2(left, y), Side::Left, 38.0, TEXT);
        y += 44.0;
        let a = self.accounts().cloned().unwrap_or_default();
        let sub = match (a.managed, a.connected.len()) {
            (false, _) => {
                "Your config names the model. Take [model] out of ~/.thumbs/config.toml to choose one here."
            }
            (_, 0) => "None connected yet.",
            (_, 1) => "One connected. Add another any time.",
            _ => "Pick the one that answers. It takes over from your next message.",
        };
        sans(15.0, 400.0).fit(&p, sub, pos2(left, y), Side::Left, 22.0, MUTED, w);
        y += 22.0 + 24.0;
        if !a.managed {
            return;
        }
        const ROW: f32 = 81.0;
        const KINDS: [&str; 4] = [ANTHROPIC, CHATGPT, OPENAI, GEMINI];
        // The config's providers come first, as they answer before any account.
        let configured: Vec<&str> = a
            .connected
            .iter()
            .map(|c| c.provider.as_str())
            .filter(|p| !KINDS.contains(p))
            .collect();
        let rows = configured.len() + KINDS.len();
        let card = Rect::from_min_size(pos2(left, y), vec2(w, 50.0 + rows as f32 * ROW));
        boxed(&p, card, 16.0, Color32::WHITE, BORDER);
        let caps = sans(12.0, 500.0).spaced(0.06);
        caps.line(
            &p,
            "ACCOUNTS",
            pos2(left + 20.0, y + 14.5),
            Side::Left,
            LH,
            MUTED,
        );
        y += 50.0;
        for provider in configured.into_iter().chain(KINDS) {
            let r = Rect::from_min_size(pos2(left, y), vec2(w, ROW));
            let rule = Rect::from_min_size(r.min, vec2(w, 1.0));
            p.rect_filled(rule, 0.0, BORDER);
            let one = a.connected.iter().find(|c| c.provider == provider);
            self.account_row(ui, r, provider, one, a.active == provider);
            y += ROW;
        }
    }

    fn account_row(
        &mut self,
        ui: &mut egui::Ui,
        r: Rect,
        provider: &str,
        one: Option<&Account>,
        active: bool,
    ) {
        let p = ui.painter().clone();
        let x = r.left() + 20.0;
        let name = match provider {
            ANTHROPIC => "Claude API key",
            CHATGPT => "ChatGPT plan",
            OPENAI => "OpenAI API key",
            GEMINI => "Gemini API key",
            other => other,
        };
        // A provider from the config is the config's to change.
        let fixed = [ANTHROPIC, CHATGPT, OPENAI, GEMINI].contains(&provider);
        let top = r.top() + 19.0;
        let mut edge = r.right() - 20.0;
        let button = |ui: &mut egui::Ui, edge: &mut f32, label: &str, look: Look| {
            let w = pill_width(&p, label, look.weight());
            *edge -= w;
            let at = pos2(*edge, r.top() + 19.0);
            *edge -= 8.0;
            pill(ui, Rect::from_min_size(at, vec2(w, 44.0)), label, look)
        };
        let Some(c) = one else {
            let detail = match provider {
                ANTHROPIC => "Pay as you go through the Claude Console",
                CHATGPT => "Your plan's included usage, on Plus or Pro",
                GEMINI => "Free tier or pay as you go through Google AI Studio",
                _ => "Pay as you go through the OpenAI Platform",
            };
            let label = if provider == CHATGPT {
                "Continue with ChatGPT"
            } else {
                "Add a key"
            };
            if button(ui, &mut edge, label, Look::Line) {
                match provider {
                    CHATGPT => self.sign_in(),
                    _ => self.open_sheet(provider),
                }
            }
            label_pair(&p, pos2(x, top), name, detail, edge - x);
            return;
        };
        let off = if provider == CHATGPT {
            "Disconnect"
        } else {
            "Remove"
        };
        if fixed && button(ui, &mut edge, off, Look::Line) {
            self.account(AccountAsk::Remove {
                provider: provider.into(),
            });
        }
        let fix = if provider == CHATGPT {
            "Manage usage"
        } else {
            "Replace key"
        };
        if fixed && button(ui, &mut edge, fix, Look::Line) {
            match provider {
                CHATGPT => (self.browse)(USAGE),
                _ => self.open_sheet(provider),
            }
        }
        let mut model = c.model.clone();
        edge -= 170.0;
        let at = Rect::from_min_size(pos2(edge, r.top() + 27.0), vec2(170.0, 28.0));
        edge -= 12.0;
        ui.scope_builder(egui::UiBuilder::new().max_rect(at), |ui| {
            egui::ComboBox::from_id_salt(("model", provider))
                .width(160.0)
                .truncate()
                .selected_text(model_name(c))
                .show_ui(ui, |ui| {
                    for m in &c.models {
                        ui.selectable_value(&mut model, m.id.clone(), &m.name);
                    }
                });
        });
        let mut pick = model != c.model;
        if active {
            let small = sans(12.0, 500.0);
            let at = pos2(edge, r.center().y - LH / 2.0);
            let t = small.line(&p, "Answering", at, Side::Right, LH, READY);
            p.circle_filled(pos2(t.left() - 10.0, r.center().y), 4.0, READY);
            edge = t.left() - 26.0;
        } else {
            pick |= button(ui, &mut edge, "Use", Look::Copper);
        }
        if pick {
            self.account(AccountAsk::Use {
                provider: provider.into(),
                model,
            });
        }
        label_pair(&p, pos2(x, top), name, &c.label, edge - x);
    }
}

/// What a sheet asked for.
#[derive(Default)]
struct Out {
    asks: Vec<AccountAsk>,
    browse: Option<String>,
    switch: Option<&'static str>,
    check: bool,
    close: bool,
}

/// One way to connect, as a card.
struct Offer {
    label: &'static str,
    title: &'static str,
    text: &'static str,
    button: &'static str,
    fill: Color32,
    fg: Color32,
    /// Whether the button leaves for a web page.
    out: bool,
    link: &'static str,
    note: &'static str,
}

impl Offer {
    fn rows(p: &egui::Painter, f: Face, text: &str, w: f32) -> f32 {
        f.wrap(p, text, TEXT, w - 50.0, LH, 9).rows.len() as f32
    }

    fn height(&self, p: &egui::Painter, w: f32) -> f32 {
        let text = Offer::rows(p, sans(14.0, 400.0), self.text, w) * LH;
        let note = Offer::rows(p, sans(12.0, 400.0), self.note, w) * 18.0;
        50.0 + LH + 14.0 + 26.0 + 14.0 + text + 14.0 + 79.0 + 14.0 + note
    }

    /// Draws it, and says whether its button or its link was clicked.
    fn show(&self, ui: &mut egui::Ui, r: Rect) -> (bool, bool) {
        let p = ui.painter().clone();
        boxed(&p, r, 18.0, Color32::WHITE, BORDER);
        let x = r.left() + 25.0;
        let w = r.width() - 50.0;
        let mut y = r.top() + 25.0;
        let caps = sans(12.0, 400.0).spaced(0.06);
        caps.line(&p, self.label, pos2(x, y), Side::Left, LH, MUTED);
        y += LH + 14.0;
        sans(20.0, 600.0).line(&p, self.title, pos2(x, y), Side::Left, 26.0, TEXT);
        y += 26.0 + 14.0;
        let f = sans(14.0, 400.0);
        let g = f.wrap(&p, self.text, TEXT, w, LH, 9);
        y += f.place(&p, g, pos2(x, y), Side::Left, LH, TEXT).height() + 14.0 + 4.0;

        let b = Rect::from_min_size(pos2(x, y), vec2(w, 44.0));
        let resp = clickable(ui, b, self.button, WidgetType::Button);
        let fill = if resp.hovered() {
            self.fill.gamma_multiply(0.92)
        } else {
            self.fill
        };
        p.rect_filled(b, CornerRadius::same(22), fill);
        let bold = sans(14.0, 600.0);
        let label = bold.width(&p, self.button);
        let more = if self.out { 4.0 + 13.0 } else { 0.0 };
        let at = pos2(b.center().x - (label + more) / 2.0, y + 11.5);
        bold.line(&p, self.button, at, Side::Left, LH, self.fg);
        if self.out {
            let icon = Rect::from_min_size(pos2(at.x + label + 4.0, y + 16.0), vec2(13.0, 13.0));
            art(ui, icon, face::OUT, self.fg);
        }
        y += 54.0;
        let link = link(ui, self.link, pos2(r.center().x, y), Side::Center);

        let f = sans(12.0, 400.0);
        let g = f.wrap(&p, self.note, MUTED, w, 18.0, 9);
        let at = pos2(x, r.bottom() - 25.0 - 18.0 * g.rows.len() as f32);
        f.place(&p, g, at, Side::Left, 18.0, MUTED);
        (resp.clicked(), link)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Look {
    Copper,
    Line,
}

impl Look {
    fn weight(self) -> f32 {
        match self {
            Look::Copper => 600.0,
            Look::Line => 500.0,
        }
    }
}

fn pill_width(p: &egui::Painter, label: &str, weight: f32) -> f32 {
    let edges = if weight == 500.0 { 2.0 } else { 0.0 };
    sans(14.0, weight).width(p, label) + 40.0 + edges
}

fn pill(ui: &egui::Ui, r: Rect, label: &str, look: Look) -> bool {
    let resp = clickable(ui, r, label, WidgetType::Button);
    let p = ui.painter();
    let (fill, line) = match (look, resp.hovered()) {
        (Look::Copper, false) => (COPPER, COPPER),
        (Look::Copper, true) => (COPPER.gamma_multiply(0.92), COPPER.gamma_multiply(0.92)),
        (Look::Line, false) => (Color32::WHITE, FIELD_LINE),
        (Look::Line, true) => (BONE, FIELD_LINE),
    };
    boxed(p, r, r.height() / 2.0, fill, line);
    let at = pos2(r.center().x, r.center().y - LH / 2.0);
    sans(14.0, look.weight()).line(p, label, at, Side::Center, LH, TEXT);
    resp.clicked()
}

fn link(ui: &egui::Ui, text: &str, at: Pos2, side: Side) -> bool {
    let p = ui.painter();
    let face = sans(13.0, 400.0).underlined();
    let w = face.width(p, text);
    let x = match side {
        Side::Left => at.x,
        Side::Center => at.x - w / 2.0,
        Side::Right => at.x - w,
    };
    let r = Rect::from_min_size(pos2(x, at.y), vec2(w, LH));
    let resp = clickable(ui, r, text, WidgetType::Link);
    let color = if resp.hovered() { TEXT } else { ACCENT };
    face.line(p, text, pos2(x, at.y), Side::Left, LH, color);
    resp.clicked()
}

/// A paragraph, as wide as there's room.
fn para(ui: &mut egui::Ui, face: Face, text: &str, color: Color32, height: f32) {
    let w = ui.available_width();
    let g = face.wrap(ui.painter(), text, color, w, height, 12);
    let size = vec2(w, height * g.rows.len() as f32);
    let (r, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    resp.widget_info(|| egui::WidgetInfo::labeled(WidgetType::Label, true, text));
    face.place(ui.painter(), g, r.min, Side::Left, height, color);
}

fn header(ui: &mut egui::Ui, icon: &'static str, title: &str, sub: &str) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 42.0), egui::Sense::hover());
    let p = ui.painter().clone();
    let tile = Rect::from_min_size(r.min + vec2(0.0, 1.0), vec2(40.0, 40.0));
    p.rect_filled(tile, CornerRadius::same(12), BONE);
    let at = Rect::from_center_size(tile.center(), vec2(20.0, 20.0));
    art(ui, at, icon, TEXT);
    let x = r.left() + 52.0;
    sans(18.0, 600.0).line(&p, title, pos2(x, r.top()), Side::Left, 24.0, TEXT);
    let w = r.right() - x;
    let at = pos2(x, r.top() + 24.0);
    sans(12.0, 400.0).fit(&p, sub, at, Side::Left, 18.0, MUTED, w);
    ui.add_space(16.0);
}

/// What has been checked, each with a tick.
fn ticks(ui: &mut egui::Ui, lines: &[String]) {
    egui::Frame::new()
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            let w = ui.available_width() - 26.0;
            let face = sans(13.0, 400.0);
            for (i, text) in lines.iter().filter(|l| !l.is_empty()).enumerate() {
                if i > 0 {
                    ui.add_space(8.0);
                }
                let g = face.wrap(ui.painter(), text, TEXT, w, 20.0, 4);
                let size = vec2(w + 26.0, 20.0 * g.rows.len() as f32);
                let (r, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
                resp.widget_info(|| egui::WidgetInfo::labeled(WidgetType::Label, true, text));
                let icon = Rect::from_min_size(r.min + vec2(0.0, 2.0), vec2(16.0, 16.0));
                art(ui, icon, face::CHECK, READY);
                let at = r.min + vec2(26.0, 0.0);
                face.place(ui.painter(), g, at, Side::Left, 20.0, TEXT);
            }
        });
    ui.add_space(16.0);
}

fn waiting(ui: &mut egui::Ui, text: &str) {
    ui.horizontal(|ui| {
        ui.add(egui::Spinner::new().size(16.0).color(MUTED));
        ui.add_space(10.0);
        para(ui, sans(13.0, 400.0), text, MUTED, 20.0);
    });
    ui.add_space(16.0);
}

fn failed(ui: &mut egui::Ui, why: &str) {
    let mut chars = why.chars();
    let first: String = chars
        .next()
        .into_iter()
        .flat_map(char::to_uppercase)
        .collect();
    para(
        ui,
        sans(13.0, 400.0),
        &format!("{first}{}", chars.as_str()),
        ERR,
        20.0,
    );
    ui.add_space(16.0);
}

enum Hit {
    Link,
    Button,
}

/// A sheet's last line: a link, and the button that moves on.
fn footer(ui: &mut egui::Ui, text: &str, button: Option<(&str, bool)>) -> Option<Hit> {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), egui::Sense::hover());
    let mut hit = None;
    let at = pos2(r.left(), r.center().y - LH / 2.0);
    if link(ui, text, at, Side::Left) {
        hit = Some(Hit::Link);
    }
    if let Some((label, ready)) = button {
        let w = pill_width(ui.painter(), label, 600.0);
        let b = Rect::from_min_size(pos2(r.right() - w, r.top()), vec2(w, 44.0));
        let clicked = ui
            .scope(|ui| {
                if !ready {
                    ui.disable();
                }
                pill(ui, b, label, Look::Copper)
            })
            .inner;
        if clicked && ready {
            hit = Some(Hit::Button);
        }
    }
    hit
}

fn label_pair(p: &egui::Painter, at: Pos2, name: &str, detail: &str, w: f32) {
    sans(15.0, 600.0).fit(p, name, at, Side::Left, 22.0, TEXT, w);
    let at = at + vec2(0.0, 22.0);
    sans(13.0, 400.0).fit(p, detail, at, Side::Left, 20.0, MUTED, w);
}

fn answered(a: Option<&Attempt>) -> String {
    match a.and_then(|a| a.ms) {
        Some(ms) => format!("Test request answered in {}", super::seconds(ms)),
        None => String::new(),
    }
}

fn models(a: Option<&Account>) -> String {
    let names: Vec<&str> = a
        .iter()
        .flat_map(|a| a.models.iter().take(3).map(|m| m.name.as_str()))
        .collect();
    if names.is_empty() {
        return String::new();
    }
    format!("Models you can use: {}", names.join(", "))
}
