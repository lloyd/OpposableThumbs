//! HTML for the web UI.  Every page is a Rust string template, and nothing
//! the browser runs is a script (rule 1): live updates come from documents
//! that never finish loading, and state changes from `<style>` tags appended
//! to them, since a later rule of equal specificity wins.

use std::fmt::Write;

use thumbs_proto::{Event, EventKind, SessionInfo, SessionState};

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
         <footer><iframe src=\"/compose?session={s}\" title=composer></iframe></footer>"
    );
    page(&format!("{session} - opposable thumbs"), CHAT_CSS, &body)
}

const COMPOSE_CSS: &str = r#"
body{background:var(--panel)}
form{display:flex;align-items:center;gap:10px;max-width:860px;margin:0 auto;padding:16px 20px}
input[type=text]{flex:1;font:inherit;padding:10px 14px;border:1px solid var(--line);border-radius:12px;background:var(--bg);outline:none}
input[type=text]:focus{border-color:var(--accent);background:#fff;box-shadow:0 0 0 3px var(--accent-soft)}
label{font-size:13px;color:var(--muted);display:flex;align-items:center;gap:4px;white-space:nowrap}
button{font:inherit;font-weight:550;padding:9px 16px;border-radius:10px;border:1px solid var(--accent);background:var(--accent);color:#fff;cursor:pointer}
button.ghost{background:transparent;color:var(--muted);border-color:var(--line)}
button.ghost:hover{color:var(--bad);border-color:var(--bad)}
"#;

/// The composer.  Submitting it reloads only its own frame, which clears the
/// input and leaves the transcript streaming.
pub fn compose_page(session: &str) -> String {
    let body = format!(
        "<form method=post action=\"/say\">\
         <input type=hidden name=session value=\"{}\">\
         <input type=text name=text placeholder=\"Message the agent\" autocomplete=off autofocus required>\
         <label title=\"Interrupt the model call in progress\"><input type=checkbox name=urgent>urgent</label>\
         <button type=submit>Send</button>\
         <button type=submit class=ghost formaction=\"/cancel\" formnovalidate>Stop</button>\
         </form>",
        esc(session)
    );
    page("composer", COMPOSE_CSS, &body)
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
#state{padding:2px 10px;border-radius:999px;background:var(--line);color:var(--muted);font-weight:550}
#state::after{content:"connecting"}
"#;

pub fn status_head(session: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=utf-8><style>{BASE_CSS}{STATUS_CSS}</style></head><body>{}\
         <span class=sess>{}</span><span id=model></span><span id=state></span>\n",
        padding(),
        esc(session)
    )
}

pub fn status_update(model: &str, state: Option<SessionState>) -> String {
    let (label, bg, fg) = match state {
        Some(SessionState::Working) => ("working", "var(--accent-soft)", "var(--accent)"),
        Some(SessionState::Idle) => ("idle", "#e6f4ea", "var(--ok)"),
        None => ("no session", "#fdecea", "var(--bad)"),
    };
    format!(
        "<style>#model::after{{content:{}}}#state{{background:{bg};color:{fg}}}#state::after{{content:{}}}</style>\n",
        css_str(model),
        css_str(label)
    )
}

const STREAM_CSS: &str = r#"
body{background:var(--bg)}
.scroll{height:100vh;overflow:auto;display:flex;flex-direction:column-reverse}
.log,#typing{width:100%;max-width:860px;margin:0 auto;padding:0 20px}
.log{padding-top:20px}
.msg{display:flex;margin:10px 0}
.msg .bubble{max-width:78%;padding:10px 14px;border-radius:16px;white-space:pre-wrap;overflow-wrap:anywhere;box-shadow:0 1px 1px rgba(0,0,0,.04)}
.msg.user{justify-content:flex-end}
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
.tool .args{color:var(--muted);overflow:hidden;text-overflow:ellipsis}
.tool .st{margin-left:auto;font-size:11px;color:var(--warn)}
.tool pre{margin:0;padding:8px 10px;border-top:1px solid var(--line);white-space:pre-wrap;overflow-wrap:anywhere;max-height:320px;overflow:auto;background:#fafafa;border-radius:0 0 10px 10px}
.tool.ret{margin-left:18px}
.tool.ret.ok .name{color:var(--ok)}
.tool.ret.fail{border-color:#f3c4c4}
.tool.ret.fail .name{color:var(--bad)}
.meta{margin:8px 0;font-size:12px;color:var(--muted)}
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

fn bubble(class: &str, from: Option<&str>, text: &str) -> String {
    let from = from
        .map(|f| format!("<span class=from>{}</span>", esc(f)))
        .unwrap_or_default();
    format!(
        "<div class=\"msg {class}\"><div class=bubble>{from}{}</div></div>\n",
        esc(text)
    )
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
    /// An assistant bubble is open and taking `text.delta` spans.
    open: bool,
    /// The streamed bubble the next assistant message repeats (rule 14), by
    /// number, with the text it got.
    streamed: Option<(u32, String)>,
    bubbles: u32,
}

impl Transcript {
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
            if so_far.trim() == text.trim() {
                return out;
            }
            // Deltas from before this page attached are gone, so the finished
            // message replaces the partial bubble.
            let _ = write!(out, "<style>#d{n}{{display:none}}</style>");
        }
        let body = self.fragment(&e.kind);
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

    fn fragment(&mut self, kind: &EventKind) -> String {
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
                typing(true)
            }
            EventKind::TurnEnded {
                reason,
                ms,
                steps,
                tokens_in,
                tokens_out,
                cached,
            } => {
                self.streamed = None;
                let cache = if *cached > 0 {
                    format!(" ({} cached)", tokens(*cached))
                } else {
                    String::new()
                };
                format!(
                    "{}<div class=turn>{} · {} step{} · {} · {} in{cache} / {} out</div>\n",
                    typing(false),
                    esc(reason),
                    steps,
                    if *steps == 1 { "" } else { "s" },
                    duration(*ms),
                    tokens(*tokens_in),
                    tokens(*tokens_out)
                )
            }
            EventKind::Message { role, text, from } => {
                let class = if role == "user" { "user" } else { "assistant" };
                bubble(class, from.as_deref(), text)
            }
            EventKind::Ask { text } => bubble("ask", Some("question"), text),
            EventKind::InboxReceived { from, text, urgent } => {
                let label = if *urgent {
                    format!("{from} · urgent")
                } else {
                    from.clone()
                };
                bubble("user", Some(&label), text)
            }
            EventKind::ToolCalled {
                call_id,
                tool,
                version,
                args,
                ..
            } => format!(
                "<details class=tool id=\"{}\"><summary><span class=name>{}@{version}</span>\
                 <span class=args>{}</span><span class=st>running</span></summary><pre>{}</pre></details>\n",
                dom_id(call_id),
                esc(tool),
                esc(args),
                esc(args)
            ),
            EventKind::ToolReturned {
                call_id,
                tool,
                ok,
                ms,
                preview,
                bytes: n,
                ..
            } => format!(
                "<style>#{} .st{{display:none}}</style><details class=\"tool ret {}\"><summary>\
                 <span class=name>{} {}</span><span class=args>{} · {}</span></summary><pre>{}</pre></details>\n",
                dom_id(call_id),
                if *ok { "ok" } else { "fail" },
                if *ok { "\u{21b3}" } else { "\u{2717}" },
                esc(tool),
                duration(*ms),
                bytes(*n),
                esc(preview)
            ),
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
            EventKind::Error { message } => error_fragment(message),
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
        }));
        assert!(call.contains("id=\"t-call_1\""));
        assert!(ret.contains("#t-call_1 .st{display:none}"));
        assert!(ret.contains("5.0 KB"));
    }
}
