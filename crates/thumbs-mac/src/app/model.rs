//! The model sheet: on a first run, and from the sidebar's model line, the
//! user picks a provider and pastes its API key.  `thumbs setup` checks the
//! key, keeps it in the Keychain and writes the config, then the app restarts
//! its node on it.  The key goes from this field to that process's stdin and
//! nowhere else.

use std::sync::mpsc::{Receiver, channel};

use eframe::egui::{self, Align, Color32, CornerRadius, Layout, Margin, RichText, Stroke};

use super::{App, BORDER, COPPER, ERR, MUTED, OK, TEXT};
use crate::launch;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Provider {
    Anthropic,
    Openai,
}

impl Provider {
    fn label(self) -> &'static str {
        match self {
            Provider::Anthropic => "Anthropic",
            Provider::Openai => "OpenAI",
        }
    }
    fn arg(self) -> &'static str {
        match self {
            Provider::Anthropic => "anthropic",
            Provider::Openai => "openai",
        }
    }
    fn keys_page(self) -> &'static str {
        match self {
            Provider::Anthropic => "https://console.anthropic.com/settings/keys",
            Provider::Openai => "https://platform.openai.com/api-keys",
        }
    }
    fn hint(self) -> &'static str {
        match self {
            Provider::Anthropic => "sk-ant-…",
            Provider::Openai => "sk-…",
        }
    }
}

pub struct ModelSheet {
    provider: Provider,
    key: String,
    /// Set while `thumbs setup` and the restart run.
    busy: Option<Receiver<Result<String, String>>>,
    /// Why the last try failed.
    error: Option<String>,
    /// A first run can't be dismissed: there's no model to fall back on.
    first: bool,
}

impl ModelSheet {
    pub fn new(first: bool) -> ModelSheet {
        ModelSheet {
            provider: Provider::Anthropic,
            key: String::new(),
            busy: None,
            error: None,
            first,
        }
    }
}

impl App {
    /// Opens the sheet from the sidebar's model line.
    pub(super) fn change_model(&mut self) {
        if self.model_sheet.is_none() {
            self.model_sheet = Some(ModelSheet::new(false));
        }
    }

    pub(super) fn model_sheet(&mut self, ctx: &egui::Context) {
        let Some(sheet) = self.model_sheet.as_mut() else {
            return;
        };
        if let Some(rx) = &sheet.busy {
            match rx.try_recv() {
                Ok(Ok(line)) => {
                    self.launch = line;
                    self.model_sheet = None;
                    return;
                }
                Ok(Err(why)) => {
                    sheet.busy = None;
                    sheet.error = Some(why);
                }
                Err(_) => ctx.request_repaint_after(std::time::Duration::from_millis(200)),
            }
        }
        let mut close = false;
        let mut go = false;
        let busy = sheet.busy.is_some();
        egui::Modal::new(egui::Id::new("model-sheet"))
            .frame(
                egui::Frame::new()
                    .fill(Color32::WHITE)
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(CornerRadius::same(20))
                    .inner_margin(Margin::same(28)),
            )
            .show(ctx, |ui| {
                ui.set_width(420.0);
                let title = if sheet.first {
                    "Welcome to thumbs"
                } else {
                    "Change the model"
                };
                ui.label(RichText::new(title).size(20.0).strong().color(TEXT));
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "thumbs reads sites and builds tools for you with a model. \
                         Connect one with an API key.",
                    )
                    .color(TEXT),
                );
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    for p in [Provider::Anthropic, Provider::Openai] {
                        let on = sheet.provider == p;
                        let b = egui::Button::new(RichText::new(p.label()).color(TEXT).strong())
                            .fill(if on {
                                COPPER
                            } else {
                                Color32::from_rgb(0xee, 0xea, 0xe0)
                            })
                            .corner_radius(CornerRadius::same(14));
                        if ui.add_enabled(!busy, b).clicked() && !on {
                            sheet.provider = p;
                            sheet.error = None;
                        }
                    }
                });
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("No key yet?").color(MUTED));
                    if ui
                        .link(format!("Make one at {}", host(sheet.provider.keys_page())))
                        .clicked()
                    {
                        open(sheet.provider.keys_page());
                    }
                });
                ui.add_space(8.0);
                let field = ui.add_enabled(
                    !busy,
                    egui::TextEdit::singleline(&mut sheet.key)
                        .password(true)
                        .hint_text(format!(
                            "{} API key  {}",
                            sheet.provider.label(),
                            sheet.provider.hint()
                        ))
                        .desired_width(f32::INFINITY)
                        .margin(Margin::symmetric(10, 8)),
                );
                if !busy && sheet.key.is_empty() {
                    field.request_focus();
                }
                let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "It goes to your Keychain. thumbs sends it only to the provider; \
                         no model or tool sees it.",
                    )
                    .small()
                    .color(MUTED),
                );
                if let Some(why) = &sheet.error {
                    ui.add_space(8.0);
                    ui.label(RichText::new(why).color(ERR));
                }
                ui.add_space(16.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let filled = !sheet.key.trim().is_empty();
                    let label = if busy { "Checking…" } else { "Connect" };
                    let b = egui::Button::new(RichText::new(label).color(TEXT).strong())
                        .fill(COPPER)
                        .corner_radius(CornerRadius::same(16));
                    if ui.add_enabled(filled && !busy, b).clicked() || (entered && filled && !busy)
                    {
                        go = true;
                    }
                    if !sheet.first
                        && ui
                            .add_enabled(
                                !busy,
                                egui::Button::new("Cancel").corner_radius(CornerRadius::same(16)),
                            )
                            .clicked()
                    {
                        close = true;
                    }
                    if busy {
                        ui.spinner();
                        ui.label(RichText::new("Checking the key").small().color(OK));
                    }
                });
            });
        if close {
            self.model_sheet = None;
            return;
        }
        if go {
            let key = std::mem::take(&mut sheet.key);
            let provider = sheet.provider.arg();
            let url = self.url.clone();
            let (tx, rx) = channel();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let done =
                    launch::setup_model(provider, &key).and_then(
                        |line| match launch::restart_node(&url) {
                            launch::Node::Failed(why) => Err(format!("{line} {why}")),
                            _ => Ok(line),
                        },
                    );
                let _ = tx.send(done);
                ctx.request_repaint();
            });
            sheet.error = None;
            sheet.busy = Some(rx);
        }
    }
}

fn host(url: &str) -> &str {
    url.split("://")
        .nth(1)
        .and_then(|r| r.split('/').next())
        .unwrap_or(url)
}

fn open(url: &str) {
    let _ = std::process::Command::new("open").arg(url).spawn();
}
