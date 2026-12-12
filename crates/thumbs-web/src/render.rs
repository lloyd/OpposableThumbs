//! HTML for the web UI.  Every page is a Rust string template, and nothing
//! the browser runs is a script (rule 1): live updates come from documents
//! that never finish loading, and state changes from `<style>` tags appended
//! to them, since a later rule of equal specificity wins.

use std::fmt::Write;

use serde_json::Value;
use thumbs_proto::{Event, EventKind, SessionInfo, SessionState};

use crate::clock::clock;
use crate::md::{self, Block, Inline, Line};

pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Percent-encodes a query value, so a session id can't break out of a URL.
pub fn url(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// A CSS string literal.  Hex escapes keep quotes, newlines and `</style>`
/// from ending the string or the tag early.
fn css_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        if c.is_alphanumeric() && c.is_ascii() || " .-_:/@".contains(c) {
            out.push(c);
        } else {
            let _ = write!(out, "\\{:x} ", c as u32);
        }
    }
    out.push('"');
    out
}

/// Turns a call id into something safe to use as an element id.
fn dom_id(call_id: &str) -> String {
    let clean: String = call_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("t-{clean}")
}

fn inline_html(s: &str) -> String {
    let mut out = String::new();
    for run in md::inline(s) {
        match run {
            Inline::Plain(t) => out.push_str(&esc(t)),
            Inline::Code(t) => {
                let _ = write!(out, "<code>{}</code>", esc(t));
            }
            Inline::Bold(t) => {
                let _ = write!(out, "<strong>{}</strong>", esc(t));
            }
        }
    }
    out
}

/// Model text as HTML: code fences become `<pre>` blocks, and the prose
/// keeps its line breaks because bubbles are `pre-wrap`.
pub fn markdown(text: &str) -> String {
    let mut out = String::new();
    for block in md::blocks(text) {
        match block {
            Block::Text(t) => {
                let lines: Vec<String> = t
                    .lines()
                    .map(|l| match md::line(l) {
                        Line::Heading(h) => format!("<strong class=h>{}</strong>", inline_html(h)),
                        Line::Bullet(indent, item) => {
                            format!("{}\u{2022} {}", esc(indent), inline_html(item))
                        }
                        Line::Plain(p) => inline_html(p),
                    })
                    .collect();
                let _ = write!(out, "<div class=p>{}</div>", lines.join("\n"));
            }
            Block::Code { lang, body, .. } => {
                let label = if lang.is_empty() {
                    String::new()
                } else {
                    format!("<span class=lang>{}</span>", esc(lang))
                };
                let _ = write!(out, "<pre class=code>{label}{}</pre>", esc(body));
            }
        }
    }
    out
}

/// The interesting part of a tool's arguments on one line: the command for
/// bash, the path for read, and so on.
pub fn args_summary(args: &str) -> String {
    let value: Option<Value> = serde_json::from_str(args).ok();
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
    let flat = picked
        .unwrap_or(args)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    cut(&flat, 140)
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('\u{2026}');
    out
}

/// Arguments as indented JSON when they parse, as sent when they don't.
fn args_pretty(args: &str) -> String {
    serde_json::from_str::<Value>(args)
        .ok()
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_else(|| args.to_string())
}

/// Which endpoint a session talks to, from its `session.opened` config:
/// the profile when the node names one, the client kind and the host.
pub fn endpoint(config: &Value) -> String {
    let model = &config["model"];
    let host = model["base_url"]
        .as_str()
        .map(|u| {
            let u = u.split_once("://").map_or(u, |(_, rest)| rest);
            u.split('/').next().unwrap_or(u).to_string()
        })
        .unwrap_or_default();
    [
        config["profile"].as_str().map(|p| format!("profile {p}")),
        model["kind"].as_str().map(String::from),
        Some(host).filter(|h| !h.is_empty()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" \u{b7} ")
}

const BASE_CSS: &str = r#"
:root{--bg:#f7f7f5;--panel:#fff;--ink:#1d1d1f;--muted:#6e6e73;--line:#e5e5ea;
--accent:#3a63d8;--accent-soft:#e8eefc;--user:#3a63d8;--ok:#1f8f4e;--warn:#b25d00;--bad:#c62828;
--mono:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace}
*{box-sizing:border-box}
html,body{margin:0;padding:0}
body{font:15px/1.5 system-ui,-apple-system,"Segoe UI",Roboto,sans-serif;color:var(--ink);background:var(--bg)}
a{color:var(--accent);text-decoration:none}
a:hover{text-decoration:underline}
"#;

/// The shell of every complete page.
fn page(title: &str, css: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=en><head><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>{}</title><style>{BASE_CSS}{css}</style></head><body>{body}</body></html>",
        esc(title)
    )
}

