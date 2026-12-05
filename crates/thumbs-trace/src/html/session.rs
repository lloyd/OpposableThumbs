//! One session's page: KPIs, a timeline, the turns, tokens, the tool
//! sequence, the conversation and the causal tree.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use thumbs_proto::{Event, EventKind, Seq};

use super::{
    Palette, axis_time, card, column, compact, esc, int, kpi, meter, mini_ribbon, nice_step,
    outcome, page, plural, split_bar, w,
};
use crate::analyze::{Call, Turn, calls, describe, model_steps, pct, ratio, stats, turns};
use crate::read::{SessionSummary, Trace, blob, clip, load, summarize};
use crate::time::{human_ms, parse_ms};

/// Past this many calls the timeline draws one lane per tool instead of
/// one row per call, so a long bench session still fits on a screen.
const MAX_WATERFALL: usize = 70;
/// The largest payload a page inlines per field.
const MAX_PAYLOAD: usize = 4000;
/// Events past this many fold the causal tree shut on load.
const OPEN_TREE: usize = 160;

pub fn render_session_html(dir: &Path, session: &str) -> anyhow::Result<String> {
    render_session_html_with(dir, session, &|s| format!("{s}.html"))
}

/// Everything the page's parts share, worked out once.
struct View<'a> {
    dir: &'a Path,
    t: Trace,
    sum: SessionSummary,
    calls: Vec<Call>,
    turns: Vec<Turn>,
    pal: Palette,
    link: &'a dyn Fn(&str) -> String,
}

/// Like [`render_session_html`], with `link` turning a session id into the
/// href of its page, for servers that route pages differently.
pub fn render_session_html_with(
    dir: &Path,
    session: &str,
    link: &dyn Fn(&str) -> String,
) -> anyhow::Result<String> {
    let t = load(dir, session)?;
    let cs = calls(&t);
    let v = View {
        dir,
        sum: summarize(&t),
        pal: Palette::new(cs.iter().map(|c| c.tool.as_str())),
        turns: turns(&t),
        calls: cs,
        t,
        link,
    };
    let mut b = String::new();
    header(&mut b, &v);
    kpis(&mut b, &v);
    b.push_str(&timeline(&v));
    if !v.turns.is_empty() {
        b.push_str(&turns_card(&v));
    }
    b.push_str("<div class=\"cols\">");
    b.push_str(&token_bars(&v));
    b.push_str(&ribbon(&v));
    b.push_str("</div>");
    b.push_str(&conversation(&v));
    b.push_str(&causal_tree(&v.t));
    Ok(page(&format!("{session} · trace"), &b))
}

fn header(b: &mut String, v: &View) {
    let (t, sum) = (&v.t, &v.sum);
    w!(
        b,
        "<div class=\"eyebrow\">opposablethumbs · session trace</div><h1>{}</h1>",
        esc(&t.session)
    );
    if let Some(first) = v.turns.first().filter(|tu| !tu.opener.is_empty()) {
        w!(
            b,
            "<p class=\"lede\">{}</p>",
            esc(&clip(&first.opener, 400))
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
        config,
        ..
    }) = t
        .events
        .iter()
        .map(|e| &e.kind)
        .find(|k| matches!(k, EventKind::SessionOpened { .. }))
    {
        if let Some(start) = config.pointer("/tools/start") {
            let s = match start {
                serde_json::Value::String(s) => s.clone(),
                other => clip(&other.to_string(), 60),
            };
            w!(b, "<span>tools <b>{}</b></span>", esc(&s));
        }
        w!(
            b,
            "<span>prompt <b class=\"mono\">{}</b></span>",
            esc(prompt_hash.get(..12).unwrap_or(prompt_hash))
        );
        w!(
            b,
            "<span>tool set <b class=\"mono\">{}</b></span>",
            esc(tools_hash.get(..12).unwrap_or(tools_hash))
        );
    }
    if let Some(p) = &sum.parent {
        w!(
            b,
            "<span>subagent of <a href=\"{}\">{}</a></span>",
            esc(&(v.link)(p)),
            esc(p)
        );
    }
    for e in &t.events {
        if let EventKind::AgentSpawned { name, session } = &e.kind {
            w!(
                b,
                "<span>spawned <a href=\"{}\">{}</a></span>",
                esc(&(v.link)(session)),
                esc(name)
            );
        }
    }
    if t.skipped > 0 {
        w!(b, "<span>{} unreadable lines skipped</span>", t.skipped);
    }
    b.push_str("</div>");
}

