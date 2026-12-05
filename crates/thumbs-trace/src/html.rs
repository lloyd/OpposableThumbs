//! Traces as self-contained HTML pages: inline CSS and SVG, no script
//! (rule 1), so a page opens anywhere and a client can serve it as is.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use thumbs_proto::{Event, EventKind, Seq};

use crate::analyze::{Stats, calls, describe, pct, ratio, stats};
use crate::read::{SessionSummary, Trace, blob, clip, load, load_all, summarize};
use crate::time::{human_ms, parse_ms};

macro_rules! w {
    ($dst:expr, $($arg:tt)*) => { let _ = write!($dst, $($arg)*); };
}

const MODEL: &str = "#2a78d6";
const CACHED: &str = "#86b6ef";
const CRIT: &str = "#d03b3b";
const GRID: &str = "#e1e0d9";
const AXIS: &str = "#c3c2b7";
const JOB: &str = "#b5b3ab";
const BAND: &str = "#f3f2ee";
/// Tool identity hues: the validated categorical order after the blue that
/// model calls own, so a tool keeps one color across every chart on a page.
const TOOL_HUES: [&str; 6] = [
    "#eb6834", "#1baf7a", "#eda100", "#e87ba4", "#008300", "#6250d6",
];
const OTHER: &str = "#b5b3ab";

/// Rows past this many make the timeline too tall to read; the rest are
/// counted in a note instead.
const MAX_ROWS: usize = 400;
/// The largest payload a page inlines per field.
const MAX_PAYLOAD: usize = 4000;

pub fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

/// 1,234,567
pub fn int(n: u64) -> String {
    let s = n.to_string();
    let mut o = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            o.push(',');
        }
        o.push(c);
    }
    o
}

/// 980, 12.9K, 4.2M
pub fn compact(n: u64) -> String {
    match n {
        0..=9_999 => int(n),
        10_000..=999_999 => format!("{:.1}K", n as f64 / 1e3).replace(".0K", "K"),
        _ => format!("{:.1}M", n as f64 / 1e6).replace(".0M", "M"),
    }
}

/// A clean step so `max` spans about `ticks` intervals: 1, 2 or 5 times a power of ten.
fn nice_step(max: f64, ticks: f64) -> f64 {
    let raw = (max / ticks).max(1e-9);
    let mag = 10f64.powf(raw.log10().floor());
    let norm = raw / mag;
    mag * if norm <= 1.0 {
        1.0
    } else if norm <= 2.0 {
        2.0
    } else if norm <= 5.0 {
        5.0
    } else {
        10.0
    }
}

fn axis_time(ms: f64) -> String {
    if ms >= 60_000.0 {
        let s = (ms / 1000.0).round() as u64;
        if s.is_multiple_of(60) {
            format!("{}m", s / 60)
        } else {
            format!("{}m{:02}s", s / 60, s % 60)
        }
    } else if ms >= 1000.0 || ms == 0.0 {
        let s = ms / 1000.0;
        if s.fract() == 0.0 {
            format!("{s:.0}s")
        } else {
            format!("{s:.1}s")
        }
    } else {
        format!("{ms:.0}ms")
    }
}