const CHAT_CSS: &str = r#"
body{height:100vh;display:grid;grid-template-rows:auto 1fr auto;overflow:hidden}
header{display:flex;align-items:center;gap:16px;padding:10px 20px;background:var(--panel);border-bottom:1px solid var(--line)}
.brand{font-weight:650;letter-spacing:-.01em;white-space:nowrap}
.brand span{color:var(--accent)}
header iframe{flex:1;height:30px;border:0;min-width:0}
nav{display:flex;gap:14px;font-size:14px;white-space:nowrap}
main iframe,footer iframe{display:block;width:100%;height:100%;border:0}
footer{height:76px;background:var(--panel);border-top:1px solid var(--line)}
"#;

/// The chat page: a header, the live transcript and the composer, each live
/// part its own frame so nothing on the page needs to reload.
pub fn chat_page(session: &str) -> String {
    let s = url(session);
    let body = format!(
        "<header><div class=brand>opposable<span>thumbs</span></div>\
         <iframe src=\"/status?session={s}\" title=status></iframe>\
         <nav><a href=\"/sessions\">sessions</a><a href=\"/traces\">traces</a></nav></header>\
         <main><iframe src=\"/stream?session={s}\" title=transcript></iframe></main>\
         <footer><iframe src=\"/compose?session={s}\" name=composer title=composer></iframe></footer>"
    );
    page(&format!("{session} - opposable thumbs"), CHAT_CSS, &body)
}

