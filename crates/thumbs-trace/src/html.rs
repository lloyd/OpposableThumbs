//! Traces as self-contained HTML pages: inline CSS and SVG, no script
//! (rule 1), so a page opens anywhere and a client can serve it as is.
//! Hover tooltips are SVG `<title>`s, folding is `<details>`, and dark
//! mode is a media query over the same CSS variables every mark uses.

mod index;
mod session;

use std::collections::HashMap;
use std::fmt::Write as _;

pub use index::{render_index_html, render_index_html_with};
pub use session::{render_session_html, render_session_html_with};

macro_rules! w {
    ($dst:expr, $($arg:tt)*) => { let _ = write!($dst, $($arg)*); };
}
pub(crate) use w;

/// Tool identity hues, as CSS classes.  The values are the validated
/// categorical order after the blue that model calls own (slots 2 to 7),
/// stepped separately for light and dark in [`CSS`], so a tool keeps one
/// color across every chart on a page.
const TOOL_SLOTS: usize = 6;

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
:root{color-scheme:light;--page:#f9f9f7;--surface:#fcfcfb;--raised:#fff;--ink:#0b0b0b;--ink2:#52514e;--muted:#898781;--grid:#e1e0d9;--axis:#c3c2b7;--border:rgba(11,11,11,.10);--wash:#f1f0ec;--band:#f2f1ed;--band2:#f6f5f1;--userbg:#eef4fc;--userbd:#d5e4f7;--accent:#2a78d6;--model:#2a78d6;--cached:#86b6ef;--meter:#cde2fb;--crit:#d03b3b;--warn:#fab219;--good:#006300;--job:#b5b3ab;--tools:#898781;--idle:#e1e0d9;--h0:#eb6834;--h1:#1baf7a;--h2:#eda100;--h3:#e87ba4;--h4:#008300;--h5:#6250d6;--ho:#b5b3ab;--mono:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace}
@media (prefers-color-scheme:dark){:root{color-scheme:dark;--page:#0d0d0d;--surface:#1a1a19;--raised:#141413;--ink:#f0efec;--ink2:#c3c2b7;--muted:#898781;--grid:#2c2c2a;--axis:#383835;--border:rgba(255,255,255,.10);--wash:#242422;--band:#222220;--band2:#1e1e1d;--userbg:#13233a;--userbd:#1f3a5f;--accent:#5598e7;--model:#3987e5;--cached:#1c5cab;--meter:#184f95;--good:#0ca30c;--job:#5f5e59;--tools:#a3a299;--idle:#383835;--h0:#d95926;--h1:#199e70;--h2:#c98500;--h3:#d55181;--h4:#008300;--h5:#9085e9;--ho:#6b6a65}}
*{box-sizing:border-box}
body{margin:0;background:var(--page);color:var(--ink);font:14px/1.5 system-ui,-apple-system,"Segoe UI",sans-serif;-webkit-font-smoothing:antialiased}
main{max-width:1180px;margin:0 auto;padding:40px 32px 72px}
a{color:var(--accent);text-decoration:none}a:hover{text-decoration:underline}
.eyebrow{font-size:11px;letter-spacing:.09em;text-transform:uppercase;color:var(--muted);font-weight:600}
.eyebrow a{color:var(--muted)}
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
.kpi .sub .x{color:var(--crit);font-weight:600}
.meter{height:4px;border-radius:2px;background:var(--meter);margin-top:8px;overflow:hidden}
.meter>span{display:block;height:100%;border-radius:2px;background:var(--accent)}
.split{display:flex;gap:2px;height:8px;margin-top:8px}
.split>span{border-radius:4px;min-width:3px}
.split.mini{height:6px;margin:0;width:160px}
.card{background:var(--surface);border:1px solid var(--border);border-radius:12px;padding:20px 22px 18px;margin:0 0 20px}
.card>h2{font-size:15px;font-weight:600;margin:0}
.card>.sub{color:var(--ink2);font-size:12.5px;margin:2px 0 14px}
.cols{display:grid;grid-template-columns:3fr 2fr;gap:20px}
.cols.even{grid-template-columns:1fr 1fr}
.cols>.card,.cols>div>.card{margin:0 0 20px;min-width:0}
.cols>div{min-width:0}
.legend{display:flex;flex-wrap:wrap;gap:6px 16px;font-size:12px;color:var(--ink2);margin:0 0 10px}
.key{display:inline-block;width:10px;height:10px;border-radius:2px;margin-right:6px;vertical-align:-1px}
.key.pre{opacity:.4}
.legend .g{color:var(--ink2);font-weight:700;margin-right:5px}
.legend .g.x{color:var(--crit)}
.legend .n{color:var(--muted);margin-left:3px}
.cm{fill:var(--model);background:var(--model)}.cc{fill:var(--cached);background:var(--cached)}
.cx{fill:var(--crit);background:var(--crit)}.cj{fill:var(--job);background:var(--job)}
.ct{fill:var(--tools);background:var(--tools)}.ci{fill:var(--idle);background:var(--idle)}
.h0{fill:var(--h0);background:var(--h0)}.h1{fill:var(--h1);background:var(--h1)}.h2{fill:var(--h2);background:var(--h2)}
.h3{fill:var(--h3);background:var(--h3)}.h4{fill:var(--h4);background:var(--h4)}.h5{fill:var(--h5);background:var(--h5)}
.ho{fill:var(--ho);background:var(--ho)}
svg{display:block;width:100%;height:auto;overflow:visible}
svg text{font-family:system-ui,-apple-system,"Segoe UI",sans-serif;font-size:11px;fill:var(--muted)}
svg text.lbl{fill:var(--ink2)}
svg text.ink{fill:var(--ink)}
svg text.xx{fill:var(--crit);font-weight:700}
svg .tick{font-variant-numeric:tabular-nums}
svg .grid{stroke:var(--grid)}svg .axis{stroke:var(--axis)}svg .rule{stroke:var(--ink2);opacity:.45}svg .rule.x{stroke:var(--crit);opacity:.6}
svg .band{fill:var(--band)}svg .band2{fill:var(--band2)}
svg .pre{opacity:.4}
svg .hit{fill:transparent}
svg .row:hover .hit{fill:var(--wash)}
svg .mark:hover>rect:not(.hit),svg .mark:hover>path{opacity:.8}
.note{font-size:12px;color:var(--muted);margin-top:8px}
.turn{border-top:1px solid var(--grid);padding:6px 0 4px}
.turn:first-of-type{border-top:0}
.turn>summary{cursor:pointer;list-style:none;padding:8px 0;display:flex;gap:12px;align-items:baseline}
summary::-webkit-details-marker{display:none}
.turn>summary .t{font-weight:600}
.turn>summary .s{color:var(--muted);font-size:12.5px;font-variant-numeric:tabular-nums}
.turn>summary::before,.call>summary::before,.fold>summary::before{content:"";width:0;height:0;border-left:5px solid var(--muted);border-top:4px solid transparent;border-bottom:4px solid transparent;display:inline-block;transition:transform .12s;flex:none;align-self:center}
.turn[open]>summary::before,.call[open]>summary::before,.fold[open]>summary::before{transform:rotate(90deg)}
.fold>summary{cursor:pointer;list-style:none;display:flex;gap:8px;align-items:center;color:var(--ink2);font-size:12.5px;padding:4px 0}
.msg{margin:8px 0 10px;padding:10px 14px;border-radius:10px;max-width:86ch;white-space:pre-wrap;word-wrap:break-word}
.msg.user{background:var(--userbg);border:1px solid var(--userbd)}
.msg.agent{background:var(--wash);border:1px solid var(--border)}
.msg.assistant{background:var(--raised);border:1px solid var(--border)}
.who{font-size:11px;color:var(--muted);text-transform:uppercase;letter-spacing:.07em;margin-bottom:3px;font-weight:600}
.who .urgent{color:var(--crit)}
.step{font-size:12px;color:var(--muted);margin:3px 0 3px 2px;font-variant-numeric:tabular-nums}
.step b{font-weight:500;color:var(--ink2)}
.step .cut{color:var(--crit)}
.call{border:1px solid var(--border);border-radius:8px;margin:5px 0;background:var(--raised)}
.call>summary{cursor:pointer;list-style:none;padding:6px 10px;display:flex;gap:10px;align-items:center;font-size:13px;min-width:0}
.call .name{font-weight:600;flex:none}
.call .via{color:var(--muted);flex:none;font-size:12px}
.call .args{font-family:var(--mono);font-size:12px;color:var(--ink2);overflow:hidden;text-overflow:ellipsis;white-space:nowrap;flex:1;min-width:0}
.call .ms{color:var(--muted);font-size:12px;flex:none;font-variant-numeric:tabular-nums}
.call .body{padding:0 12px 10px}
.call h4{font-size:11px;text-transform:uppercase;letter-spacing:.07em;color:var(--muted);margin:8px 0 4px;font-weight:600}
.ok{color:var(--good);flex:none}.fail{color:var(--crit);font-weight:600;flex:none}
.sw{width:8px;height:8px;border-radius:2px;flex:none;display:inline-block}
pre{font:12px/1.45 var(--mono);background:var(--page);border:1px solid var(--border);border-radius:6px;padding:8px 10px;margin:0;overflow:auto;max-height:340px;white-space:pre-wrap;word-break:break-word}
.box{font-size:13px;margin:8px 0;padding:8px 12px;border-left:3px solid var(--axis);background:var(--wash);border-radius:0 8px 8px 0;max-width:86ch}
.box.err{border-color:var(--crit)}.box.err .who{color:var(--crit)}
.box.ask{border-color:var(--accent);background:var(--userbg)}
.box.search .q{font-weight:500}
.found{display:inline-flex;flex-wrap:wrap;gap:4px 10px;margin-top:4px}
.found .used{font-weight:600;color:var(--ink)}
.found .unused{color:var(--muted)}
.tree{font-size:12.5px}
.ev{display:flex;gap:8px;align-items:center;white-space:nowrap;overflow:hidden;padding:1.5px 0;min-width:0}
.ev .g{font-family:var(--mono);font-size:12.5px;color:var(--muted);white-space:pre;flex:none;margin-right:-4px}
.ev>span:last-child{overflow:hidden;text-overflow:ellipsis;min-width:0}
.ev.root{margin-top:10px}.tree>.ev.root:first-child{margin-top:0}
.ev.fail>span:last-child{color:var(--crit)}
.ev.quiet>span:last-child{color:var(--muted)}
.seq{font-family:var(--mono);font-size:11.5px;color:var(--muted);font-variant-numeric:tabular-nums;flex:none;min-width:3.2em}
.kind{font-family:var(--mono);font-size:11.5px;color:var(--ink2);flex:none}
table{width:100%;border-collapse:collapse;font-size:13px}
th{text-align:left;font-weight:500;color:var(--muted);font-size:12px;padding:6px 10px;border-bottom:1px solid var(--axis);white-space:nowrap}
td{padding:7px 10px;border-bottom:1px solid var(--grid);vertical-align:middle}
td.num,th.num{text-align:right;font-variant-numeric:tabular-nums;white-space:nowrap}
tr:hover td{background:var(--wash)}
table.tools{margin-top:14px;font-size:12.5px}table.tools td{padding:5px 8px}table.tools th{padding:5px 8px}
td .mini{display:inline-block;width:44px;height:4px;border-radius:2px;background:var(--meter);vertical-align:middle;margin-left:6px;overflow:hidden}
td .mini>span{display:block;height:100%;background:var(--accent)}
td.sub{padding-left:28px}
td.sub::before{content:"↳ ";color:var(--muted)}
.title{color:var(--ink2);max-width:40ch}
.dim td{color:var(--muted)}
.rib{display:inline-flex;flex-wrap:wrap;gap:4px 2px;max-width:230px;vertical-align:middle;padding-bottom:3px}
.rib i{width:8px;height:8px;border-radius:2px;display:block;position:relative}
.rib i.f::after{content:"";position:absolute;left:0;right:0;bottom:-4px;height:2px;background:var(--crit);border-radius:1px}
.rib .more{font-size:11px;color:var(--muted);margin-left:3px;line-height:7px}
.out{white-space:nowrap}.out.done{color:var(--good)}.out.error{color:var(--crit);font-weight:600}.out.warn{color:var(--ink2)}.out.warn::first-letter{color:var(--warn)}.out.quiet{color:var(--muted)}
.chips{display:flex;flex-direction:column;gap:6px;font-size:13px}
.chip{display:flex;gap:8px;align-items:center;flex-wrap:wrap}
.chip .c{color:var(--muted);font-variant-numeric:tabular-nums;width:3.2em;text-align:right;flex:none}
.chip .arrow{color:var(--axis)}
.chip .t{display:inline-flex;gap:5px;align-items:center}
.chip .x{color:var(--crit);font-weight:700}
.patterns h4{font-size:11px;color:var(--muted);text-transform:uppercase;letter-spacing:.07em;margin:4px 0 8px;font-weight:600}
.patterns .chips{margin-bottom:16px}
footer{color:var(--muted);font-size:12px;margin-top:28px}
@media (max-width:860px){.cols,.cols.even{grid-template-columns:1fr}}
"#;

fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><meta name=\"color-scheme\" content=\"light dark\"><title>{}</title><style>{CSS}</style></head><body><main>{body}<footer>Drawn by opposablethumbs from the session trace. No script on this page.</footer></main></body></html>\n",
        esc(title)
    )
}

/// A stat tile: label, value, an optional line under it and an optional
/// figure (meter or split bar) as raw HTML.
fn kpi(label: &str, value: &str, sub_html: &str, figure: &str) -> String {
    let mut o = format!(
        "<div class=\"kpi\"><div class=\"label\">{}</div><div class=\"value\">{}</div>",
        esc(label),
        esc(value)
    );
    if !sub_html.is_empty() {
        w!(o, "<div class=\"sub\">{sub_html}</div>");
    }
    o.push_str(figure);
    o.push_str("</div>");
    o
}

fn meter(r: f64) -> String {
    format!(
        "<div class=\"meter\"><span style=\"width:{:.1}%\"></span></div>",
        (r * 100.0).clamp(0.0, 100.0)
    )
}

/// One whole split into parts: `(class, amount, name)`.  Each part's hover
/// says its name, amount and share; parts at zero draw nothing.
fn split_bar(parts: &[(&str, u64, String)], mini: bool) -> String {
    let total: u64 = parts.iter().map(|p| p.1).sum();
    if total == 0 {
        return String::new();
    }
    let label = parts
        .iter()
        .filter(|p| p.1 > 0)
        .map(|p| format!("{} {}", p.2, crate::analyze::pct(p.1 as f64 / total as f64)))
        .collect::<Vec<_>>()
        .join(", ");
    let mut o = format!(
        "<div class=\"split{}\" role=\"img\" aria-label=\"{}\">",
        if mini { " mini" } else { "" },
        esc(&label)
    );
    for (cls, v, name) in parts.iter().filter(|p| p.1 > 0) {
        w!(
            o,
            "<span class=\"{cls}\" style=\"flex:{v} 1 0\" title=\"{} {}\"></span>",
            esc(name),
            crate::analyze::pct(*v as f64 / total as f64)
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

/// Tools that hold the same hue on every page, so bash is the same color
/// in a session, the index and the next run: Pi's four, the E1 baseline.
const FIXED: [&str; 4] = ["bash", "read", "edit", "write"];

/// The harness's own plumbing for search (rule 10): drawn in the neutral
/// so the hues go to the tools that did the work.
const PLUMBING: [&str; 2] = ["tool_search", "tool_call"];

/// Gives each tool a hue class: Pi's four first, then the rest in the
/// order they're offered, so the same tool wears the same color in every
/// chart on a page.  Past the six hues, tools share one neutral rather
/// than get a generated color.
struct Palette(HashMap<String, usize>);

impl Palette {
    fn new<'a>(tools: impl Iterator<Item = &'a str>) -> Self {
        let mut m: HashMap<String, usize> = FIXED
            .iter()
            .enumerate()
            .map(|(i, t)| (t.to_string(), i))
            .collect();
        for t in tools.filter(|t| !PLUMBING.contains(t)) {
            let n = m.len();
            m.entry(t.to_string()).or_insert(n);
        }
        Palette(m)
    }

    fn of(&self, tool: &str) -> String {
        match self.0.get(tool) {
            Some(&i) if i < TOOL_SLOTS => format!("h{i}"),
            _ => "ho".into(),
        }
    }
}

/// A column segment with a 4px rounded top when it ends the stack and a
/// square foot on the baseline.
fn column(x: f64, y: f64, w: f64, h: f64, class: &str, round: bool) -> String {
    let r = if round { 4f64.min(w / 2.0).min(h) } else { 0.0 };
    if r <= 0.0 {
        return format!(
            "<rect class=\"{class}\" x=\"{x:.1}\" y=\"{y:.1}\" width=\"{w:.1}\" height=\"{h:.1}\"/>"
        );
    }
    format!(
        "<path class=\"{class}\" d=\"M{x:.1},{b:.1}V{yr:.1}Q{x:.1},{y:.1} {xr:.1},{y:.1}H{xw:.1}Q{xe:.1},{y:.1} {xe:.1},{yr:.1}V{b:.1}Z\"/>",
        b = y + h,
        yr = y + r,
        xr = x + r,
        xw = x + w - r,
        xe = x + w
    )
}

/// A horizontal bar, square at the baseline and rounded at its data end.
fn bar_h(x: f64, y: f64, w: f64, h: f64, class: &str, round: bool) -> String {
    let r = if round {
        4f64.min(w / 2.0).min(h / 2.0)
    } else {
        0.0
    };
    if r <= 0.0 {
        return format!(
            "<rect class=\"{class}\" x=\"{x:.1}\" y=\"{y:.1}\" width=\"{w:.1}\" height=\"{h:.1}\"/>"
        );
    }
    format!(
        "<path class=\"{class}\" d=\"M{x:.1},{y:.1}H{a:.1}Q{e:.1},{y:.1} {e:.1},{yr:.1}V{yb:.1}Q{e:.1},{b:.1} {a:.1},{b:.1}H{x:.1}Z\"/>",
        a = x + w - r,
        e = x + w,
        yr = y + r,
        yb = y + h - r,
        b = y + h
    )
}

/// `1 search`, `2 searches`.
fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", int(n), if n == 1 { one } else { many })
}

/// A row of small squares, one per call, colored by tool, with failures
/// underlined, as an inline figure for tables.
fn mini_ribbon(cs: &[crate::analyze::Call], pal: &Palette, max: usize) -> String {
    let mut o = String::from("<span class=\"rib\">");
    for c in cs.iter().take(max) {
        let f = if c.ok == Some(false) { " f" } else { "" };
        w!(
            o,
            "<i class=\"{}{f}\" title=\"#{} {}{}\"></i>",
            pal.of(&c.tool),
            c.seq,
            esc(&c.tool),
            if c.ok == Some(false) { " failed" } else { "" }
        );
    }
    if cs.len() > max {
        w!(o, "<span class=\"more\">+{}</span>", cs.len() - max);
    }
    o.push_str("</span>");
    o
}

/// How a turn ended, as a status word with its glyph, so state is never
/// color alone.
fn outcome(reason: Option<&str>) -> String {
    let (cls, text) = match reason {
        None => ("quiet", "… unfinished".to_string()),
        Some("done") => ("done", "✓ done".to_string()),
        Some("error") => ("error", "✕ error".to_string()),
        Some("cancelled") => ("quiet", "◼ cancelled".to_string()),
        // A stop rule that ends a turn on good news (`done: verify passed`).
        Some(r) if r.starts_with("done: ") => ("done", format!("✓ {r}")),
        Some(r) => ("warn", format!("▲ {r}")),
    };
    let why = if reason.is_none() {
        " title=\"No turn.ended in the trace: still running, or the process stopped.\""
    } else {
        ""
    };
    format!("<span class=\"out {cls}\"{why}>{}</span>", esc(&text))
}