const CSS: &str = r#"
:root{--page:#f9f9f7;--surface:#fcfcfb;--ink:#0b0b0b;--ink2:#52514e;--muted:#898781;--grid:#e1e0d9;--axis:#c3c2b7;--border:rgba(11,11,11,.10);--accent:#2a78d6;--crit:#d03b3b;--good:#006300;--wash:#f1f0ec;--mono:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace}
*{box-sizing:border-box}
body{margin:0;background:var(--page);color:var(--ink);font:14px/1.5 system-ui,-apple-system,"Segoe UI",sans-serif;-webkit-font-smoothing:antialiased}
main{max-width:1180px;margin:0 auto;padding:40px 32px 72px}
a{color:var(--accent);text-decoration:none}a:hover{text-decoration:underline}
.eyebrow{font-size:11px;letter-spacing:.09em;text-transform:uppercase;color:var(--muted);font-weight:600}
h1{font-size:28px;line-height:1.2;font-weight:600;margin:6px 0 8px;letter-spacing:-.01em}
.lede{font-size:16px;color:var(--ink2);max-width:82ch;margin:0 0 12px}
.meta{color:var(--muted);font-size:12.5px;display:flex;flex-wrap:wrap;gap:6px 16px}
.meta b{color:var(--ink2);font-weight:500}
code,.mono{font-family:var(--mono);font-size:12px}
.kpis{display:grid;grid-template-columns:repeat(auto-fit,minmax(128px,1fr));gap:12px;margin:28px 0 24px}
.kpi{background:var(--surface);border:1px solid var(--border);border-radius:10px;padding:14px 16px}
.kpi .label{font-size:12px;color:var(--ink2)}
.kpi .value{font-size:26px;font-weight:600;line-height:1.25;margin-top:2px}
.kpi .sub{font-size:12px;color:var(--muted);margin-top:2px}
.meter{height:4px;border-radius:2px;background:#cde2fb;margin-top:8px;overflow:hidden}
.meter>span{display:block;height:100%;border-radius:2px;background:var(--accent)}
.card{background:var(--surface);border:1px solid var(--border);border-radius:12px;padding:20px 22px 18px;margin:0 0 20px}
.card>h2{font-size:15px;font-weight:600;margin:0}
.card>.sub{color:var(--ink2);font-size:12.5px;margin:2px 0 14px}
.cols{display:grid;grid-template-columns:3fr 2fr;gap:20px}
.cols>.card{margin:0 0 20px;min-width:0}
.legend{display:flex;flex-wrap:wrap;gap:6px 16px;font-size:12px;color:var(--ink2);margin:0 0 10px}
.key{display:inline-block;width:10px;height:10px;border-radius:2px;margin-right:6px;vertical-align:-1px}
.key.x{background:none;color:var(--crit);width:auto;height:auto;font-weight:700;margin-right:4px;vertical-align:0}
.legend .n{color:var(--muted);margin-left:3px}
svg{display:block;width:100%;height:auto;overflow:visible}
svg text{font-family:system-ui,-apple-system,"Segoe UI",sans-serif;font-size:11px;fill:#898781}
svg text.lbl{fill:#52514e}
svg .tick{font-variant-numeric:tabular-nums}
svg .row:hover .hit{fill:#f1f0ec}
svg .mark:hover rect,svg .mark:hover path{opacity:.82}
.note{font-size:12px;color:var(--muted);margin-top:8px}
.turn{border-top:1px solid var(--grid);padding:6px 0 4px}
.turn:first-of-type{border-top:0}
.turn>summary{cursor:pointer;list-style:none;padding:8px 0;display:flex;gap:12px;align-items:baseline}
.turn>summary::-webkit-details-marker,details>summary::-webkit-details-marker{display:none}
.turn>summary .t{font-weight:600}
.turn>summary .s{color:var(--muted);font-size:12.5px;font-variant-numeric:tabular-nums}
.turn>summary::before,.call>summary::before,.node>summary::before{content:"";width:0;height:0;border-left:5px solid var(--muted);border-top:4px solid transparent;border-bottom:4px solid transparent;display:inline-block;transition:transform .12s;flex:none;align-self:center}
.turn[open]>summary::before,.call[open]>summary::before,.node[open]>summary::before{transform:rotate(90deg)}
.msg{margin:8px 0 10px;padding:10px 14px;border-radius:10px;max-width:86ch;white-space:pre-wrap;word-wrap:break-word}
.msg.user{background:#eef4fc;border:1px solid #d5e4f7}
.msg.agent{background:var(--wash);border:1px solid var(--border)}
.msg.assistant{background:#fff;border:1px solid var(--border)}
.who{font-size:11px;color:var(--muted);text-transform:uppercase;letter-spacing:.07em;margin-bottom:3px;font-weight:600}
.who .urgent{color:var(--crit)}
.step{font-size:12px;color:var(--muted);margin:3px 0 3px 2px;font-variant-numeric:tabular-nums}
.step b{font-weight:500;color:var(--ink2)}
.call{border:1px solid var(--border);border-radius:8px;margin:5px 0;background:#fff}
.call>summary{cursor:pointer;list-style:none;padding:6px 10px;display:flex;gap:10px;align-items:center;font-size:13px;min-width:0}
.call .name{font-weight:600;flex:none}
.call .args{font-family:var(--mono);font-size:12px;color:var(--ink2);overflow:hidden;text-overflow:ellipsis;white-space:nowrap;flex:1;min-width:0}
.call .ms{color:var(--muted);font-size:12px;flex:none;font-variant-numeric:tabular-nums}
.call .body{padding:0 12px 10px}
.call h4{font-size:11px;text-transform:uppercase;letter-spacing:.07em;color:var(--muted);margin:8px 0 4px;font-weight:600}
.ok{color:var(--good);flex:none}.fail{color:var(--crit);font-weight:600;flex:none}
.sw{width:8px;height:8px;border-radius:2px;flex:none;display:inline-block}
pre{font:12px/1.45 var(--mono);background:var(--page);border:1px solid var(--border);border-radius:6px;padding:8px 10px;margin:0;overflow:auto;max-height:340px;white-space:pre-wrap;word-break:break-word}
.box{font-size:13px;margin:8px 0;padding:8px 12px;border-left:3px solid var(--axis);background:var(--wash);border-radius:0 8px 8px 0;max-width:86ch}
.box.err{border-color:var(--crit)}.box.err .who{color:var(--crit)}
.box.ask{border-color:var(--accent);background:#eef4fc}
.box.search .q{font-weight:500}
.tree{font-size:12.5px}
.tree details{margin-left:14px;border-left:1px solid var(--grid);padding-left:8px}
.tree>details{margin-left:0;border-left:0;padding-left:0}
.node>summary{cursor:pointer;list-style:none;padding:2px 0;display:flex;gap:8px;align-items:center;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
.leaf{display:flex;gap:8px;align-items:center;padding:2px 0 2px 21px;margin-left:14px;white-space:nowrap;overflow:hidden;border-left:1px solid var(--grid)}
.tree>.leaf{margin-left:0;border-left:0;padding-left:13px}
.seq{font-family:var(--mono);font-size:11.5px;color:var(--muted);font-variant-numeric:tabular-nums}
.kind{font-family:var(--mono);font-size:11.5px;color:var(--ink2)}
table{width:100%;border-collapse:collapse;font-size:13px}
th{text-align:left;font-weight:500;color:var(--muted);font-size:12px;padding:6px 10px;border-bottom:1px solid var(--axis)}
td{padding:7px 10px;border-bottom:1px solid var(--grid);vertical-align:top}
td.num,th.num{text-align:right;font-variant-numeric:tabular-nums}
tr:hover td{background:var(--wash)}
table.tools{margin-top:14px;font-size:12.5px}table.tools td{padding:5px 8px}table.tools th{padding:5px 8px}
td .mini{display:inline-block;width:48px;height:4px;border-radius:2px;background:#cde2fb;vertical-align:middle;margin-left:6px;overflow:hidden}
td .mini>span{display:block;height:100%;background:var(--accent)}
.title{color:var(--ink2);max-width:46ch}
.chips{display:flex;flex-direction:column;gap:6px;font-size:13px}
.chip{display:flex;gap:10px;align-items:center}
.chip .c{color:var(--muted);font-variant-numeric:tabular-nums;width:3.5em;text-align:right;flex:none}
.chip .arrow{color:var(--axis)}
footer{color:var(--muted);font-size:12px;margin-top:28px}
@media (max-width:860px){.cols{grid-template-columns:1fr}}
"#;

fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{}</title><style>{CSS}</style></head><body><main>{body}<footer>Drawn by opposablethumbs from the session trace. No script on this page.</footer></main></body></html>\n",
        esc(title)
    )
}

fn kpi(label: &str, value: &str, sub: &str, meter: Option<f64>) -> String {
    let mut o = format!(
        "<div class=\"kpi\"><div class=\"label\">{}</div><div class=\"value\">{}</div>",
        esc(label),
        esc(value)
    );
    if !sub.is_empty() {
        w!(o, "<div class=\"sub\">{}</div>", esc(sub));
    }
    if let Some(r) = meter {
        w!(
            o,
            "<div class=\"meter\"><span style=\"width:{:.1}%\"></span></div>",
            (r * 100.0).clamp(0.0, 100.0)
        );
    }
    o.push_str("</div>");
    o
}

fn card(title: &str, sub: &str, inner: &str) -> String {
    format!(
        "<section class=\"card\"><h2>{}</h2><div class=\"sub\">{}</div>{inner}</section>",
        esc(title),
        esc(sub)
    )
}

/// Assigns each tool a hue in order of first use, so the same tool wears
/// the same color in the timeline, the ribbon and the conversation.
struct Palette(HashMap<String, &'static str>);

impl Palette {
    fn new<'a>(tools: impl Iterator<Item = &'a str>) -> Self {
        let mut m = HashMap::new();
        for t in tools {
            let n = m.len();
            m.entry(t.to_string())
                .or_insert(*TOOL_HUES.get(n).unwrap_or(&OTHER));
        }
        Palette(m)
    }
    fn of(&self, tool: &str) -> &'static str {
        self.0.get(tool).copied().unwrap_or(OTHER)
    }
}

pub fn render_session_html(dir: &Path, session: &str) -> anyhow::Result<String> {
    render_session_html_with(dir, session, &|s| format!("{s}.html"))
}

/// Like [`render_session_html`], with `link` turning a session id into the
/// href of its page, for servers that route pages differently.
pub fn render_session_html_with(
    dir: &Path,
    session: &str,
    link: &dyn Fn(&str) -> String,
) -> anyhow::Result<String> {
    let t = load(dir, session)?;
    let sum = summarize(&t);
    let cs = calls(&t);
    let pal = Palette::new(cs.iter().map(|c| c.tool.as_str()));
    let st = stats(std::slice::from_ref(&t));

    let mut b = String::new();
    header(&mut b, &t, &sum, link);
    let failed = cs.iter().filter(|c| c.ok == Some(false)).count();
    let model_ms: u64 = st.model_ms;
    b.push_str("<div class=\"kpis\">");
    b.push_str(&kpi(
        "Turns",
        &int(sum.turns),
        &format!("{} events", int(sum.events as u64)),
        None,
    ));
    b.push_str(&kpi(
        "Model calls",
        &int(sum.model_calls),
        &format!("{} in the model", human_ms(model_ms)),
        None,
    ));
    b.push_str(&kpi(
        "Tool calls",
        &int(sum.tool_calls),
        &if failed > 0 {
            format!("{failed} failed")
        } else {
            "none failed".into()
        },
        None,
    ));
    b.push_str(&kpi(
        "Tokens in",
        &compact(sum.tokens_in),
        &format!("{} out", compact(sum.tokens_out)),
        None,
    ));
    b.push_str(&kpi(
        "Prompt cache hit",
        &pct(st.cache_hit_rate),
        &format!(
            "{} of {} cached",
            compact(sum.cached),
            compact(sum.tokens_in)
        ),
        Some(st.cache_hit_rate),
    ));
    b.push_str(&kpi(
        "Wall time",
        &human_ms(sum.wall_ms),
        &sum.started
            .get(11..19)
            .map(|s| format!("from {s} UTC"))
            .unwrap_or_default(),
        None,
    ));
    b.push_str("</div>");

    b.push_str(&timeline(&t, &pal));
    b.push_str("<div class=\"cols\">");
    b.push_str(&token_bars(&t));
    b.push_str(&ribbon(&t, &pal, &st));
    b.push_str("</div>");
    b.push_str(&conversation(dir, &t, &pal, link));
    b.push_str(&causal_tree(&t));
    Ok(page(&format!("{session} · trace"), &b))
}

fn header(b: &mut String, t: &Trace, sum: &SessionSummary, link: &dyn Fn(&str) -> String) {
    w!(
        b,
        "<div class=\"eyebrow\">opposablethumbs · session trace</div><h1>{}</h1>",
        esc(&t.session)
    );
    if !sum.title.is_empty() {
        let first = t.events.iter().find_map(|e| match &e.kind {
            EventKind::InboxReceived { text, .. } => Some(text.clone()),
            EventKind::Message { role, text, .. } if role == "user" => Some(text.clone()),
            _ => None,
        });
        w!(
            b,
            "<p class=\"lede\">{}</p>",
            esc(&clip(&first.unwrap_or_default(), 400))
        );
    }
    b.push_str("<div class=\"meta\">");
    if !sum.model.is_empty() {
        w!(b, "<span>model <b>{}</b></span>", esc(&sum.model));
    }
    if !sum.cwd.is_empty() {
        w!(
            b,
            "<span>cwd <b class=\"mono\">{}</b></span>",
            esc(&sum.cwd)
        );
    }
    if !sum.started.is_empty() {
        w!(
            b,
            "<span>started <b>{}</b></span>",
            esc(&sum.started.replace('T', " ").replace('Z', " UTC"))
        );
    }
    if let Some(EventKind::SessionOpened {
        prompt_hash,
        tools_hash,
        ..
    }) = t
        .events
        .iter()
        .map(|e| &e.kind)
        .find(|k| matches!(k, EventKind::SessionOpened { .. }))
    {
        w!(
            b,
            "<span>prompt <b class=\"mono\">{}</b></span>",
            esc(prompt_hash.get(..12).unwrap_or(prompt_hash))
        );
        w!(
            b,
            "<span>tools <b class=\"mono\">{}</b></span>",
            esc(tools_hash.get(..12).unwrap_or(tools_hash))
        );
    }
    if let Some(p) = &sum.parent {
        w!(
            b,
            "<span>parent <a href=\"{}\">{}</a></span>",
            esc(&link(p)),
            esc(p)
        );
    }
    for e in &t.events {
        if let EventKind::AgentSpawned { name, session } = &e.kind {
            w!(
                b,
                "<span>subagent <a href=\"{}\">{}</a></span>",
                esc(&link(session)),
                esc(name)
            );
        }
    }
    if t.skipped > 0 {
        w!(b, "<span>{} unreadable lines skipped</span>", t.skipped);
    }
    b.push_str("</div>");
}

struct Span {
    label: String,
    start: f64,
    end: f64,
    color: &'static str,
    title: String,
    failed: bool,
    thin: bool,
}

fn at(t0: i64, e: &Event) -> Option<f64> {
    Some((parse_ms(&e.at)? - t0) as f64)
}

fn spans(t: &Trace, pal: &Palette) -> Vec<Span> {
    let Some(t0) = t.first_ms() else {
        return Vec::new();
    };
    let end_all = t.last_ms().map(|l| (l - t0) as f64).unwrap_or(0.0);
    let mut out = Vec::new();
    let mut returned: HashMap<&str, &Event> = HashMap::new();
    let mut finished: HashMap<&str, &Event> = HashMap::new();
    for e in &t.events {
        match &e.kind {
            EventKind::ToolReturned { call_id, .. } => {
                returned.insert(call_id, e);
            }
            EventKind::JobFinished { job, .. } => {
                finished.insert(job, e);
            }
            _ => {}
        }
    }
    let mut model_n = 0;
    for e in &t.events {
        let Some(x) = at(t0, e) else { continue };
        match &e.kind {
            EventKind::ModelCalled {
                tokens_in,
                tokens_out,
                cached,
                ms,
                finish,
                ..
            } => {
                model_n += 1;
                out.push(Span {
                    label: format!("model {model_n}"),
                    start: (x - *ms as f64).max(0.0),
                    end: x,
                    color: MODEL,
                    title: format!(
                        "#{} model call {model_n}: {}, {} in ({} cached), {} out, finish {finish}",
                        e.seq,
                        human_ms(*ms),
                        int(*tokens_in),
                        int(*cached),
                        int(*tokens_out)
                    ),
                    failed: false,
                    thin: false,
                });
            }
            EventKind::ToolCalled {
                call_id,
                tool,
                args,
                ..
            } => {
                let r = returned.get(call_id.as_str());
                let (end, ok, ms) = match r.map(|r| (r, &r.kind)) {
                    Some((r, EventKind::ToolReturned { ok, ms, .. })) => {
                        (at(t0, r).unwrap_or(x + *ms as f64), Some(*ok), *ms)
                    }
                    _ => (end_all, None, 0),
                };
                let status = match ok {
                    Some(true) => format!("ok in {}", human_ms(ms)),
                    Some(false) => format!("FAILED after {}", human_ms(ms)),
                    None => "still running".into(),
                };
                out.push(Span {
                    label: tool.clone(),
                    start: x,
                    end,
                    color: pal.of(tool),
                    title: format!("#{} {tool} {}: {status}", e.seq, clip(args, 120)),
                    failed: ok == Some(false),
                    thin: false,
                });
            }
            EventKind::JobStarted { job, tool } => {
                let f = finished.get(job.as_str());
                let end = f.and_then(|f| at(t0, f)).unwrap_or(end_all);
                out.push(Span {
                    label: format!("job {job}"),
                    start: x,
                    end,
                    color: JOB,
                    title: format!(
                        "#{} background job {job} for {tool}: {}",
                        e.seq,
                        human_ms((end - x) as u64)
                    ),
                    failed: matches!(
                        f.map(|f| &f.kind),
                        Some(EventKind::JobFinished { ok: false, .. })
                    ),
                    thin: true,
                });
            }
            _ => {}
        }
    }
    out
}

fn timeline(t: &Trace, pal: &Palette) -> String {
    let all = spans(t, pal);
    if all.is_empty() {
        return card("Timeline", "No model or tool calls yet.", "");
    }
    let Some(t0) = t.first_ms() else {
        return String::new();
    };
    let shown = &all[..all.len().min(MAX_ROWS)];
    let total = all
        .iter()
        .map(|s| s.end)
        .fold(
            t.last_ms().map(|l| (l - t0) as f64).unwrap_or(0.0),
            f64::max,
        )
        .max(1.0);

    let (wd, left, right, top, row, bottom) = (1100.0, 150.0, 20.0, 34.0, 18.0, 28.0);
    let plot = wd - left - right;
    let h = top + row * shown.len() as f64 + bottom;
    let x = |ms: f64| left + ms / total * plot;
    let mut s = format!(
        "<svg viewBox=\"0 0 {wd} {h}\" role=\"img\" aria-label=\"Timeline of model and tool calls\">"
    );

    // Turn bands first so every mark sits on top of them.
    let mut turn_n = 0;
    for e in &t.events {
        if let EventKind::TurnStarted {} = e.kind {
            turn_n += 1;
            let Some(a) = at(t0, e) else { continue };
            let end = t
                .events
                .iter()
                .filter(|n| n.seq > e.seq)
                .find(|n| matches!(n.kind, EventKind::TurnEnded { .. }) && n.parent == Some(e.seq))
                .and_then(|n| at(t0, n))
                .unwrap_or(total);
            let fill = if turn_n % 2 == 1 { BAND } else { "#f7f6f2" };
            w!(
                s,
                "<rect x=\"{:.1}\" y=\"{}\" width=\"{:.1}\" height=\"{:.1}\" fill=\"{fill}\" rx=\"3\"/>",
                x(a),
                top - 6.0,
                (x(end) - x(a)).max(1.0),
                h - top - bottom + 6.0
            );
            w!(
                s,
                "<text x=\"{:.1}\" y=\"{}\" class=\"lbl\">turn {turn_n}</text>",
                x(a) + 4.0,
                top - 10.0
            );
        }
    }

    let step = nice_step(total, 8.0);
    let mut v = 0.0;
    while v <= total + 1e-6 {
        let gx = x(v);
        w!(
            s,
            "<line x1=\"{gx:.1}\" x2=\"{gx:.1}\" y1=\"{}\" y2=\"{}\" stroke=\"{GRID}\" stroke-width=\"1\"/>",
            top - 6.0,
            h - bottom
        );
        w!(
            s,
            "<text x=\"{gx:.1}\" y=\"{}\" text-anchor=\"middle\" class=\"tick\">{}</text>",
            h - bottom + 16.0,
            axis_time(v)
        );
        v += step;
    }
    w!(
        s,
        "<line x1=\"{left}\" x2=\"{}\" y1=\"{}\" y2=\"{}\" stroke=\"{AXIS}\" stroke-width=\"1\"/>",
        wd - right,
        h - bottom,
        h - bottom
    );

    for e in &t.events {
        let Some(a) = at(t0, e) else { continue };
        let (glyph, color, what) = match &e.kind {
            EventKind::InboxReceived { from, text, urgent } => (
                if *urgent { "◆" } else { "◇" },
                "#52514e",
                format!(
                    "{}from {from}: {}",
                    if *urgent { "urgent " } else { "" },
                    clip(text, 140)
                ),
            ),
            EventKind::Ask { text } => ("?", MODEL, format!("asks: {}", clip(text, 140))),
            EventKind::Error { message } => ("✕", CRIT, format!("error: {}", clip(message, 140))),
            _ => continue,
        };
        w!(
            s,
            "<g class=\"mark\"><title>#{} {}</title><text x=\"{:.1}\" y=\"{}\" text-anchor=\"middle\" style=\"fill:{color};font-size:12px;font-weight:700\">{glyph}</text></g>",
            e.seq,
            esc(&what),
            x(a),
            top - 22.0
        );
    }

    for (i, sp) in shown.iter().enumerate() {
        let y = top + row * i as f64;
        let bx = x(sp.start);
        let bw = (x(sp.end) - bx).max(2.0);
        let (bh, by) = if sp.thin {
            (4.0, y + 7.0)
        } else {
            (10.0, y + 4.0)
        };
        w!(s, "<g class=\"row mark\"><title>{}</title>", esc(&sp.title));
        w!(
            s,
            "<rect class=\"hit\" x=\"0\" y=\"{y}\" width=\"{wd}\" height=\"{row}\" fill=\"transparent\" rx=\"3\"/>"
        );
        w!(
            s,
            "<text x=\"{}\" y=\"{}\" text-anchor=\"end\" class=\"lbl\">{}</text>",
            left - 10.0,
            y + 12.5,
            esc(&clip(&sp.label, 22))
        );
        w!(
            s,
            "<rect x=\"{bx:.1}\" y=\"{by}\" width=\"{bw:.1}\" height=\"{bh}\" rx=\"2\" fill=\"{}\"/>",
            sp.color
        );
        if sp.failed {
            w!(
                s,
                "<text x=\"{:.1}\" y=\"{}\" style=\"fill:{CRIT};font-weight:700\">✕ failed</text>",
                bx + bw + 5.0,
                y + 12.5
            );
        }
        s.push_str("</g>");
    }
    s.push_str("</svg>");

    let mut legend = String::from("<div class=\"legend\">");
    w!(
        legend,
        "<span><i class=\"key\" style=\"background:{MODEL}\"></i>model call</span>"
    );
    let mut seen = HashSet::new();
    for sp in &all {
        if sp.color != MODEL && sp.color != JOB && seen.insert(sp.label.clone()) {
            w!(
                legend,
                "<span><i class=\"key\" style=\"background:{}\"></i>{}</span>",
                sp.color,
                esc(&sp.label)
            );
        }
    }
    if all.iter().any(|s| s.thin) {
        w!(
            legend,
            "<span><i class=\"key\" style=\"background:{JOB};height:4px\"></i>background job</span>"
        );
    }
    legend.push_str("<span>◇ inbox</span><span>◆ urgent</span>");
    if t.events
        .iter()
        .any(|e| matches!(e.kind, EventKind::Error { .. }))
        || all.iter().any(|s| s.failed)
    {
        w!(legend, "<span><i class=\"key x\">✕</i>failure</span>");
    }
    legend.push_str("</div>");
    let note = if all.len() > shown.len() {
        format!(
            "<div class=\"note\">{} more calls not drawn.</div>",
            all.len() - shown.len()
        )
    } else {
        String::new()
    };
    card(
        "Timeline",
        &format!(
            "Every model and tool call on one clock, {} end to end. Hover a row for details.",
            human_ms(total as u64)
        ),
        &format!("{legend}{s}{note}"),
    )
}

fn token_bars(t: &Trace) -> String {
    let steps: Vec<(Seq, u64, u64, u64, u64)> = t
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ModelCalled {
                tokens_in,
                tokens_out,
                cached,
                ms,
                ..
            } => Some((
                e.seq,
                *tokens_in,
                (*cached).min(*tokens_in),
                *tokens_out,
                *ms,
            )),
            _ => None,
        })
        .collect();
    if steps.is_empty() {
        return card("Prompt tokens per model call", "No model calls yet.", "");
    }
    let max = steps.iter().map(|s| s.1).max().unwrap_or(1).max(1) as f64;
    let tick = nice_step(max, 4.0);
    let ymax = (max / tick).ceil() * tick;
    let (wd, left, right, top, bottom, h) = (640.0, 46.0, 8.0, 8.0, 24.0, 230.0);
    let plot_h = h - top - bottom;
    let slot = (wd - left - right) / steps.len() as f64;
    let bw = (slot * 0.62).clamp(2.0, 24.0);
    let y = |v: f64| top + plot_h - v / ymax * plot_h;
    let mut s = format!(
        "<svg viewBox=\"0 0 {wd} {h}\" role=\"img\" aria-label=\"Prompt tokens per model call, cached and fresh\">"
    );
    let mut v = 0.0;
    while v <= ymax + 1e-6 {
        let gy = y(v);
        let stroke = if v == 0.0 { AXIS } else { GRID };
        w!(
            s,
            "<line x1=\"{left}\" x2=\"{}\" y1=\"{gy:.1}\" y2=\"{gy:.1}\" stroke=\"{stroke}\" stroke-width=\"1\"/>",
            wd - right
        );
        w!(
            s,
            "<text x=\"{}\" y=\"{:.1}\" text-anchor=\"end\" class=\"tick\">{}</text>",
            left - 8.0,
            gy + 4.0,
            compact(v as u64)
        );
        v += tick;
    }
    let every = (steps.len() as f64 / 10.0).ceil().max(1.0) as usize;
    for (i, &(seq, tin, cached, tout, ms)) in steps.iter().enumerate() {
        let cx = left + slot * (i as f64 + 0.5);
        let bx = cx - bw / 2.0;
        let fresh = tin - cached;
        w!(
            s,
            "<g class=\"mark\"><title>#{seq} model call {}: {} prompt tokens, {} cached and {} fresh ({}), {} out, {}</title>",
            i + 1,
            int(tin),
            int(cached),
            int(fresh),
            pct(ratio(cached, tin)),
            int(tout),
            human_ms(ms)
        );
        w!(
            s,
            "<rect x=\"{bx:.1}\" y=\"{top}\" width=\"{bw:.1}\" height=\"{plot_h}\" fill=\"transparent\"/>"
        );
        let base = y(0.0);
        let yc = y(cached as f64);
        let yt = y(tin as f64);
        let gap = if cached > 0 && fresh > 0 { 2.0 } else { 0.0 };
        if cached > 0 {
            let top_y = if fresh > 0 { yc } else { yt };
            s.push_str(&column(bx, top_y, bw, base - top_y, CACHED, fresh == 0));
        }
        if fresh > 0 {
            let bottom_y = if cached > 0 { yc - gap } else { base };
            s.push_str(&column(bx, yt, bw, (bottom_y - yt).max(0.5), MODEL, true));
        }
        s.push_str("</g>");
        if i % every == 0 || i + 1 == steps.len() {
            w!(
                s,
                "<text x=\"{cx:.1}\" y=\"{}\" text-anchor=\"middle\" class=\"tick\">{}</text>",
                h - 8.0,
                i + 1
            );
        }
    }
    s.push_str("</svg>");
    let total_in: u64 = steps.iter().map(|s| s.1).sum();
    let total_c: u64 = steps.iter().map(|s| s.2).sum();
    let legend = format!(
        "<div class=\"legend\"><span><i class=\"key\" style=\"background:{CACHED}\"></i>cached <span class=\"n\">{}</span></span><span><i class=\"key\" style=\"background:{MODEL}\"></i>fresh <span class=\"n\">{}</span></span></div>",
        compact(total_c),
        compact(total_in - total_c)
    );
    card(
        "Prompt tokens per model call",
        "How much of each prompt the model read from its cache. A held prefix keeps the light part tall.",
        &format!("{legend}{s}"),
    )
}

/// A column segment with a 4px rounded top when it ends the stack and a
/// square foot on the baseline.
fn column(x: f64, y: f64, w: f64, h: f64, fill: &str, round: bool) -> String {
    let r = if round { 4f64.min(w / 2.0).min(h) } else { 0.0 };
    if r <= 0.0 {
        return format!(
            "<rect x=\"{x:.1}\" y=\"{y:.1}\" width=\"{w:.1}\" height=\"{h:.1}\" fill=\"{fill}\"/>"
        );
    }
    format!(
        "<path d=\"M{x:.1},{b:.1}V{yr:.1}Q{x:.1},{y:.1} {xr:.1},{y:.1}H{xw:.1}Q{xe:.1},{y:.1} {xe:.1},{yr:.1}V{b:.1}Z\" fill=\"{fill}\"/>",
        b = y + h,
        yr = y + r,
        xr = x + r,
        xw = x + w - r,
        xe = x + w
    )
}

fn ribbon(t: &Trace, pal: &Palette, st: &Stats) -> String {
    let cs = calls(t);
    if cs.is_empty() {
        return card("Tool sequence", "No tool calls yet.", "");
    }
    let turn_starts: Vec<Seq> = t
        .events
        .iter()
        .filter(|e| matches!(e.kind, EventKind::TurnStarted {}))
        .map(|e| e.seq)
        .collect();
    let (wd, cell, gap, lane): (f64, f64, f64, f64) = (440.0, 16.0, 3.0, 34.0);
    let per_row = ((wd + gap) / (cell + gap)).floor() as usize;
    let mut s = String::new();
    let (mut col, mut row) = (0usize, 0usize);
    let mut last_turn = None;
    let mut rows_used = 1;
    for c in &cs {
        let turn = turn_starts.partition_point(|&st| st < c.seq);
        if last_turn.is_some_and(|l| l != turn) && col > 0 {
            col += 1;
        }
        if col >= per_row {
            col = 0;
            row += 1;
        }
        if last_turn != Some(turn) {
            w!(
                s,
                "<text x=\"{:.1}\" y=\"{:.1}\" class=\"lbl\">turn {turn}</text>",
                col as f64 * (cell + gap),
                row as f64 * lane + 9.0
            );
        }
        last_turn = Some(turn);
        let x = col as f64 * (cell + gap);
        let y = row as f64 * lane + 14.0;
        let status = match c.ok {
            Some(true) => format!("ok, {}", human_ms(c.ms)),
            Some(false) => format!("FAILED after {}", human_ms(c.ms)),
            None => "running".into(),
        };
        w!(
            s,
            "<g class=\"mark\"><title>#{} {} {}: {status}</title>",
            c.seq,
            esc(&c.tool),
            esc(&clip(&c.args, 100))
        );
        w!(
            s,
            "<rect x=\"{x:.1}\" y=\"{y:.1}\" width=\"{cell}\" height=\"{cell}\" rx=\"3\" fill=\"{}\"/>",
            pal.of(&c.tool)
        );
        if c.ok == Some(false) {
            w!(
                s,
                "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"middle\" style=\"fill:{CRIT};font-size:10px;font-weight:700\">✕</text>",
                x + cell / 2.0,
                y + cell + 10.0
            );
        }
        s.push_str("</g>");
        col += 1;
        rows_used = row + 1;
    }
    let h = rows_used as f64 * lane + 4.0;
    let svg = format!(
        "<svg viewBox=\"0 0 {wd} {h}\" role=\"img\" aria-label=\"Tool calls in order\">{s}</svg>"
    );
    let mut counts: Vec<(String, usize)> = Vec::new();
    for c in &cs {
        match counts.iter_mut().find(|(n, _)| *n == c.tool) {
            Some((_, k)) => *k += 1,
            None => counts.push((c.tool.clone(), 1)),
        }
    }
    let mut legend = String::from("<div class=\"legend\">");
    for (name, n) in &counts {
        w!(
            legend,
            "<span><i class=\"key\" style=\"background:{}\"></i>{}<span class=\"n\">{n}</span></span>",
            pal.of(name),
            esc(name)
        );
    }
    legend.push_str("</div>");
    let mut table = String::from(
        "<table class=\"tools\"><thead><tr><th>Tool</th><th class=\"num\">Calls</th><th class=\"num\">Failed</th><th class=\"num\">Mean</th><th class=\"num\">Total</th></tr></thead><tbody>",
    );
    for ts in &st.tools {
        let failed = if ts.errors > 0 {
            format!("<span class=\"fail\">✕ {}</span>", ts.errors)
        } else {
            "0".into()
        };
        w!(
            table,
            "<tr><td><i class=\"sw\" style=\"background:{}\"></i> {}</td><td class=\"num\">{}</td><td class=\"num\">{failed}</td><td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
            pal.of(&ts.tool),
            esc(&ts.tool),
            ts.calls,
            human_ms(ts.mean_ms.round() as u64),
            human_ms(ts.total_ms)
        );
    }
    table.push_str("</tbody></table>");
    card(
        "Tool sequence",
        "Each call in order, one square per call, grouped by turn.",
        &format!("{legend}{svg}{table}"),
    )
}

fn payload(dir: &Path, r: &str, fallback: &str) -> String {
    let body = blob(dir, r).unwrap_or_else(|| fallback.to_string());
    let body = match serde_json::from_str::<serde_json::Value>(&body) {
        Ok(v) if v.is_object() || v.is_array() => serde_json::to_string_pretty(&v).unwrap_or(body),
        _ => body,
    };
    if body.len() <= MAX_PAYLOAD {
        return body;
    }
    let mut end = MAX_PAYLOAD;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… {} more bytes", &body[..end], body.len() - end)
}

fn conversation(dir: &Path, t: &Trace, pal: &Palette, link: &dyn Fn(&str) -> String) -> String {
    let mut returned: HashMap<&str, &Event> = HashMap::new();
    for e in &t.events {
        if let EventKind::ToolReturned { call_id, .. } = &e.kind {
            returned.insert(call_id, e);
        }
    }
    // A turn's opening message comes before its turn.started, so the turn
    // section starts at that message.
    let mut opener: HashMap<Seq, Seq> = HashMap::new();
    for e in &t.events {
        if let EventKind::TurnStarted {} = e.kind {
            let open = match e.parent.and_then(|p| t.get(p)) {
                Some(p)
                    if matches!(
                        p.kind,
                        EventKind::InboxReceived { .. } | EventKind::Message { .. }
                    ) =>
                {
                    p.seq
                }
                _ => e.seq,
            };
            opener.insert(open, e.seq);
        }
    }
    let mut o = String::new();
    let mut in_turn = false;
    let mut turn_n = 0;
    let mut model_n = 0;
    for e in &t.events {
        if let Some(&turn_seq) = opener.get(&e.seq) {
            if in_turn {
                o.push_str("</details>");
            }
            turn_n += 1;
            in_turn = true;
            let ended = t.events.iter().find_map(|n| match &n.kind {
                EventKind::TurnEnded {
                    reason,
                    ms,
                    steps,
                    tokens_in,
                    tokens_out,
                    ..
                } if n.parent == Some(turn_seq) => Some(format!(
                    "{reason} · {} · {steps} steps · {} in · {} out",
                    human_ms(*ms),
                    compact(*tokens_in),
                    compact(*tokens_out)
                )),
                _ => None,
            });
            w!(
                o,
                "<details class=\"turn\" open><summary><span class=\"t\">Turn {turn_n}</span><span class=\"s\">{}</span></summary>",
                esc(&ended.unwrap_or_else(|| "running".into()))
            );
        }
        match &e.kind {
            EventKind::InboxReceived { from, text, urgent } => {
                let class = if from == "user" { "user" } else { "agent" };
                let urgent = if *urgent {
                    " · <span class=\"urgent\">urgent</span>"
                } else {
                    ""
                };
                w!(
                    o,
                    "<div class=\"msg {class}\"><div class=\"who\">{}{urgent}</div>{}</div>",
                    esc(from),
                    esc(text)
                );
            }
            EventKind::Message { role, text, from } => {
                let class = if role == "user" { "user" } else { "assistant" };
                let who = from.clone().unwrap_or_else(|| role.clone());
                w!(
                    o,
                    "<div class=\"msg {class}\"><div class=\"who\">{}</div>{}</div>",
                    esc(&who),
                    esc(text)
                );
            }
            EventKind::ModelCalled {
                tokens_in,
                tokens_out,
                cached,
                ms,
                finish,
                ..
            } => {
                model_n += 1;
                w!(
                    o,
                    "<div class=\"step\"><b>model {model_n}</b> · {} in, {} cached · {} out · {} · {}</div>",
                    int(*tokens_in),
                    pct(ratio(*cached, *tokens_in)),
                    int(*tokens_out),
                    human_ms(*ms),
                    esc(finish)
                );
            }
            EventKind::ToolCalled {
                call_id,
                tool,
                version,
                args,
                input,
            } => {
                let r = returned.get(call_id.as_str());
                let (status, out) = match r.map(|r| &r.kind) {
                    Some(EventKind::ToolReturned {
                        ok,
                        ms,
                        preview,
                        output,
                        ..
                    }) => (
                        format!(
                            "<span class=\"ms\">{}</span><span class=\"{}\">{}</span>",
                            human_ms(*ms),
                            if *ok { "ok" } else { "fail" },
                            if *ok { "✓" } else { "✕ failed" }
                        ),
                        Some(payload(dir, output, preview)),
                    ),
                    _ => ("<span class=\"ms\">running</span>".into(), None),
                };
                w!(
                    o,
                    "<details class=\"call\"><summary><i class=\"sw\" style=\"background:{}\"></i><span class=\"name\">{}</span><span class=\"args\">{}</span>{status}</summary><div class=\"body\"><h4>input · {tool}@{version} · #{}</h4><pre>{}</pre>",
                    pal.of(tool),
                    esc(tool),
                    esc(&clip(args, 160)),
                    e.seq,
                    esc(&payload(dir, input, args))
                );
                if let Some(out) = out {
                    w!(o, "<h4>result</h4><pre>{}</pre>", esc(&out));
                }
                o.push_str("</div></details>");
            }
            EventKind::ToolSearched {
                looking_for,
                goal,
                domains,
                searcher,
                found,
            } => {
                let found = if found.is_empty() {
                    "nothing".to_string()
                } else {
                    found.join(", ")
                };
                let dom = if domains.is_empty() {
                    String::new()
                } else {
                    format!(" · domains {}", domains.join(", "))
                };
                w!(
                    o,
                    "<div class=\"box search\"><div class=\"who\">tool search · {}</div><span class=\"q\">“{}”</span>{}{} → <b>{}</b></div>",
                    esc(searcher),
                    esc(looking_for),
                    if goal.is_empty() {
                        String::new()
                    } else {
                        format!(" <span class=\"step\">for {}</span>", esc(goal))
                    },
                    esc(&dom),
                    esc(&found)
                );
            }
            EventKind::Ask { text } => {
                w!(
                    o,
                    "<div class=\"box ask\"><div class=\"who\">asks the user</div>{}</div>",
                    esc(text)
                );
            }
            EventKind::Error { message } => {
                w!(
                    o,
                    "<div class=\"box err\"><div class=\"who\">✕ error</div>{}</div>",
                    esc(message)
                );
            }
            EventKind::AgentSpawned { name, session } => {
                w!(
                    o,
                    "<div class=\"step\">spawned subagent <b>{}</b> as <a href=\"{}\">{}</a></div>",
                    esc(name),
                    esc(&link(session)),
                    esc(session)
                );
            }
            EventKind::ToolsChanged {
                name,
                version,
                change,
            } => {
                w!(
                    o,
                    "<div class=\"step\">tool <b>{}@{version}</b> {}</div>",
                    esc(name),
                    esc(change)
                );
            }
            EventKind::JobStarted { job, tool } => {
                w!(
                    o,
                    "<div class=\"step\">job <b>{}</b> started for {}</div>",
                    esc(job),
                    esc(tool)
                );
            }
            EventKind::JobFinished { job, ok } => {
                w!(
                    o,
                    "<div class=\"step\">job <b>{}</b> {}</div>",
                    esc(job),
                    if *ok {
                        "finished"
                    } else {
                        "<span class=\"fail\">failed</span>"
                    }
                );
            }
            _ => {}
        }
    }
    if in_turn {
        o.push_str("</details>");
    }
    card(
        "Conversation",
        "What was said and done, turn by turn. Open a call to see its full input and result.",
        &o,
    )
}

/// Levels of the causal tree open on load; deeper ones wait for a click.
const OPEN_DEPTH: usize = 2;

fn causal_tree(t: &Trace) -> String {
    let mut o = String::from("<div class=\"tree\">");
    let mut seen = HashSet::new();
    for r in t.roots() {
        tree_node(t, r.seq, 0, &mut seen, &mut o);
    }
    o.push_str("</div>");
    card(
        "Causal tree",
        "Every event under the one that caused it (rule 15). Follow a call back up to the message that started it.",
        &o,
    )
}

fn tree_node(t: &Trace, seq: Seq, depth: usize, seen: &mut HashSet<Seq>, o: &mut String) {
    let Some(e) = t.get(seq) else { return };
    if !seen.insert(seq) {
        return;
    }
    let label = format!(
        "<span class=\"seq\">#{}</span><span class=\"kind\">{}</span><span>{}</span>",
        e.seq,
        e.kind.name(),
        esc(&describe_short(&e.kind))
    );
    let kids = t.children(seq);
    if kids.is_empty() {
        w!(
            o,
            "<div class=\"leaf\" title=\"{}\">{label}</div>",
            esc(&e.at)
        );
        return;
    }
    w!(
        o,
        "<details class=\"node\"{}><summary title=\"{}\">{label}</summary>",
        if depth < OPEN_DEPTH { " open" } else { "" },
        esc(&e.at)
    );
    for &k in kids {
        tree_node(t, k, depth + 1, seen, o);
    }
    o.push_str("</details>");
}

/// The one-line description without the words that repeat the kind label
/// beside it, so `turn.started` doesn't read "turn started" twice.
fn describe_short(k: &EventKind) -> String {
    let d = describe(k);
    let spaced = k.name().replace('.', " ");
    let head = k.name().split('.').next().unwrap_or_default();
    let rest = [spaced.as_str(), head]
        .iter()
        .find_map(|p| {
            d.get(..p.len())
                .filter(|h| h.eq_ignore_ascii_case(p))
                .map(|_| &d[p.len()..])
        })
        .unwrap_or(&d)
        .trim_start();
    clip(rest, 110)
}

pub fn render_index_html(dir: &Path) -> anyhow::Result<String> {
    render_index_html_with(dir, &|s| format!("{s}.html"))
}

/// Like [`render_index_html`], with `link` turning a session id into the
/// href of its page.
pub fn render_index_html_with(dir: &Path, link: &dyn Fn(&str) -> String) -> anyhow::Result<String> {
    if !dir.is_dir() {
        anyhow::bail!("no trace directory at {}", dir.display());
    }
    let traces = load_all(dir);
    let st = stats(&traces);
    let list: Vec<SessionSummary> = traces.iter().map(summarize).collect();
    let mut b = String::new();
    w!(
        b,
        "<div class=\"eyebrow\">opposablethumbs · traces</div><h1>{} sessions</h1>",
        int(st.sessions)
    );
    w!(
        b,
        "<div class=\"meta\"><span>from <b class=\"mono\">{}</b></span></div>",
        esc(&dir.display().to_string())
    );
    b.push_str("<div class=\"kpis\">");
    b.push_str(&kpi(
        "Tasks",
        &int(st.tasks),
        &format!("{} turns", int(st.turns)),
        None,
    ));
    b.push_str(&kpi(
        "Tool calls",
        &int(st.tool_calls),
        &format!("{:.1} per turn", st.calls_per_turn),
        None,
    ));
    b.push_str(&kpi(
        "Errors",
        &int(st.errors),
        "failed calls, errors",
        None,
    ));
    b.push_str(&kpi(
        "Tokens in",
        &compact(st.tokens_in),
        &format!("{} out", compact(st.tokens_out)),
        None,
    ));
    b.push_str(&kpi(
        "Prompt cache hit",
        &pct(st.cache_hit_rate),
        &format!("{} cached", compact(st.cached)),
        Some(st.cache_hit_rate),
    ));
    if st.searches > 0 {
        b.push_str(&kpi(
            "Search hit",
            &pct(st.search_hit_rate),
            &format!("{} of {} searches used", st.search_hits, st.searches),
            Some(st.search_hit_rate),
        ));
    }
    b.push_str(&kpi(
        "Wall time",
        &human_ms(st.wall_ms),
        &format!("{} in the model", human_ms(st.model_ms)),
        None,
    ));
    b.push_str("</div>");

    let mut rows = String::from(
        "<table><thead><tr><th>Session</th><th>Started</th><th>Task</th><th class=\"num\">Turns</th><th class=\"num\">Calls</th><th class=\"num\">Errors</th><th class=\"num\">Tokens in</th><th class=\"num\">Cache</th><th class=\"num\">Wall</th></tr></thead><tbody>",
    );
    for s in &list {
        let r = ratio(s.cached, s.tokens_in);
        w!(
            rows,
            "<tr><td><a href=\"{}\">{}</a></td><td class=\"mono\">{}</td><td class=\"title\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}<i class=\"mini\"><span style=\"width:{:.0}%\"></span></i></td><td class=\"num\">{}</td></tr>",
            esc(&link(&s.session)),
            esc(&s.session),
            esc(&s.started.get(..16).unwrap_or(&s.started).replace('T', " ")),
            esc(&s.title),
            s.turns,
            s.tool_calls,
            s.errors,
            compact(s.tokens_in),
            pct(r),
            r * 100.0,
            human_ms(s.wall_ms)
        );
    }
    rows.push_str("</tbody></table>");
    b.push_str(&card("Sessions", "Newest first.", &rows));
    b.push_str("<div class=\"cols\">");
    b.push_str(&tool_chart(&st));
    b.push_str(&patterns(&st));
    b.push_str("</div>");
    Ok(page("traces", &b))
}

fn tool_chart(st: &Stats) -> String {
    if st.tools.is_empty() {
        return card("Tools", "No tool calls yet.", "");
    }
    let pal = Palette::new(st.tools.iter().map(|t| t.tool.as_str()));
    let max = st.tools.iter().map(|t| t.calls).max().unwrap_or(1).max(1) as f64;
    let (wd, left, numw, row) = (640.0, 130.0, 170.0, 26.0);
    // Room after the longest bar for its count before the number columns.
    let plot = wd - left - numw - 40.0;
    let h = row * st.tools.len() as f64 + 22.0;
    let mut s =
        format!("<svg viewBox=\"0 0 {wd} {h}\" role=\"img\" aria-label=\"Calls per tool\">");
    w!(
        s,
        "<text x=\"{}\" y=\"11\" text-anchor=\"end\">errors</text><text x=\"{}\" y=\"11\" text-anchor=\"end\">mean</text><text x=\"{}\" y=\"11\" text-anchor=\"end\">max</text>",
        wd - 116.0,
        wd - 56.0,
        wd
    );
    for (i, t) in st.tools.iter().enumerate() {
        let y = 22.0 + row * i as f64;
        let bw = (t.calls as f64 / max * plot).max(2.0);
        w!(
            s,
            "<g class=\"row mark\"><title>{}: {} calls, {} failed ({}), mean {}, max {}</title><rect class=\"hit\" x=\"0\" y=\"{y}\" width=\"{wd}\" height=\"{row}\" fill=\"transparent\" rx=\"3\"/>",
            esc(&t.tool),
            t.calls,
            t.errors,
            pct(t.error_rate),
            human_ms(t.mean_ms.round() as u64),
            human_ms(t.max_ms)
        );
        w!(
            s,
            "<text x=\"{}\" y=\"{}\" text-anchor=\"end\" class=\"lbl\">{}</text>",
            left - 10.0,
            y + 17.0,
            esc(&clip(&t.tool, 18))
        );
        s.push_str(&bar_h(left, y + 7.0, bw, 12.0, pal.of(&t.tool)));
        w!(
            s,
            "<text x=\"{:.1}\" y=\"{}\" class=\"lbl tick\">{}</text>",
            left + bw + 6.0,
            y + 17.0,
            t.calls
        );
        let err_style = if t.errors > 0 {
            format!(" style=\"fill:{CRIT}\"")
        } else {
            String::new()
        };
        w!(
            s,
            "<text x=\"{}\" y=\"{}\" text-anchor=\"end\" class=\"tick\"{err_style}>{}</text>",
            wd - 116.0,
            y + 17.0,
            if t.errors > 0 {
                format!("✕ {}", pct(t.error_rate))
            } else {
                "0%".into()
            }
        );
        w!(
            s,
            "<text x=\"{}\" y=\"{}\" text-anchor=\"end\" class=\"tick lbl\">{}</text>",
            wd - 56.0,
            y + 17.0,
            human_ms(t.mean_ms.round() as u64)
        );
        w!(
            s,
            "<text x=\"{wd}\" y=\"{}\" text-anchor=\"end\" class=\"tick\">{}</text></g>",
            y + 17.0,
            human_ms(t.max_ms)
        );
    }
    s.push_str("</svg>");
    card("Tools", "Calls per tool, with error rate and latency.", &s)
}

/// A horizontal bar, square at the baseline and rounded at its data end.
fn bar_h(x: f64, y: f64, w: f64, h: f64, fill: &str) -> String {
    let r = 4f64.min(w / 2.0).min(h / 2.0);
    format!(
        "<path d=\"M{x:.1},{y:.1}H{a:.1}Q{e:.1},{y:.1} {e:.1},{yr:.1}V{yb:.1}Q{e:.1},{b:.1} {a:.1},{b:.1}H{x:.1}Z\" fill=\"{fill}\"/>",
        a = x + w - r,
        e = x + w,
        yr = y + r,
        yb = y + h - r,
        b = y + h
    )
}

fn patterns(st: &Stats) -> String {
    let mut o = String::new();
    let list = |title: &str, items: Vec<(u64, String)>, o: &mut String| {
        if items.is_empty() {
            return;
        }
        w!(
            o,
            "<h4 class=\"who\" style=\"margin:4px 0 8px\">{}</h4><div class=\"chips\" style=\"margin-bottom:16px\">",
            esc(title)
        );
        for (n, text) in items {
            w!(
                o,
                "<div class=\"chip\"><span class=\"c\">{n}×</span><span>{text}</span></div>"
            );
        }
        o.push_str("</div>");
    };
    let arrow = "<span class=\"arrow\"> → </span>";
    list(
        "Common call sequences",
        st.ngrams
            .iter()
            .map(|g| {
                (
                    g.count,
                    g.tools
                        .iter()
                        .map(|t| esc(t))
                        .collect::<Vec<_>>()
                        .join(arrow),
                )
            })
            .collect(),
        &mut o,
    );
    list(
        "After a failure",
        st.retries
            .iter()
            .map(|r| {
                (
                    r.count,
                    format!(
                        "{} <span class=\"fail\">✕</span>{arrow}{}",
                        esc(&r.failed),
                        esc(&r.next)
                    ),
                )
            })
            .collect(),
        &mut o,
    );
    list(
        "Searched but never called",
        st.searched_unused
            .iter()
            .map(|c| (c.count, esc(&c.name)))
            .collect(),
        &mut o,
    );
    if o.is_empty() {
        o.push_str("<div class=\"note\">No repeated patterns yet.</div>");
    }
    card("Patterns", "What the agent does again and again.", &o)
}