const COMPOSE_CSS: &str = r#"
body{background:var(--panel)}
form{display:flex;align-items:center;gap:10px;max-width:860px;margin:0 auto;padding:16px 20px}
#mode{display:none;font-size:12px;font-weight:650;padding:3px 9px;border-radius:999px;background:var(--accent-soft);color:var(--accent);white-space:nowrap}
#mode::after{content:"working \b7  Enter steers"}
input[type=text]{flex:1;font:inherit;padding:10px 14px;border:1px solid var(--line);border-radius:12px;background:var(--bg);outline:none}
input[type=text]:focus{border-color:var(--accent);background:#fff;box-shadow:0 0 0 3px var(--accent-soft)}
label{font-size:13px;color:var(--muted);display:flex;align-items:center;gap:4px;white-space:nowrap;padding:4px 8px;border-radius:8px}
label:has(input:checked){background:#fdecea;color:var(--bad);font-weight:600}
button{font:inherit;font-weight:550;padding:9px 16px;border-radius:10px;border:1px solid var(--accent);background:var(--accent);color:#fff;cursor:pointer}
button .steer{display:none}
button.ghost{background:transparent;color:var(--muted);border-color:var(--line);display:none}
button.ghost:hover{color:var(--bad);border-color:var(--bad)}
"#;

/// The composer, a live document so it can switch to steering while the
/// session works.  Submitting it reloads only its own frame, which clears
/// the input and leaves the transcript streaming.
pub fn compose_head(session: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=utf-8><style>{BASE_CSS}{COMPOSE_CSS}</style></head><body>{}\
         <form method=post action=\"/say\">\
         <span id=mode></span>\
         <input type=hidden name=session value=\"{}\">\
         <input type=text name=text placeholder=\"Message the agent\" autocomplete=off autofocus required>\
         <label title=\"Cut off the model call in progress so the agent reads this now\"><input type=checkbox name=urgent>urgent</label>\
         <button type=submit><span class=send>Send</span><span class=steer>Steer</span></button>\
         <button type=submit class=ghost formaction=\"/cancel\" formnovalidate>Stop</button>\
         </form>\n",
        padding(),
        esc(session)
    )
}

/// Restyles the composer for the session's state: while it works, the send
/// button steers, and the mode badge and Stop button show.
pub fn compose_update(working: bool) -> String {
    let (show, hide) = if working {
        ("inline-block", "none")
    } else {
        ("none", "inline")
    };
    format!(
        "<style>#mode,button.ghost,button .steer{{display:{show}}}button .send{{display:{hide}}}</style>\n"
    )
}

/// Browsers hold back rendering a streamed document until they've seen a
/// little of it, so live pages start with this much filler.
fn padding() -> String {
    format!("<!--{}-->\n", " ".repeat(2048))
}

const STATUS_CSS: &str = r#"
body{background:transparent;font-size:13px;color:var(--muted);display:flex;align-items:center;gap:10px;height:30px;overflow:hidden;white-space:nowrap}
.sess{font-weight:600;color:var(--ink)}
#model{font-family:var(--mono);font-size:12px}
#endpoint{font-size:12px;color:var(--muted);overflow:hidden;text-overflow:ellipsis}
#state{padding:2px 10px;border-radius:999px;background:var(--line);color:var(--muted);font-weight:550}
#state::after{content:"connecting"}
"#;

pub fn status_head(session: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=utf-8><style>{BASE_CSS}{STATUS_CSS}</style></head><body>{}\
         <span class=sess>{}</span><span id=state></span><span id=model></span><span id=endpoint></span>\n",
        padding(),
        esc(session)
    )
}

pub fn status_update(model: &str, endpoint: &str, state: Option<SessionState>) -> String {
    let (label, bg, fg) = match state {
        Some(SessionState::Working) => ("working", "var(--accent-soft)", "var(--accent)"),
        Some(SessionState::Idle) => ("idle", "#e6f4ea", "var(--ok)"),
        None => ("no session", "#fdecea", "var(--bad)"),
    };
    format!(
        "<style>#model::after{{content:{}}}#endpoint::after{{content:{}}}#state{{background:{bg};color:{fg}}}#state::after{{content:{}}}</style>\n",
        css_str(model),
        css_str(endpoint),
        css_str(label)
    )
}

const STREAM_CSS: &str = r#"
body{background:var(--bg)}
.scroll{height:100vh;overflow:auto;display:flex;flex-direction:column-reverse}
.log,#typing{width:100%;max-width:860px;margin:0 auto;padding:0 20px}
.log{padding-top:20px}
.msg{display:flex;align-items:flex-end;gap:8px;margin:10px 0}
.msg .bubble{max-width:78%;padding:10px 14px;border-radius:16px;white-space:pre-wrap;overflow-wrap:anywhere;box-shadow:0 1px 1px rgba(0,0,0,.04)}
.msg .at{font-size:11px;color:var(--muted);opacity:0;transition:opacity .15s;padding-bottom:4px;white-space:nowrap}
.msg:hover .at{opacity:1}
.msg.user{flex-direction:row-reverse}
.bubble .p{white-space:pre-wrap}
.bubble code{font:13px var(--mono);background:rgba(0,0,0,.06);padding:1px 5px;border-radius:5px}
.msg.user .bubble code{background:rgba(255,255,255,.2)}
.bubble pre.code{position:relative;margin:8px 0;padding:10px 12px;background:#1f2329;color:#e6e6e6;border-radius:10px;font:12.5px/1.5 var(--mono);white-space:pre;overflow-x:auto}
.bubble pre.code .lang{position:absolute;top:4px;right:8px;font-size:10.5px;color:#9aa0a6;text-transform:lowercase}
.bubble .h{font-size:15.5px}
.msg.user .bubble{background:var(--user);color:#fff;border-bottom-right-radius:4px}
.msg.assistant .bubble{background:var(--panel);border:1px solid var(--line);border-bottom-left-radius:4px}
.msg.ask .bubble{background:#fff8e6;border:1px solid #f0d9a8}
.from{display:block;font-size:11px;opacity:.75;margin-bottom:2px;font-weight:600;text-transform:uppercase;letter-spacing:.04em}
.tool{margin:6px 0;width:fit-content;min-width:300px;max-width:78%;font:12.5px/1.45 var(--mono);background:var(--panel);border:1px solid var(--line);border-radius:10px}
.tool summary{cursor:pointer;padding:6px 10px;list-style:none;display:flex;gap:8px;align-items:baseline;overflow:hidden;white-space:nowrap}
.tool summary::-webkit-details-marker{display:none}
.tool summary::before{content:"\25B8";color:var(--muted)}
.tool[open] summary::before{content:"\25BE"}
.tool .name{font-weight:650;color:var(--accent)}
.tool .args{color:var(--ink);overflow:hidden;text-overflow:ellipsis}
.tool .st{margin-left:auto;font-size:11px;color:var(--warn);animation:b 1.2s infinite}
.tool .first{color:var(--muted);overflow:hidden;text-overflow:ellipsis}
.tool pre{margin:0;padding:8px 10px;border-top:1px solid var(--line);white-space:pre-wrap;overflow-wrap:anywhere;max-height:320px;overflow:auto;background:#fafafa;border-radius:0 0 10px 10px}
.tool.ret{margin-left:18px}
.tool.ret.ok .name{color:var(--ok)}
.tool.ret.fail{border-color:#f3c4c4}
.tool.ret.fail .name{color:var(--bad)}
.meta{margin:8px 0;font-size:12px;color:var(--muted)}
.status{margin:8px 0;font-size:14px;color:var(--accent)}
.signin{margin:10px 0;padding:12px 16px;width:fit-content;border-radius:12px;background:#fff8e6;border:1px solid #f0d9a8}
.signin .code{font:700 28px/1.3 var(--mono);letter-spacing:.06em;margin:2px 0 4px}
.signin a{color:var(--accent);font-size:13px}
.turn{display:flex;align-items:center;gap:10px;margin:14px 0 18px;font-size:12px;color:var(--muted)}
.turn::before,.turn::after{content:"";flex:1;border-top:1px solid var(--line)}
.err{margin:10px 0;padding:8px 12px;border-radius:10px;background:#fdecea;color:var(--bad);font-size:14px}
#typing{display:none;gap:5px;padding-bottom:14px}
#typing i{width:7px;height:7px;border-radius:50%;background:#b8b8c0;animation:b 1.2s infinite}
#typing i:nth-child(2){animation-delay:.2s}
#typing i:nth-child(3){animation-delay:.4s}
@keyframes b{0%,80%,100%{opacity:.3}40%{opacity:1}}
"#;

/// The start of a transcript.  The scroll box is `column-reverse`, so its
/// first child (the typing dots) sits at the bottom and the view stays
/// pinned to the newest content with no script to scroll it.
pub fn stream_head() -> String {
    format!(
        "<!doctype html><html><head><meta charset=utf-8><style>{BASE_CSS}{STREAM_CSS}</style></head><body>{}\
         <div class=scroll><div id=typing><i></i><i></i><i></i></div><div class=log>\n",
        padding()
    )
}

pub fn stream_tail(why: &str) -> String {
    format!(
        "<div class=err>{}</div></div></div></body></html>\n",
        esc(why)
    )
}

pub fn error_fragment(message: &str) -> String {
    format!("<div class=err>{}</div>\n", esc(message))
}

fn typing(on: bool) -> String {
    format!(
        "<style>#typing{{display:{}}}</style>\n",
        if on { "flex" } else { "none" }
    )
}

/// One chat bubble.  `html` is already escaped; the time shows on hover.
fn bubble(class: &str, from: Option<&str>, html: &str, time: Option<&str>) -> String {
    let from = from
        .map(|f| format!("<span class=from>{}</span>", esc(f)))
        .unwrap_or_default();
    let (title, at) = match time {
        Some(t) => (
            format!(" title=\"{}\"", esc(t)),
            format!("<span class=at>{}</span>", esc(t)),
        ),
        None => (String::new(), String::new()),
    };
    format!("<div class=\"msg {class}\"{title}><div class=bubble>{from}{html}</div>{at}</div>\n")
}

fn tokens(n: u64) -> String {
    if n >= 10_000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

fn duration(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else {
        format!("{ms} ms")
    }
}

fn bytes(n: u64) -> String {
    if n >= 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

/// Turns a session's events into transcript HTML, one fragment per event.
#[derive(Default)]
pub struct Transcript {
    /// The session shown, which a prompt's answer names.
    pub session: String,
    /// Seconds east of UTC for the times shown beside messages.
    pub offset: i64,
    /// An assistant bubble is open and taking `text.delta` spans.
    open: bool,
    /// The streamed bubble the next assistant message repeats (rule 14), by
    /// number, with the text it got.
    streamed: Option<(u32, String)>,
    bubbles: u32,
    /// A turn is running, so user input that arrives now is a steer.
    working: bool,
    /// A run of tool registrations or requests shown as one line: what, how
    /// many, and the line's number, so the next one can hide it.
    fold: Option<(&'static str, u32, u32)>,
    folds: u32,
}

impl Transcript {
    pub fn new(offset: i64) -> Transcript {
        Transcript {
            offset,
            ..Transcript::default()
        }
    }

    pub fn event(&mut self, e: &Event) -> String {
        let mut out = String::new();
        if let EventKind::TextDelta { text } = &e.kind {
            if !self.open {
                self.bubbles += 1;
                let _ = write!(
                    out,
                    "<div class=\"msg assistant\" id=d{}><div class=bubble>",
                    self.bubbles
                );
                self.open = true;
                self.streamed = Some((self.bubbles, String::new()));
            }
            if let Some((_, so_far)) = &mut self.streamed {
                so_far.push_str(text);
            }
            let _ = write!(out, "<span>{}</span>", esc(text));
            return out;
        }
        if let EventKind::Message { role, text, .. } = &e.kind
            && role == "assistant"
            && let Some((n, so_far)) = self.streamed.take()
        {
            out.push_str(&self.close());
            if so_far.trim() == text.trim() && !md::has_markup(text) {
                return out;
            }
            // The streamed bubble shows raw text, and deltas from before this
            // page attached are gone, so the finished message replaces it.
            let _ = write!(out, "<style>#d{n}{{display:none}}</style>");
        }
        let time = clock(&e.at, self.offset);
        let body = self.fragment(&e.kind, time.as_deref());
        if body.is_empty() {
            return out;
        }
        out.push_str(&self.close());
        out.push_str(&body);
        out
    }

    fn close(&mut self) -> String {
        if std::mem::take(&mut self.open) {
            "</div></div>\n".into()
        } else {
            String::new()
        }
    }

    /// One more of a run: the line for the run so far, hiding the last.
    fn folded(&mut self, what: &'static str, line: impl Fn(u32) -> String) -> String {
        let (n, hide) = match self.fold {
            Some((w, n, id)) if w == what => (n + 1, Some(id)),
            _ => (1, None),
        };
        self.folds += 1;
        self.fold = Some((what, n, self.folds));
        let mut out = String::new();
        if let Some(id) = hide {
            let _ = write!(out, "<style>#f{id}{{display:none}}</style>");
        }
        let _ = writeln!(out, "<div class=meta id=f{}>{}</div>", self.folds, line(n));
        out
    }

    /// A script's or the harness's step: status lines and sign-in codes
    /// stand out, requests fold into one line, and a run's end is left to
    /// its tool row.
    fn step(&mut self, what: &str, text: &str) -> String {
        match what {
            "status" => {
                let mut out = String::new();
                if text.starts_with("Signed in") {
                    out.push_str(
                        "<style>.signin{opacity:.55}.signin a{pointer-events:none}</style>",
                    );
                }
                let _ = writeln!(out, "<div class=status>\u{2726} {}</div>", esc(text));
                out
            }
            "sign_in" => {
                let rest = text.strip_prefix("Sign in at ").unwrap_or(text);
                let (url, code) = rest.split_once(" with code ").unwrap_or(("", rest));
                format!(
                    "<div class=signin><span class=from>sign in</span><div class=code>{}</div>\
                     <a href=\"{}\" target=_blank rel=noopener>{}</a></div>\n",
                    esc(code.trim()),
                    esc(url.trim()),
                    esc(url.trim())
                )
            }
            "http" => {
                let text = esc(text);
                self.folded("http", |n| {
                    if n == 1 {
                        text.clone()
                    } else {
                        format!("{n} requests \u{b7} {text}")
                    }
                })
            }
            "end" if !text.starts_with("ended:") => String::new(),
            _ => format!("<div class=meta>{} \u{b7} {}</div>\n", esc(what), esc(text)),
        }
    }

    fn fragment(&mut self, kind: &EventKind, time: Option<&str>) -> String {
        let folds = match kind {
            EventKind::ToolsChanged { change, .. } => change == "added",
            EventKind::ScriptStep { what, .. } => what == "http",
            _ => false,
        };
        if !folds {
            self.fold = None;
        }
        match kind {
            EventKind::SessionOpened { model, cwd, .. } => {
                format!(
                    "<div class=meta>session opened · {} · {}</div>\n",
                    esc(model),
                    esc(cwd)
                )
            }
            EventKind::TurnStarted {} => {
                self.streamed = None;
                self.working = true;
                typing(true)
            }
            EventKind::Goal { title, new: true } => {
                format!("<div class=meta>goal · {}</div>\n", esc(title))
            }
            EventKind::Goal { .. } => String::new(),
            EventKind::TurnEnded {
                reason,
                ms,
                steps,
                tokens_in,
                tokens_out,
                cached,
            } => {
                self.streamed = None;
                self.working = false;
                let cache = if *cached > 0 {
                    format!(" ({} cached)", tokens(*cached))
                } else {
                    String::new()
                };
                let at = time.map(|t| format!(" · {t}")).unwrap_or_default();
                format!(
                    "{}<div class=turn>{} · {} step{} · {} · {} in{cache} / {} out{}</div>\n",
                    typing(false),
                    esc(reason),
                    steps,
                    if *steps == 1 { "" } else { "s" },
                    duration(*ms),
                    tokens(*tokens_in),
                    tokens(*tokens_out),
                    esc(&at)
                )
            }
            EventKind::Message { role, text, from } => {
                if role == "user" {
                    let from = from.as_deref().filter(|f| *f != "user");
                    bubble("user", from, &esc(text), time)
                } else {
                    bubble("assistant", from.as_deref(), &markdown(text), time)
                }
            }
            EventKind::Ask { text } => bubble("ask", Some("question"), &markdown(text), time),
            EventKind::InboxReceived { from, text, urgent } => {
                // The user's own words need no name; anyone else's do, and a
                // message that lands mid-turn says it steered.
                let mut tags: Vec<&str> = Vec::new();
                if from != "user" {
                    tags.push(from);
                }
                if *urgent {
                    tags.push("urgent");
                } else if self.working {
                    tags.push("steer");
                }
                let label = (!tags.is_empty()).then(|| tags.join(" · "));
                bubble("user", label.as_deref(), &esc(text), time)
            }
            EventKind::ToolCalled {
                call_id,
                tool,
                version,
                args,
                ..
            } => format!(
                "<details class=tool id=\"{}\"><summary><span class=name title=\"version {version}\">{}</span>\
                 <span class=args>{}</span><span class=st>running</span></summary><pre>{}</pre></details>\n",
                dom_id(call_id),
                esc(tool),
                esc(&args_summary(args)),
                esc(&args_pretty(args))
            ),
            EventKind::ToolReturned {
                call_id,
                ok,
                ms,
                preview,
                bytes: n,
                ..
            } => {
                let first = preview.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
                format!(
                    "<style>#{} .st{{display:none}}</style><details class=\"tool ret {}\"><summary>\
                     <span class=name>{}</span><span class=args>{} · {}</span><span class=first>{}</span></summary><pre>{}</pre></details>\n",
                    dom_id(call_id),
                    if *ok { "ok" } else { "fail" },
                    if *ok {
                        "\u{21b3} ok"
                    } else {
                        "\u{2717} failed"
                    },
                    duration(*ms),
                    bytes(*n),
                    esc(&cut(first.trim(), 80)),
                    esc(preview)
                )
            }
            EventKind::ToolSearched {
                looking_for,
                goal,
                domains,
                searcher,
                found,
            } => {
                let mut detail = format!("goal: {goal}\nfound: {}", found.join(", "));
                if !domains.is_empty() {
                    let _ = write!(detail, "\ndomains: {}", domains.join(", "));
                }
                format!(
                    "<details class=tool><summary><span class=name>search</span><span class=args>{} \u{2192} {} via {}</span>\
                     </summary><pre>{}</pre></details>\n",
                    esc(looking_for),
                    found.len(),
                    esc(searcher),
                    esc(&detail)
                )
            }
            EventKind::ToolsChanged { name, change, .. } if change == "added" => {
                let name = esc(name);
                self.folded("added", |n| {
                    if n == 1 {
                        format!("tool {name} added")
                    } else {
                        format!("{n} tools added")
                    }
                })
            }
            EventKind::ToolsChanged {
                name,
                version,
                change,
            } => {
                format!(
                    "<div class=meta>tool {} {} (v{version})</div>\n",
                    esc(name),
                    esc(change)
                )
            }
            EventKind::JobStarted { job, tool } => {
                format!(
                    "<div class=meta>job {} started for {}</div>\n",
                    esc(job),
                    esc(tool)
                )
            }
            EventKind::JobFinished { job, ok } => {
                format!(
                    "<div class=meta>job {} {}</div>\n",
                    esc(job),
                    if *ok { "finished" } else { "failed" }
                )
            }
            EventKind::AgentSpawned { name, session } => format!(
                "<div class=meta>agent <a href=\"/?session={}\" target=_top>{}</a> spawned</div>\n",
                url(session),
                esc(name)
            ),
            EventKind::SessionClosed { reason } => {
                format!("<div class=meta>session closed: {}</div>\n", esc(reason))
            }
            EventKind::Error { message } => error_fragment(message),
            EventKind::ScriptStep { what, text, .. } => self.step(what, text),
            EventKind::SecretAsked {
                connection, name, ..
            } => format!(
                "<div class=meta>asked for your {} {}</div>\n",
                esc(connection),
                esc(name)
            ),
            EventKind::SecretSettled { .. } => String::new(),
            // The answer goes to the composer's frame, so the transcript
            // keeps streaming.  A prompt already settled answers nothing.
            EventKind::ConfirmAsked {
                ask,
                connection,
                what,
            } => format!(
                "<form class=meta method=post action=\"/confirm\" target=composer>{} wants to {} \
                 <input type=hidden name=session value=\"{}\">\
                 <input type=hidden name=ask value=\"{}\">\
                 <button name=allow value=yes>Allow</button> \
                 <button name=allow value=no>Refuse</button></form>\n",
                esc(connection),
                esc(what),
                esc(&self.session),
                esc(ask)
            ),
            EventKind::ConfirmSettled { ask, allowed } => format!(
                "<div class=meta>{} {}</div>\n",
                esc(ask),
                if *allowed { "allowed" } else { "refused" }
            ),
            EventKind::VerifyRan {
                why, exit, score, ..
            } => format!(
                "<div class=meta>verify ({}) exit {} · score {score:.3}</div>\n",
                esc(why),
                exit.map_or("none".to_string(), |c| c.to_string())
            ),
            EventKind::FilesRestored { files, score, .. } => format!(
                "<div class=meta>restored {} at score {score:.3}</div>\n",
                esc(&files.join(", "))
            ),
            EventKind::ModelCalled { .. } | EventKind::TextDelta { .. } => String::new(),
        }
    }
}

const LIST_CSS: &str = r#"
.wrap{max-width:860px;margin:0 auto;padding:28px 20px}
h1{font-size:20px;margin:0 0 18px}
.top{display:flex;gap:14px;margin-bottom:22px;font-size:14px}
table{width:100%;border-collapse:collapse;background:var(--panel);border:1px solid var(--line);border-radius:12px;overflow:hidden}
th,td{text-align:left;padding:9px 12px;border-bottom:1px solid var(--line);font-size:14px}
th{font-size:12px;color:var(--muted);font-weight:600;text-transform:uppercase;letter-spacing:.04em;background:#fafafa}
td.mono{font-family:var(--mono);font-size:12.5px;color:var(--muted)}
pre{background:var(--panel);border:1px solid var(--line);border-radius:12px;padding:14px;font:12.5px/1.5 var(--mono);white-space:pre-wrap;overflow-wrap:anywhere}
"#;

fn list_page(title: &str, inner: &str) -> String {
    let body = format!(
        "<div class=wrap><div class=top><a href=\"/\">chat</a><a href=\"/sessions\">sessions</a>\
         <a href=\"/traces\">traces</a></div><h1>{}</h1>{inner}</div>",
        esc(title)
    );
    page(&format!("{title} - opposable thumbs"), LIST_CSS, &body)
}

pub fn sessions_page(sessions: &[SessionInfo], traces: bool) -> String {
    if sessions.is_empty() {
        return list_page("Sessions", "<p>No sessions yet.</p>");
    }
    let mut rows = String::new();
    for s in sessions {
        let name = s.name.as_deref().unwrap_or(&s.id);
        let state = match s.state {
            SessionState::Idle => "idle",
            SessionState::Working => "working",
        };
        let trace = if traces {
            format!("<a href=\"/trace/{}\">trace</a>", url(&s.id))
        } else {
            String::new()
        };
        let _ = write!(
            rows,
            "<tr><td><a href=\"/?session={}\">{}</a></td><td>{state}</td><td class=mono>{}</td>\
             <td class=mono>{}</td><td>{}</td><td>{trace}</td></tr>",
            url(&s.id),
            esc(name),
            esc(&s.model),
            esc(&s.cwd),
            s.last_seq
        );
    }
    let table = format!(
        "<table><tr><th>session</th><th>state</th><th>model</th><th>cwd</th><th>events</th><th></th></tr>{rows}</table>"
    );
    list_page("Sessions", &table)
}

/// Trace output is plain text, the same the CLI prints.
pub fn text_page(title: &str, text: &str) -> String {
    list_page(title, &format!("<pre>{}</pre>", esc(text)))
}

pub fn message_page(title: &str, text: &str) -> String {
    list_page(title, &format!("<p>{}</p>", esc(text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: EventKind) -> Event {
        Event {
            seq: 1,
            parent: None,
            session: "main".into(),
            at: String::new(),
            kind,
        }
    }

    #[test]
    fn escapes_markup_everywhere() {
        let mut t = Transcript::default();
        let out = t.event(&ev(EventKind::Message {
            role: "user".into(),
            text: "<script>alert(1)</script>".into(),
            from: None,
        }));
        assert!(!out.contains("<script"));
        assert!(out.contains("&lt;script&gt;"));
        assert_eq!(url("a b/<c>"), "a%20b%2F%3Cc%3E");
        assert!(!css_str("x\"</style>").contains('<'));
    }

    #[test]
    fn streamed_text_is_not_drawn_twice() {
        let mut t = Transcript::default();
        let a = t.event(&ev(EventKind::TextDelta { text: "Hel".into() }));
        let b = t.event(&ev(EventKind::TextDelta { text: "lo".into() }));
        let c = t.event(&ev(EventKind::Message {
            role: "assistant".into(),
            text: "Hello".into(),
            from: None,
        }));
        assert!(a.starts_with("<div class=\"msg assistant\" id=d1>"));
        assert_eq!(b, "<span>lo</span>");
        assert_eq!(c, "</div></div>\n");
        let replayed = Transcript::default().event(&ev(EventKind::Message {
            role: "assistant".into(),
            text: "Hello".into(),
            from: None,
        }));
        assert!(replayed.contains("Hello"));
    }

    #[test]
    fn a_partial_stream_gives_way_to_the_full_message() {
        let mut t = Transcript::default();
        t.event(&ev(EventKind::TextDelta { text: "lo".into() }));
        let full = t.event(&ev(EventKind::Message {
            role: "assistant".into(),
            text: "Hello".into(),
            from: None,
        }));
        assert!(full.contains("#d1{display:none}"));
        assert!(full.contains(">Hello</div>"));
    }

    #[test]
    fn tool_return_clears_the_running_badge() {
        let mut t = Transcript::default();
        let call = t.event(&ev(EventKind::ToolCalled {
            call_id: "call 1".into(),
            tool: "read".into(),
            version: 1,
            args: "{\"path\":\"a\"}".into(),
            input: "blob:x".into(),
        }));
        let ret = t.event(&ev(EventKind::ToolReturned {
            call_id: "call 1".into(),
            tool: "read".into(),
            ok: true,
            ms: 13,
            preview: "fn main".into(),
            output: "blob:y".into(),
            bytes: 5120,
            effect: String::new(),
        }));
        assert!(call.contains("id=\"t-call_1\""));
        assert!(
            call.contains("<span class=args>a</span>"),
            "the path, not the JSON"
        );
        assert!(ret.contains("#t-call_1 .st{display:none}"));
        assert!(ret.contains("5.0 KB"));
        assert!(ret.contains("<span class=first>fn main</span>"));
    }

    #[test]
    fn markdown_makes_code_blocks_and_inline_marks() {
        let html = markdown("Try **this**:\n```sh\nls -l <dir>\n```\n* `big.txt` wins");
        assert!(html.contains("<strong>this</strong>"));
        assert!(html.contains("<pre class=code><span class=lang>sh</span>ls -l &lt;dir&gt;</pre>"));
        assert!(html.contains("\u{2022} <code>big.txt</code> wins"));
    }

    #[test]
    fn a_streamed_message_with_markup_is_redrawn_rendered() {
        let mut t = Transcript::default();
        t.event(&ev(EventKind::TextDelta {
            text: "use `ls`".into(),
        }));
        let full = t.event(&ev(EventKind::Message {
            role: "assistant".into(),
            text: "use `ls`".into(),
            from: None,
        }));
        assert!(full.contains("#d1{display:none}"));
        assert!(full.contains("<code>ls</code>"));
    }

    #[test]
    fn user_words_are_unlabelled_and_steers_say_so() {
        let mut t = Transcript::new(-8 * 3600);
        let said = |t: &mut Transcript, urgent| {
            t.event(&Event {
                at: "2026-12-05T05:12:24.535Z".into(),
                ..ev(EventKind::InboxReceived {
                    from: "user".into(),
                    text: "hi".into(),
                    urgent,
                })
            })
        };
        let idle = said(&mut t, false);
        assert!(!idle.contains("class=from"), "{idle}");
        assert!(idle.contains("<span class=at>21:12:24</span>"));
        t.event(&ev(EventKind::TurnStarted {}));
        assert!(said(&mut t, false).contains("<span class=from>steer</span>"));
        assert!(said(&mut t, true).contains("<span class=from>urgent</span>"));
        let agent = t.event(&ev(EventKind::InboxReceived {
            from: "agent:helper".into(),
            text: "done".into(),
            urgent: false,
        }));
        assert!(agent.contains("agent:helper · steer"));
    }

    #[test]
    fn a_write_is_a_form_that_answers_in_the_composers_frame() {
        let mut t = Transcript {
            session: "main".into(),
            ..Transcript::default()
        };
        let form = t.event(&ev(EventKind::ConfirmAsked {
            ask: "confirm-7".into(),
            connection: "club".into(),
            what: "POST api.example.com/rsvp<b>".into(),
        }));
        assert!(form.contains("action=\"/confirm\" target=composer"));
        assert!(form.contains("club wants to POST api.example.com/rsvp&lt;b&gt;"));
        assert!(form.contains("name=ask value=\"confirm-7\""));
        assert!(form.contains("name=allow value=yes") && form.contains("name=allow value=no"));
        assert!(chat_page("main").contains("name=composer"));
    }

    #[test]
    fn composer_and_status_follow_the_state() {
        assert!(
            compose_update(true).contains("#mode,button.ghost,button .steer{display:inline-block}")
        );
        assert!(compose_update(false).contains("button .send{display:inline}"));
        let config = serde_json::json!({"model": {"kind": "openai", "base_url": "http://127.0.0.1:8080/v1"}});
        assert_eq!(endpoint(&config), "openai \u{b7} 127.0.0.1:8080");
        let config = serde_json::json!({"profile": "haiku", "model": {"kind": "anthropic"}});
        assert_eq!(endpoint(&config), "profile haiku \u{b7} anthropic");
    }

    #[test]
    fn building_a_connector_reads_as_a_few_lines() {
        let mut t = Transcript::default();
        let step = |what: &str, text: &str| {
            ev(EventKind::ScriptStep {
                what: what.into(),
                text: text.into(),
                body: None,
            })
        };
        let added = |name: &str| {
            ev(EventKind::ToolsChanged {
                name: name.into(),
                version: 1,
                change: "added".into(),
            })
        };
        let out = t.event(&step("status", "Building a connector for github"));
        assert!(
            out.contains("class=status>\u{2726} Building a connector"),
            "{out}"
        );
        assert!(t.event(&added("github_a")).contains("tool github_a added"));
        let out = t.event(&added("github_b"));
        assert!(
            out.contains("2 tools added") && out.contains("#f1{display:none}"),
            "{out}"
        );
        let out = t.event(&step(
            "sign_in",
            "Sign in at https://github.com/login/device with code WDJB-MJHT",
        ));
        assert!(out.contains("<div class=code>WDJB-MJHT</div>"), "{out}");
        assert!(
            out.contains("href=\"https://github.com/login/device\""),
            "{out}"
        );
        assert!(
            t.event(&step("status", "Signed in to github"))
                .contains(".signin{opacity")
        );
        // A new run of registrations starts its own line.
        assert!(t.event(&added("github_c")).contains("tool github_c added"));
        assert_eq!(t.event(&step("end", "ended ok  fuel=1")), "");
        assert!(t.event(&step("end", "ended: boom")).contains("ended: boom"));
    }
}