/// Wall time split three ways: in the model, in tools the model called,
/// and the rest (the loop, the network, waiting on a user).
fn time_split(wall: u64, model: u64, tools: u64) -> [(&'static str, u64, String); 3] {
    let busy = (model + tools).min(wall.max(model + tools));
    [
        ("cm", model, "model".into()),
        ("ct", tools, "tools".into()),
        ("ci", wall.saturating_sub(busy), "other".into()),
    ]
}

fn kpis(b: &mut String, v: &View) {
    let sum = &v.sum;
    let failed = v.calls.iter().filter(|c| c.ok == Some(false)).count();
    let nested = v.calls.iter().filter(|c| c.nested()).count();
    let model_ms: u64 = v.turns.iter().map(|t| t.model_ms).sum();
    let tool_ms: u64 = v.turns.iter().map(|t| t.tool_ms).sum();
    let st = stats(std::slice::from_ref(&v.t));
    let mut reasons: Vec<(String, usize)> = Vec::new();
    for tu in &v.turns {
        let r = tu.reason.clone().unwrap_or_else(|| "unfinished".into());
        match reasons.iter_mut().find(|(n, _)| *n == r) {
            Some((_, k)) => *k += 1,
            None => reasons.push((r, 1)),
        }
    }
    let reasons = reasons
        .iter()
        .map(|(r, n)| {
            if v.turns.len() == 1 {
                esc(r)
            } else {
                format!("{n} {}", esc(r))
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    b.push_str("<div class=\"kpis\">");
    b.push_str(&kpi("Turns", &int(sum.turns), &reasons, ""));
    b.push_str(&kpi(
        "Model calls",
        &int(sum.model_calls),
        &format!("{} in the model", human_ms(model_ms)),
        "",
    ));
    let mut sub = if failed > 0 {
        format!("<span class=\"x\">✕ {failed} failed</span>")
    } else {
        "none failed".into()
    };
    if nested > 0 {
        w!(sub, " · {nested} nested");
    }
    b.push_str(&kpi("Tool calls", &int(v.calls.len() as u64), &sub, ""));
    b.push_str(&kpi(
        "Tokens in",
        &compact(sum.tokens_in),
        &format!("{} out", compact(sum.tokens_out)),
        "",
    ));
    let hit = ratio(sum.cached, sum.tokens_in);
    b.push_str(&kpi(
        "Prompt cache hit",
        &pct(hit),
        &format!(
            "{} of {} cached",
            compact(sum.cached),
            compact(sum.tokens_in)
        ),
        &meter(hit),
    ));
    if st.searches > 0 {
        b.push_str(&kpi(
            "Search hit",
            &pct(st.search_hit_rate),
            &format!(
                "{} of {} used",
                st.search_hits,
                plural(st.searches, "search", "searches")
            ),
            &meter(st.search_hit_rate),
        ));
    }
    let split = time_split(sum.wall_ms, model_ms, tool_ms);
    let busy = split
        .iter()
        .take(2)
        .filter(|p| ratio(p.1, sum.wall_ms.max(1)) >= 0.005)
        .map(|p| format!("{} {}", p.2, pct(ratio(p.1, sum.wall_ms.max(1)))))
        .collect::<Vec<_>>()
        .join(" · ");
    b.push_str(&kpi(
        "Wall time",
        &human_ms(sum.wall_ms),
        &busy,
        &split_bar(&split, false),
    ));
    b.push_str("</div>");
}

struct Span {
    label: String,
    lane: String,
    start: f64,
    end: f64,
    class: String,
    title: String,
    failed: bool,
    thin: bool,
    /// Milliseconds from the start to the first token, for model calls.
    ttft: f64,
    interrupted: bool,
}

fn at(t0: i64, e: &Event) -> Option<f64> {
    Some((parse_ms(&e.at)? - t0) as f64)
}

fn spans(v: &View) -> Vec<Span> {
    let t = &v.t;
    let Some(t0) = t.first_ms() else {
        return Vec::new();
    };
    let end_all = t.last_ms().map(|l| (l - t0) as f64).unwrap_or(0.0);
    let mut out = Vec::new();
    let mut finished: HashMap<&str, &Event> = HashMap::new();
    for e in &t.events {
        if let EventKind::JobFinished { job, .. } = &e.kind {
            finished.insert(job, e);
        }
    }
    let by_seq: HashMap<Seq, &Call> = v.calls.iter().map(|c| (c.seq, c)).collect();
    let mut model_n = 0;
    for e in &t.events {
        let Some(x) = at(t0, e) else { continue };
        match &e.kind {
            EventKind::ModelCalled {
                tokens_in,
                tokens_out,
                cached,
                ms,
                ttft_ms,
                finish,
                ..
            } => {
                model_n += 1;
                let interrupted = finish == "interrupted";
                out.push(Span {
                    label: format!("model {model_n}"),
                    lane: "model".into(),
                    start: (x - *ms as f64).max(0.0),
                    end: x,
                    class: "cm".into(),
                    title: format!(
                        "#{} model call {model_n}: {}{}, {} in ({} cached), {} out, finish {finish}",
                        e.seq,
                        human_ms(*ms),
                        if *ttft_ms > 0 {
                            format!(" (first token after {})", human_ms(*ttft_ms))
                        } else {
                            String::new()
                        },
                        int(*tokens_in),
                        int(*cached),
                        int(*tokens_out)
                    ),
                    failed: false,
                    thin: false,
                    ttft: if *ttft_ms < *ms { *ttft_ms as f64 } else { 0.0 },
                    interrupted,
                });
            }
            EventKind::ToolCalled { tool, .. } => {
                let Some(c) = by_seq.get(&e.seq) else {
                    continue;
                };
                let r = c.returned_seq.and_then(|s| t.get(s));
                let end = r.and_then(|r| at(t0, r)).unwrap_or(if c.ok.is_some() {
                    x + c.ms as f64
                } else {
                    end_all
                });
                let status = match c.ok {
                    Some(true) => format!("ok in {}", human_ms(c.ms)),
                    Some(false) => {
                        format!("FAILED after {}: {}", human_ms(c.ms), clip(&c.preview, 100))
                    }
                    None => "still running".into(),
                };
                let via = c
                    .via
                    .as_deref()
                    .map(|v| format!(" via {v}"))
                    .unwrap_or_default();
                out.push(Span {
                    label: if c.nested() {
                        format!("↳ {tool}")
                    } else {
                        tool.clone()
                    },
                    lane: tool.clone(),
                    start: x,
                    end,
                    class: v.pal.of(tool),
                    title: format!("#{} {tool}{via} {}: {status}", e.seq, clip(&c.args, 120)),
                    failed: c.ok == Some(false),
                    thin: false,
                    ttft: 0.0,
                    interrupted: false,
                });
            }
            EventKind::JobStarted { job, tool } => {
                let f = finished.get(job.as_str());
                let end = f.and_then(|f| at(t0, f)).unwrap_or(end_all);
                out.push(Span {
                    label: format!("job {job}"),
                    lane: "jobs".into(),
                    start: x,
                    end,
                    class: "cj".into(),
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
                    ttft: 0.0,
                    interrupted: false,
                });
            }
            _ => {}
        }
    }
    out
}

fn timeline(v: &View) -> String {
    let t = &v.t;
    let all = spans(v);
    if all.is_empty() {
        return card("Timeline", "No model or tool calls yet.", "");
    }
    let Some(t0) = t.first_ms() else {
        return String::new();
    };
    let lanes = all.len() > MAX_WATERFALL;
    let rows: Vec<(String, Vec<&Span>)> = if lanes {
        let mut order: Vec<String> = vec!["model".into()];
        for s in &all {
            if !order.contains(&s.lane) {
                order.push(s.lane.clone());
            }
        }
        order
            .into_iter()
            .map(|lane| {
                let ss: Vec<&Span> = all.iter().filter(|s| s.lane == lane).collect();
                (lane, ss)
            })
            .collect()
    } else {
        all.iter().map(|s| (s.label.clone(), vec![s])).collect()
    };
    let total = all
        .iter()
        .map(|s| s.end)
        .fold(
            t.last_ms().map(|l| (l - t0) as f64).unwrap_or(0.0),
            f64::max,
        )
        .max(1.0);

    let row = if lanes { 26.0 } else { 18.0 };
    let (wd, left, right, top, bottom) = (1100.0, 140.0, 84.0, 46.0, 28.0);
    let plot = wd - left - right;
    let h = top + row * rows.len() as f64 + bottom;
    let x = |ms: f64| left + ms / total * plot;
    let mut s = format!(
        "<svg viewBox=\"0 0 {wd} {h}\" role=\"img\" aria-label=\"Timeline of model and tool calls\">"
    );

    for tu in &v.turns {
        let (Some(a), Some(z)) = (at(t0, &t.events[tu.first]), at(t0, &t.events[tu.last])) else {
            continue;
        };
        let band = if tu.n % 2 == 1 { "band" } else { "band2" };
        let bw = (x(z) - x(a)).max(1.0);
        w!(
            s,
            "<rect class=\"{band}\" x=\"{:.1}\" y=\"{}\" width=\"{bw:.1}\" height=\"{:.1}\" rx=\"3\"/>",
            x(a),
            top - 6.0,
            h - top - bottom + 6.0
        );
        if bw > 44.0 || v.turns.len() == 1 {
            w!(
                s,
                "<text x=\"{:.1}\" y=\"{}\" class=\"lbl\">turn {}</text>",
                x(a) + 4.0,
                top - 11.0,
                tu.n
            );
        }
    }

    let step = nice_step(total, 8.0);
    let mut tv = 0.0;
    while tv <= total + 1e-6 {
        let gx = x(tv);
        w!(
            s,
            "<line class=\"grid\" x1=\"{gx:.1}\" x2=\"{gx:.1}\" y1=\"{}\" y2=\"{}\"/><text x=\"{gx:.1}\" y=\"{}\" text-anchor=\"middle\" class=\"tick\">{}</text>",
            top - 6.0,
            h - bottom,
            h - bottom + 16.0,
            axis_time(tv)
        );
        tv += step;
    }
    w!(
        s,
        "<line class=\"axis\" x1=\"{left}\" x2=\"{}\" y1=\"{}\" y2=\"{}\"/>",
        wd - right,
        h - bottom,
        h - bottom
    );

    // Messages that arrive mid-turn get a rule down the plot, because they
    // change what happens next; a turn's opening message just marks its start.
    let openers: HashSet<usize> = v.turns.iter().map(|tu| tu.first).collect();
    for (i, e) in t.events.iter().enumerate() {
        let Some(a) = at(t0, e) else { continue };
        let mid_turn = v
            .turns
            .iter()
            .any(|tu| i > tu.first && i <= tu.last && !openers.contains(&i));
        let (glyph, cls, what) = match &e.kind {
            EventKind::InboxReceived { from, text, urgent } => (
                if *urgent { "◆" } else { "◇" },
                "ink",
                format!(
                    "{}message from {from}: {}",
                    if *urgent { "urgent " } else { "" },
                    clip(text, 140)
                ),
            ),
            EventKind::Ask { text } => ("?", "ink", format!("asks: {}", clip(text, 140))),
            EventKind::Error { message } => ("✕", "xx", format!("error: {}", clip(message, 140))),
            _ => continue,
        };
        let rule = mid_turn || matches!(e.kind, EventKind::Error { .. });
        w!(
            s,
            "<g class=\"mark\"><title>#{} {}</title>",
            e.seq,
            esc(&what)
        );
        if rule {
            w!(
                s,
                "<line class=\"rule{}\" x1=\"{:.1}\" x2=\"{:.1}\" y1=\"{}\" y2=\"{}\"/>",
                if cls == "xx" { " x" } else { "" },
                x(a),
                x(a),
                top - 26.0,
                h - bottom
            );
        }
        w!(
            s,
            "<rect class=\"hit\" x=\"{:.1}\" y=\"{}\" width=\"14\" height=\"16\"/><text x=\"{:.1}\" y=\"{}\" text-anchor=\"middle\" class=\"{cls}\" style=\"font-size:12px;font-weight:700\">{glyph}</text></g>",
            x(a) - 7.0,
            top - 42.0,
            x(a),
            top - 29.0
        );
    }

    for (i, (label, ss)) in rows.iter().enumerate() {
        let y = top + row * i as f64;
        let row_title = if lanes {
            let failed = ss.iter().filter(|s| s.failed).count();
            let busy: f64 = ss.iter().map(|s| s.end - s.start).sum();
            format!(
                "{label}: {} calls, {} total{}",
                ss.len(),
                human_ms(busy as u64),
                if failed > 0 {
                    format!(", {failed} failed")
                } else {
                    String::new()
                }
            )
        } else {
            ss[0].title.clone()
        };
        w!(
            s,
            "<g class=\"row\"><title>{}</title><rect class=\"hit\" x=\"0\" y=\"{y}\" width=\"{wd}\" height=\"{row}\" rx=\"3\"/>",
            esc(&row_title)
        );
        w!(
            s,
            "<text x=\"{}\" y=\"{:.1}\" text-anchor=\"end\" class=\"lbl\">{}</text>",
            left - 10.0,
            y + row / 2.0 + 4.0,
            esc(&clip(label, 22))
        );
        for sp in ss {
            let bx = x(sp.start);
            let bw = (x(sp.end) - bx).max(2.0);
            let bh = if sp.thin {
                4.0
            } else if lanes {
                12.0
            } else {
                10.0
            };
            let by = y + (row - bh) / 2.0;
            if lanes {
                w!(s, "<g class=\"mark\"><title>{}</title>", esc(&sp.title));
            }
            let pre = if sp.ttft > 0.0 {
                x(sp.start + sp.ttft) - bx
            } else {
                0.0
            };
            if pre >= 3.0 && bw - pre >= 3.0 {
                w!(
                    s,
                    "<rect class=\"{} pre\" x=\"{bx:.1}\" y=\"{by}\" width=\"{:.1}\" height=\"{bh}\" rx=\"2\"/><rect class=\"{}\" x=\"{:.1}\" y=\"{by}\" width=\"{:.1}\" height=\"{bh}\" rx=\"2\"/>",
                    sp.class,
                    pre - 1.0,
                    sp.class,
                    bx + pre + 1.0,
                    bw - pre - 1.0
                );
            } else {
                w!(
                    s,
                    "<rect class=\"{}\" x=\"{bx:.1}\" y=\"{by}\" width=\"{bw:.1}\" height=\"{bh}\" rx=\"2\"/>",
                    sp.class
                );
            }
            if sp.failed {
                if lanes {
                    w!(
                        s,
                        "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"middle\" class=\"xx\" style=\"font-size:9px\">✕</text>",
                        bx + bw / 2.0,
                        by - 1.5
                    );
                } else {
                    w!(
                        s,
                        "<text x=\"{:.1}\" y=\"{:.1}\" class=\"xx\">✕ failed</text>",
                        bx + bw + 5.0,
                        y + row / 2.0 + 4.0
                    );
                }
            }
            if sp.interrupted && !lanes {
                w!(
                    s,
                    "<text x=\"{:.1}\" y=\"{:.1}\" class=\"lbl\">interrupted</text>",
                    bx + bw + 5.0,
                    y + row / 2.0 + 4.0
                );
            }
            if lanes {
                s.push_str("</g>");
            }
        }
        s.push_str("</g>");
    }
    s.push_str("</svg>");

    let mut legend = String::from("<div class=\"legend\">");
    legend.push_str("<span><i class=\"key cm\"></i>model call</span>");
    if all.iter().any(|s| s.ttft > 0.0) {
        legend.push_str("<span><i class=\"key cm pre\"></i>until first token</span>");
    }
    let mut seen = HashSet::new();
    for sp in &all {
        if sp.lane != "model" && sp.lane != "jobs" && seen.insert(sp.lane.clone()) {
            w!(
                legend,
                "<span><i class=\"key {}\"></i>{}</span>",
                sp.class,
                esc(&sp.lane)
            );
        }
    }
    if all.iter().any(|s| s.thin) {
        legend.push_str("<span><i class=\"key cj\" style=\"height:4px\"></i>background job</span>");
    }
    let kinds: HashSet<&str> = t.events.iter().map(|e| e.kind.name()).collect();
    if kinds.contains("inbox.received") {
        legend.push_str("<span><b class=\"g\">◇</b>message</span>");
    }
    if t.events
        .iter()
        .any(|e| matches!(e.kind, EventKind::InboxReceived { urgent: true, .. }))
    {
        legend.push_str("<span><b class=\"g\">◆</b>urgent message</span>");
    }
    if kinds.contains("error") || all.iter().any(|s| s.failed) {
        legend.push_str("<span><b class=\"g x\">✕</b>failure</span>");
    }
    legend.push_str("</div>");
    let how = if lanes {
        "one lane per tool"
    } else {
        "one row per call"
    };
    card(
        "Timeline",
        &format!(
            "Every model and tool call on one clock, {} end to end, {how}. Hover for details.",
            human_ms(total as u64)
        ),
        &format!("{legend}{s}"),
    )
}

fn turns_card(v: &View) -> String {
    let mut o = String::from(
        "<div class=\"legend\"><span><i class=\"key cm\"></i>model</span><span><i class=\"key ct\"></i>tools</span><span><i class=\"key ci\"></i>other</span></div><table><thead><tr><th>Turn</th><th>Started by</th><th>Outcome</th><th class=\"num\">Steps</th><th>Calls</th><th class=\"num\">Tokens in</th><th class=\"num\">Cache</th><th>Where the time went</th><th class=\"num\">Wall</th></tr></thead><tbody>",
    );
    for tu in &v.turns {
        let cs: Vec<Call> = model_steps(&v.calls)
            .into_iter()
            .filter(|c| tu.contains(&v.t, c.seq))
            .collect();
        let steer = if tu.steers > 0 {
            format!(
                " <span class=\"step\">+{} message{}</span>",
                tu.steers,
                if tu.steers == 1 { "" } else { "s" }
            )
        } else {
            String::new()
        };
        let r = ratio(tu.cached, tu.tokens_in);
        w!(
            o,
            "<tr><td class=\"num\" style=\"text-align:left\">{}</td><td class=\"title\" title=\"{}\">{}{steer}</td><td>{}</td><td class=\"num\">{}</td><td>{}</td><td class=\"num\">{}</td><td class=\"num\">{}<i class=\"mini\"><span style=\"width:{:.0}%\"></span></i></td><td>{}</td><td class=\"num\">{}</td></tr>",
            tu.n,
            esc(&clip(&tu.opener, 300)),
            esc(&clip(&tu.opener, 70)),
            outcome(tu.reason.as_deref()),
            tu.steps,
            mini_ribbon(&cs, &v.pal, 60),
            compact(tu.tokens_in),
            pct(r),
            r * 100.0,
            split_bar(&time_split(tu.ms, tu.model_ms, tu.tool_ms), true),
            human_ms(tu.ms)
        );
    }
    o.push_str("</tbody></table>");
    card(
        "Turns",
        "Each turn: what started it, how it ended, the calls it made and where its time went.",
        &o,
    )
}

fn token_bars(v: &View) -> String {
    let t = &v.t;
    let steps: Vec<(Seq, u64, u64, u64, u64, bool, usize)> = t
        .events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| match &e.kind {
            EventKind::ModelCalled {
                tokens_in,
                tokens_out,
                cached,
                ms,
                finish,
                ..
            } => Some((
                e.seq,
                *tokens_in,
                (*cached).min(*tokens_in),
                *tokens_out,
                *ms,
                finish == "interrupted",
                v.turns
                    .iter()
                    .find(|tu| i >= tu.first && i <= tu.last)
                    .map_or(0, |tu| tu.n),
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
    let (wd, left, right, top, bottom, h) = (640.0, 46.0, 8.0, 18.0, 24.0, 240.0);
    let plot_h = h - top - bottom;
    let slot = (wd - left - right) / steps.len() as f64;
    let bw = (slot * 0.62).clamp(1.0, 24.0);
    let gap = if bw >= 6.0 { 2.0 } else { 1.0 };
    let y = |val: f64| top + plot_h - val / ymax * plot_h;
    let mut s = format!(
        "<svg viewBox=\"0 0 {wd} {h}\" role=\"img\" aria-label=\"Prompt tokens per model call, cached and fresh\">"
    );
    let mut tv = 0.0;
    while tv <= ymax + 1e-6 {
        let gy = y(tv);
        w!(
            s,
            "<line class=\"{}\" x1=\"{left}\" x2=\"{}\" y1=\"{gy:.1}\" y2=\"{gy:.1}\"/><text x=\"{}\" y=\"{:.1}\" text-anchor=\"end\" class=\"tick\">{}</text>",
            if tv == 0.0 { "axis" } else { "grid" },
            wd - right,
            left - 8.0,
            gy + 4.0,
            compact(tv as u64)
        );
        tv += tick;
    }
    let multi_turn = v.turns.len() > 1;
    let every = (steps.len() as f64 / 10.0).ceil().max(1.0) as usize;
    let mut last_turn = 0;
    for (i, &(seq, tin, cached, tout, ms, cut, turn)) in steps.iter().enumerate() {
        let cx = left + slot * (i as f64 + 0.5);
        if multi_turn && turn != last_turn {
            let gx = left + slot * i as f64;
            if i > 0 {
                w!(
                    s,
                    "<line class=\"grid\" x1=\"{gx:.1}\" x2=\"{gx:.1}\" y1=\"{}\" y2=\"{:.1}\"/>",
                    top - 14.0,
                    y(0.0)
                );
            }
            w!(
                s,
                "<text x=\"{:.1}\" y=\"{}\" class=\"lbl\">turn {turn}</text>",
                gx + 3.0,
                top - 6.0
            );
        }
        last_turn = turn;
        let bx = cx - bw / 2.0;
        let fresh = tin - cached;
        w!(
            s,
            "<g class=\"mark\"><title>#{seq} model call {} (turn {turn}): {} prompt tokens, {} cached and {} fresh ({} cached), {} out, {}{}</title><rect class=\"hit\" x=\"{:.1}\" y=\"{top}\" width=\"{slot:.1}\" height=\"{plot_h}\"/>",
            i + 1,
            int(tin),
            int(cached),
            int(fresh),
            pct(ratio(cached, tin)),
            int(tout),
            human_ms(ms),
            if cut { ", interrupted" } else { "" },
            cx - slot / 2.0
        );
        let base = y(0.0);
        let yc = y(cached as f64);
        let yt = y(tin as f64);
        let g = if cached > 0 && fresh > 0 { gap } else { 0.0 };
        if cached > 0 {
            let top_y = if fresh > 0 { yc } else { yt };
            s.push_str(&column(bx, top_y, bw, base - top_y, "cc", fresh == 0));
        }
        if fresh > 0 {
            let bottom_y = if cached > 0 { yc - g } else { base };
            s.push_str(&column(bx, yt, bw, (bottom_y - yt).max(0.5), "cm", true));
        }
        if cut {
            w!(
                s,
                "<text x=\"{cx:.1}\" y=\"{:.1}\" text-anchor=\"middle\" class=\"lbl\" style=\"font-size:10px\">✂</text>",
                base - 4.0
            );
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
    let mut legend = format!(
        "<div class=\"legend\"><span><i class=\"key cc\"></i>cached <span class=\"n\">{}</span></span><span><i class=\"key cm\"></i>fresh <span class=\"n\">{}</span></span>",
        compact(total_c),
        compact(total_in - total_c)
    );
    if steps.iter().any(|s| s.5) {
        legend.push_str("<span><b class=\"g\">✂</b>interrupted</span>");
    }
    legend.push_str("</div>");
    card(
        "Prompt tokens per model call",
        "How much of each prompt the model read from its cache. A held prefix keeps the light part tall.",
        &format!("{legend}{s}"),
    )
}

fn ribbon(v: &View) -> String {
    let steps = model_steps(&v.calls);
    if steps.is_empty() {
        return card("Tool sequence", "No tool calls yet.", "");
    }
    let (wd, cell, gap, lane): (f64, f64, f64, f64) = (440.0, 16.0, 3.0, 44.0);
    let per_row = ((wd + gap) / (cell + gap)).floor() as usize;
    let mut s = String::new();
    let (mut col, mut row) = (0usize, 0usize);
    let mut last_turn = None;
    let mut rows_used = 1;
    for c in &steps {
        let turn = v
            .turns
            .iter()
            .find(|tu| tu.contains(&v.t, c.seq))
            .map_or(0, |tu| tu.n);
        if last_turn.is_some_and(|l| l != turn) {
            col = 0;
            row += 1;
        }
        if col >= per_row {
            col = 0;
            row += 1;
        }
        if last_turn != Some(turn) {
            w!(
                s,
                "<text x=\"0\" y=\"{:.1}\" class=\"lbl\">turn {turn}</text>",
                row as f64 * lane + 9.0
            );
        }
        last_turn = Some(turn);
        let x = col as f64 * (cell + gap);
        let y = row as f64 * lane + 14.0;
        let status = match c.ok {
            Some(true) => format!("ok, {}", human_ms(c.ms)),
            Some(false) => format!("FAILED after {}: {}", human_ms(c.ms), clip(&c.preview, 80)),
            None => "running".into(),
        };
        let found = v
            .calls
            .iter()
            .any(|n| n.caller == Some(c.seq) && n.tool == c.tool);
        w!(
            s,
            "<g class=\"mark\"><title>#{} {}{} {}: {status}</title><rect class=\"{}\" x=\"{x:.1}\" y=\"{y:.1}\" width=\"{cell}\" height=\"{cell}\" rx=\"3\"/>",
            c.seq,
            esc(&c.tool),
            if found {
                " (found by search, via tool_call)"
            } else {
                ""
            },
            esc(&clip(&c.args, 100)),
            v.pal.of(&c.tool)
        );
        if found {
            w!(
                s,
                "<circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"2.5\" style=\"fill:var(--surface)\"/>",
                x + cell / 2.0,
                y + cell / 2.0
            );
        }
        if c.ok == Some(false) {
            w!(
                s,
                "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"middle\" class=\"xx\" style=\"font-size:10px\">✕</text>",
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
    for c in &steps {
        match counts.iter_mut().find(|(n, _)| *n == c.tool) {
            Some((_, k)) => *k += 1,
            None => counts.push((c.tool.clone(), 1)),
        }
    }
    let mut legend = String::from("<div class=\"legend\">");
    for (name, n) in &counts {
        w!(
            legend,
            "<span><i class=\"key {}\"></i>{}<span class=\"n\">{n}</span></span>",
            v.pal.of(name),
            esc(name)
        );
    }
    if steps
        .iter()
        .any(|c| v.calls.iter().any(|n| n.caller == Some(c.seq)))
    {
        legend.push_str("<span><b class=\"g\">◦</b>through tool_call</span>");
    }
    legend.push_str("</div>");
    let st = stats(std::slice::from_ref(&v.t));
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
            "<tr><td><i class=\"sw {}\"></i> {}</td><td class=\"num\">{}</td><td class=\"num\">{failed}</td><td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
            v.pal.of(&ts.tool),
            esc(&ts.tool),
            ts.calls,
            human_ms(ts.mean_ms.round() as u64),
            human_ms(ts.total_ms)
        );
    }
    table.push_str("</tbody></table>");
    card(
        "Tool sequence",
        "The calls the model made, in order, one square per call, a row per turn.",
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

/// One call as a foldable row: name, arguments, time and status, opening
/// to its full input and result, with the calls it made nested inside.
fn call_html(v: &View, c: &Call, depth: usize) -> String {
    let t = &v.t;
    let input = match t.get(c.seq).map(|e| &e.kind) {
        Some(EventKind::ToolCalled { input, .. }) => input.as_str(),
        _ => "",
    };
    let output = c
        .returned_seq
        .and_then(|s| t.get(s))
        .and_then(|e| match &e.kind {
            EventKind::ToolReturned { output, .. } => Some(output.as_str()),
            _ => None,
        });
    let status = match c.ok {
        Some(ok) => format!(
            "<span class=\"ms\">{}</span><span class=\"{}\">{}</span>",
            human_ms(c.ms),
            if ok { "ok" } else { "fail" },
            if ok { "✓" } else { "✕ failed" }
        ),
        None => "<span class=\"ms\">running</span>".into(),
    };
    let inner: Vec<&Call> = v.calls.iter().filter(|n| n.caller == Some(c.seq)).collect();
    let via = inner
        .iter()
        .map(|n| format!("→ {}", esc(&n.tool)))
        .collect::<Vec<_>>()
        .join(" ");
    let mut o = format!(
        "<details class=\"call\"><summary><i class=\"sw {}\"></i><span class=\"name\">{}</span>{}<span class=\"args\">{}</span>{status}</summary><div class=\"body\"><h4>input · {}@{} · #{}</h4><pre>{}</pre>",
        v.pal.of(&c.tool),
        esc(&c.tool),
        if via.is_empty() {
            String::new()
        } else {
            format!("<span class=\"via\">{via}</span>")
        },
        esc(&clip(&c.args, 160)),
        esc(&c.tool),
        c.version,
        c.seq,
        esc(&payload(v.dir, input, &c.args))
    );
    if !inner.is_empty() && depth < 4 {
        o.push_str("<h4>calls it made</h4>");
        for n in inner {
            o.push_str(&call_html(v, n, depth + 1));
        }
    }
    if let Some(out) = output {
        w!(
            o,
            "<h4>result</h4><pre>{}</pre>",
            esc(&payload(v.dir, out, &c.preview))
        );
    }
    o.push_str("</div></details>");
    o
}

fn conversation(v: &View) -> String {
    let t = &v.t;
    let by_seq: HashMap<Seq, &Call> = v.calls.iter().map(|c| (c.seq, c)).collect();
    // A turn's opening message comes before its turn.started, so its
    // section starts at that message.
    let mut opens: HashMap<usize, &Turn> = HashMap::new();
    for tu in &v.turns {
        let i = t.events[tu.first]
            .parent
            .and_then(|p| t.index_of(p))
            .filter(|&p| {
                matches!(
                    t.events[p].kind,
                    EventKind::InboxReceived { .. } | EventKind::Message { .. }
                )
            })
            .unwrap_or(tu.first);
        opens.insert(i, tu);
    }
    let mut o = String::new();
    let mut in_turn = false;
    let mut model_n = 0;
    let used_later = |seq: Seq, name: &str| v.calls.iter().any(|c| c.seq > seq && c.tool == name);
    for (i, e) in t.events.iter().enumerate() {
        if let Some(tu) = opens.get(&i) {
            if in_turn {
                o.push_str("</details>");
            }
            in_turn = true;
            let state = match &tu.reason {
                Some(r) => format!(
                    "{} · {} · {} steps · {} calls · {} in · {} out",
                    esc(r),
                    human_ms(tu.ms),
                    tu.steps,
                    tu.calls,
                    compact(tu.tokens_in),
                    compact(tu.tokens_out)
                ),
                None => format!(
                    "unfinished · {} steps in the trace, no turn.ended (still running, or stopped)",
                    tu.steps
                ),
            };
            w!(
                o,
                "<details class=\"turn\" open><summary><span class=\"t\">Turn {}</span><span class=\"s\">{state}</span></summary>",
                tu.n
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
                if finish == "interrupted" {
                    w!(
                        o,
                        "<div class=\"step\"><b>model {model_n}</b> · <span class=\"cut\">✂ interrupted</span> after {} by a message</div>",
                        human_ms(*ms)
                    );
                } else {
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
            }
            EventKind::ToolCalled { .. } => {
                if let Some(c) = by_seq.get(&e.seq).filter(|c| !c.nested()) {
                    o.push_str(&call_html(v, c, 0));
                }
            }
            EventKind::ToolSearched {
                looking_for,
                goal,
                domains,
                searcher,
                found,
            } => {
                let mut list = String::from("<span class=\"found\">");
                if found.is_empty() {
                    list.push_str("<span class=\"unused\">nothing found</span>");
                }
                for f in found {
                    if used_later(e.seq, f) {
                        w!(
                            list,
                            "<span class=\"used\"><i class=\"sw {}\"></i> {} ✓</span>",
                            v.pal.of(f),
                            esc(f)
                        );
                    } else {
                        w!(list, "<span class=\"unused\">{}</span>", esc(f));
                    }
                }
                list.push_str("</span>");
                let dom = if domains.is_empty() {
                    String::new()
                } else {
                    format!(" · domains {}", esc(&domains.join(", ")))
                };
                w!(
                    o,
                    "<div class=\"box search\"><div class=\"who\">tool search · {} · {} found</div><span class=\"q\">“{}”</span>{}{dom}<br>{list}</div>",
                    esc(searcher),
                    found.len(),
                    esc(looking_for),
                    if goal.is_empty() {
                        String::new()
                    } else {
                        format!(" <span class=\"step\">for {}</span>", esc(goal))
                    },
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
                    esc(&(v.link)(session)),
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

/// The tree drawn the way `thumbs trace show` prints it: a run of steps
/// that each have one child stays in one column, and only a fork indents,
/// with the same `├ │ └` guides.
fn causal_tree(t: &Trace) -> String {
    let mut o = String::from("<div class=\"tree\">");
    let mut seen = HashSet::new();
    for r in t.roots() {
        tree_chain(t, r.seq, ("", ""), true, &mut seen, &mut o);
    }
    o.push_str("</div>");
    let forks = t
        .events
        .iter()
        .filter(|e| t.children(e.seq).len() > 1)
        .count();
    let roots = t.roots().count();
    let body = if t.events.len() > OPEN_TREE {
        format!(
            "<details class=\"fold\"><summary>Show all {} events</summary>{o}</details>",
            int(t.events.len() as u64)
        )
    } else {
        o
    };
    card(
        "Causal tree",
        &format!(
            "Every event under the one that caused it (rule 15): {}, {}, {}. A run of steps stays in one column; a fork indents.",
            plural(t.events.len() as u64, "event", "events"),
            plural(roots as u64, "root", "roots"),
            plural(forks as u64, "fork", "forks")
        ),
        &body,
    )
}

/// Guides deeper than this stop growing, so a pathological tree stays on
/// the page.
const MAX_GUIDE: usize = 24;

fn tree_chain(
    t: &Trace,
    seq: Seq,
    (first, rest): (&str, &str),
    root: bool,
    seen: &mut HashSet<Seq>,
    o: &mut String,
) {
    let mut cur = seq;
    let mut pad = first;
    let mut top = root;
    loop {
        let Some(e) = t.get(cur) else { return };
        if !seen.insert(cur) {
            return;
        }
        let class = match &e.kind {
            EventKind::ToolReturned { ok: false, .. } | EventKind::Error { .. } => " fail",
            EventKind::ModelCalled { .. }
            | EventKind::TurnStarted {}
            | EventKind::TurnEnded { .. } => " quiet",
            _ => "",
        };
        w!(
            o,
            "<div class=\"ev{}{class}\" title=\"{}\">{}<span class=\"seq\">#{}</span><span class=\"kind\">{}</span><span>{}</span></div>",
            if top { " root" } else { "" },
            esc(&e.at),
            if pad.is_empty() {
                String::new()
            } else {
                format!("<span class=\"g\">{pad}</span>")
            },
            e.seq,
            e.kind.name(),
            esc(&describe_short(&e.kind))
        );
        top = false;
        pad = rest;
        let kids: Vec<Seq> = t
            .children(cur)
            .iter()
            .copied()
            .filter(|k| !seen.contains(k))
            .collect();
        match kids.as_slice() {
            [] => return,
            [only] => cur = *only,
            many => {
                let deep = rest.chars().count() >= MAX_GUIDE;
                for (i, &k) in many.iter().enumerate() {
                    let last = i + 1 == many.len();
                    let (f, r) = match (deep, last) {
                        (true, _) => (rest.to_string(), rest.to_string()),
                        (false, true) => (format!("{rest}└ "), format!("{rest}  ")),
                        (false, false) => (format!("{rest}├ "), format!("{rest}│ ")),
                    };
                    tree_chain(t, k, (&f, &r), false, seen, o);
                }
                return;
            }
        }
    }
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
    clip(rest, 140)
}
