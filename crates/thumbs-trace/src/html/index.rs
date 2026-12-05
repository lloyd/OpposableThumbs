//! The page over a whole trace directory: totals, every session with its
//! tool ribbon, and the patterns across them (rule 8's "see the patterns in
//! its tool calls across a whole bench run").

use std::fmt::Write as _;
use std::path::Path;

use thumbs_proto::EventKind;

use super::{
    Palette, bar_h, card, compact, esc, int, kpi, meter, mini_ribbon, outcome, page, plural, w,
};
use crate::analyze::{Call, Stats, calls, model_steps, pct, ratio, stats, turns};
use crate::read::{SessionSummary, Trace, clip, load_all, summarize};
use crate::time::human_ms;

/// Sessions drawn in the tokens chart; the rest are in the table.
const TOKEN_ROWS: usize = 14;
/// Searches listed in the search card, newest first.
const SEARCH_ROWS: usize = 12;

pub fn render_index_html(dir: &Path) -> anyhow::Result<String> {
    render_index_html_with(dir, &|s| format!("{s}.html"))
}

struct Row {
    sum: SessionSummary,
    /// The id without the prefix every session in the directory shares.
    short: String,
    steps: Vec<Call>,
    last_reason: Option<String>,
    has_turns: bool,
}

/// Like [`render_index_html`], with `link` turning a session id into the
/// href of its page.
pub fn render_index_html_with(dir: &Path, link: &dyn Fn(&str) -> String) -> anyhow::Result<String> {
    if !dir.is_dir() {
        anyhow::bail!("no trace directory at {}", dir.display());
    }
    let traces = load_all(dir);
    let st = stats(&traces);
    let pal = Palette::new(st.tools.iter().map(|t| t.tool.as_str()));
    let rows: Vec<Row> = traces
        .iter()
        .map(|t| {
            let tus = turns(t);
            Row {
                short: String::new(),
                sum: summarize(t),
                steps: model_steps(&calls(t)),
                last_reason: tus.last().map(|tu| tu.reason.clone().unwrap_or_default()),
                has_turns: !tus.is_empty(),
            }
        })
        .collect();
    let mut rows = rows;
    let prefix = shared_prefix(
        rows.iter()
            .filter(|r| r.has_turns)
            .map(|r| r.sum.session.as_str()),
    );
    for r in &mut rows {
        r.short = r
            .sum
            .session
            .strip_prefix(&prefix)
            .filter(|s| !s.is_empty())
            .unwrap_or(&r.sum.session)
            .to_string();
    }

    let mut b = String::new();
    let span = match (rows.last(), rows.first()) {
        (Some(a), Some(z)) if !a.sum.started.is_empty() => format!(
            "{} to {}",
            a.sum
                .started
                .get(..16)
                .unwrap_or_default()
                .replace('T', " "),
            z.sum.ended.get(..16).unwrap_or_default().replace('T', " ")
        ),
        _ => String::new(),
    };
    w!(
        b,
        "<div class=\"eyebrow\">opposablethumbs · traces</div><h1>{} sessions</h1><div class=\"meta\"><span>from <b class=\"mono\">{}</b></span>{}{}</div>",
        int(st.tasks),
        esc(&dir.display().to_string()),
        if prefix.is_empty() {
            String::new()
        } else {
            format!(
                "<span>every id starts <b class=\"mono\">{}</b></span>",
                esc(&prefix)
            )
        },
        if span.is_empty() {
            String::new()
        } else {
            format!("<span>{} UTC</span>", esc(&span))
        }
    );
    kpis(&mut b, &st, &traces);
    b.push_str(&sessions_table(&rows, &pal, link));
    b.push_str("<div class=\"cols even\"><div>");
    b.push_str(&tool_chart(&st, &pal));
    b.push_str(&token_chart(&rows, link));
    b.push_str("</div><div>");
    b.push_str(&patterns(&st, &pal, &traces));
    b.push_str(&search_card(&traces, &st, &pal));
    b.push_str("</div></div>");
    Ok(page("traces", &b))
}

fn kpis(b: &mut String, st: &Stats, traces: &[Trace]) {
    let failed: u64 = st.tools.iter().map(|t| t.errors).sum();
    let subagents = traces
        .iter()
        .filter(|t| summarize(t).parent.is_some())
        .count();
    b.push_str("<div class=\"kpis\">");
    let mut sub = plural(st.turns, "turn", "turns");
    if subagents > 0 {
        w!(
            sub,
            " · {}",
            plural(subagents as u64, "subagent", "subagents")
        );
    }
    b.push_str(&kpi("Sessions", &int(st.tasks), &sub, ""));
    b.push_str(&kpi(
        "Tool calls",
        &int(st.tool_calls),
        &format!("{:.1} per turn", st.calls_per_turn),
        "",
    ));
    let fr = ratio(failed, st.tool_calls);
    b.push_str(&kpi(
        "Failed calls",
        &int(failed),
        &if failed > 0 {
            format!("<span class=\"x\">✕ {}</span> of calls", pct(fr))
        } else {
            "none".into()
        },
        "",
    ));
    b.push_str(&kpi(
        "Tokens in",
        &compact(st.tokens_in),
        &format!("{} out", compact(st.tokens_out)),
        "",
    ));
    b.push_str(&kpi(
        "Prompt cache hit",
        &pct(st.cache_hit_rate),
        &format!("{} cached", compact(st.cached)),
        &meter(st.cache_hit_rate),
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
    b.push_str(&kpi(
        "Wall time",
        &human_ms(st.wall_ms),
        &format!("{} in the model", human_ms(st.model_ms)),
        "",
    ));
    b.push_str("</div>");
}

/// Sessions newest first, each subagent right under the session that
/// spawned it, and sessions that never ran a turn folded into one line.
fn sessions_table(rows: &[Row], pal: &Palette, link: &dyn Fn(&str) -> String) -> String {
    let live: Vec<&Row> = rows.iter().filter(|r| r.has_turns).collect();
    let ids: Vec<&str> = live.iter().map(|r| r.sum.session.as_str()).collect();
    let mut ordered: Vec<(&Row, usize)> = Vec::new();
    fn place<'a>(r: &'a Row, depth: usize, live: &[&'a Row], out: &mut Vec<(&'a Row, usize)>) {
        out.push((r, depth));
        let mut kids: Vec<&&Row> = live
            .iter()
            .filter(|k| k.sum.parent.as_deref() == Some(r.sum.session.as_str()))
            .collect();
        kids.sort_by(|a, b| a.sum.started.cmp(&b.sum.started));
        for k in kids {
            if depth < 4 {
                place(k, depth + 1, live, out);
            }
        }
    }
    for r in &live {
        let top = r.sum.parent.as_deref().is_none_or(|p| !ids.contains(&p));
        if top {
            place(r, 0, &live, &mut ordered);
        }
    }
    let mut o = String::from(
        "<table><thead><tr><th>Session</th><th>Started</th><th>Task</th><th>Outcome</th><th>Calls</th><th class=\"num\">Turns</th><th class=\"num\">Failed</th><th class=\"num\">Tokens in</th><th class=\"num\">Cache</th><th class=\"num\">Wall</th></tr></thead><tbody>",
    );
    for (r, depth) in &ordered {
        let s = &r.sum;
        let cr = ratio(s.cached, s.tokens_in);
        let failed = r.steps.iter().filter(|c| c.ok == Some(false)).count();
        w!(
            o,
            "<tr><td{}><a href=\"{}\">{}</a></td><td class=\"mono\">{}</td><td class=\"title\" title=\"{}\">{}</td><td>{}</td><td>{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}<i class=\"mini\"><span style=\"width:{:.0}%\"></span></i></td><td class=\"num\">{}</td></tr>",
            if *depth > 0 {
                format!(
                    " class=\"sub\" style=\"padding-left:{}px\"",
                    10 + 18 * depth
                )
            } else {
                String::new()
            },
            esc(&link(&s.session)),
            esc(&r.short),
            esc(&s.started.get(5..16).unwrap_or(&s.started).replace('T', " ")),
            esc(&s.title),
            esc(&clip(&s.title, 64)),
            outcome(r.last_reason.as_deref().filter(|r| !r.is_empty())),
            mini_ribbon(&r.steps, pal, 48),
            s.turns,
            if failed > 0 {
                format!("<span class=\"fail\">✕ {failed}</span>")
            } else {
                "0".into()
            },
            compact(s.tokens_in),
            pct(cr),
            cr * 100.0,
            human_ms(s.wall_ms)
        );
    }
    o.push_str("</tbody></table>");
    let empty: Vec<&str> = rows
        .iter()
        .filter(|r| !r.has_turns)
        .map(|r| r.sum.session.as_str())
        .collect();
    if !empty.is_empty() {
        let names = empty
            .iter()
            .map(|s| format!("<a href=\"{}\">{}</a>", esc(&link(s)), esc(s)))
            .collect::<Vec<_>>()
            .join(", ");
        w!(
            o,
            "<div class=\"note\">{} opened but never ran a turn: {names}</div>",
            plural(empty.len() as u64, "session", "sessions")
        );
    }
    let mut legend = String::from("<div class=\"legend\">");
    let mut shown: Vec<&str> = Vec::new();
    for r in &live {
        for c in &r.steps {
            if !shown.contains(&c.tool.as_str()) {
                shown.push(&c.tool);
            }
        }
    }
    let mut keys: Vec<(String, &str)> = shown.iter().map(|t| (pal.of(t), *t)).collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(b.1)));
    let mut other = 0;
    for (cls, name) in &keys {
        if cls == "ho" {
            other += 1;
        } else {
            w!(
                legend,
                "<span><i class=\"key {cls}\"></i>{}</span>",
                esc(name)
            );
        }
    }
    if other > 0 {
        w!(
            legend,
            "<span><i class=\"key ho\"></i>{other} other tools</span>"
        );
    }
    legend.push_str("<span><b class=\"g x\">_</b>failed</span></div>");
    card(
        "Sessions",
        "Newest first, subagents under the session that started them. Calls is every call the model made, in order.",
        &format!("{legend}{o}"),
    )
}

fn tool_chart(st: &Stats, pal: &Palette) -> String {
    if st.tools.is_empty() {
        return card("Tools", "No tool calls yet.", "");
    }
    let max = st.tools.iter().map(|t| t.calls).max().unwrap_or(1).max(1) as f64;
    let (wd, left, numw, row) = (560.0, 120.0, 196.0, 26.0);
    // Room after the longest bar for its count before the number columns.
    let plot = wd - left - numw - 36.0;
    let h = row * st.tools.len() as f64 + 22.0;
    let mut s =
        format!("<svg viewBox=\"0 0 {wd} {h}\" role=\"img\" aria-label=\"Calls per tool\">");
    w!(
        s,
        "<text x=\"{}\" y=\"11\" text-anchor=\"end\">failed</text><text x=\"{}\" y=\"11\" text-anchor=\"end\">mean</text><text x=\"{wd}\" y=\"11\" text-anchor=\"end\">max</text>",
        wd - 104.0,
        wd - 50.0
    );
    for (i, t) in st.tools.iter().enumerate() {
        let y = 22.0 + row * i as f64;
        let bw = (t.calls as f64 / max * plot).max(2.0);
        let fw = t.errors as f64 / max * plot;
        w!(
            s,
            "<g class=\"row\"><title>{}: {} calls, {} failed ({}), mean {}, max {}</title><rect class=\"hit\" x=\"0\" y=\"{y}\" width=\"{wd}\" height=\"{row}\" rx=\"3\"/>",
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
        // Calls that worked in the tool's hue, then the failed ones in red
        // after a surface gap, so the failure share reads off the bar.
        if t.errors > 0 && fw >= 3.0 && bw - fw >= 3.0 {
            s.push_str(&bar_h(
                left,
                y + 7.0,
                bw - fw - 1.0,
                12.0,
                &pal.of(&t.tool),
                false,
            ));
            s.push_str(&bar_h(
                left + bw - fw + 1.0,
                y + 7.0,
                fw - 1.0,
                12.0,
                "cx",
                true,
            ));
        } else {
            let cls = if t.errors == t.calls && t.errors > 0 {
                "cx".to_string()
            } else {
                pal.of(&t.tool)
            };
            s.push_str(&bar_h(left, y + 7.0, bw, 12.0, &cls, true));
        }
        w!(
            s,
            "<text x=\"{:.1}\" y=\"{}\" class=\"lbl tick\">{}</text>",
            left + bw + 6.0,
            y + 17.0,
            t.calls
        );
        w!(
            s,
            "<text x=\"{}\" y=\"{}\" text-anchor=\"end\" class=\"tick{}\">{}</text>",
            wd - 104.0,
            y + 17.0,
            if t.errors > 0 { " xx" } else { "" },
            if t.errors > 0 {
                format!("✕ {} · {}", t.errors, pct(t.error_rate))
            } else {
                "0".into()
            }
        );
        w!(
            s,
            "<text x=\"{}\" y=\"{}\" text-anchor=\"end\" class=\"tick lbl\">{}</text><text x=\"{wd}\" y=\"{}\" text-anchor=\"end\" class=\"tick\">{}</text></g>",
            wd - 50.0,
            y + 17.0,
            human_ms(t.mean_ms.round() as u64),
            y + 17.0,
            human_ms(t.max_ms)
        );
    }
    s.push_str("</svg>");
    card(
        "Tools",
        "Calls per tool across every session; the red end of a bar is the calls that failed.",
        &s,
    )
}

fn tool_chip(pal: &Palette, name: &str) -> String {
    format!(
        "<span class=\"t\"><i class=\"sw {}\"></i>{}</span>",
        pal.of(name),
        esc(name)
    )
}

fn patterns(st: &Stats, pal: &Palette, traces: &[Trace]) -> String {
    let mut o = String::from("<div class=\"patterns\">");
    let arrow = "<span class=\"arrow\">→</span>";
    let section = |o: &mut String, title: &str, items: Vec<(u64, String)>| {
        if items.is_empty() {
            return;
        }
        w!(o, "<h4>{}</h4><div class=\"chips\">", esc(title));
        for (n, text) in items {
            w!(
                o,
                "<div class=\"chip\"><span class=\"c\">{n}×</span>{text}</div>"
            );
        }
        o.push_str("</div>");
    };
    let mut ends: Vec<(String, u64)> = Vec::new();
    for t in traces {
        for tu in turns(t) {
            let r = tu.reason.unwrap_or_else(|| "unfinished".into());
            match ends.iter_mut().find(|(n, _)| *n == r) {
                Some((_, k)) => *k += 1,
                None => ends.push((r, 1)),
            }
        }
    }
    ends.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    section(
        &mut o,
        "How turns ended",
        ends.iter()
            .map(|(r, n)| (*n, outcome(Some(r.as_str()).filter(|r| *r != "unfinished"))))
            .collect(),
    );
    section(
        &mut o,
        "Common call sequences",
        st.ngrams
            .iter()
            .map(|g| {
                (
                    g.count,
                    g.tools
                        .iter()
                        .map(|t| tool_chip(pal, t))
                        .collect::<Vec<_>>()
                        .join(arrow),
                )
            })
            .collect(),
    );
    section(
        &mut o,
        "After a failure, the next call",
        st.retries
            .iter()
            .map(|r| {
                (
                    r.count,
                    format!(
                        "{} <span class=\"x\">✕</span>{arrow}{}{}",
                        tool_chip(pal, &r.failed),
                        tool_chip(pal, &r.next),
                        if r.failed == r.next {
                            " <span class=\"step\">retry</span>"
                        } else {
                            ""
                        }
                    ),
                )
            })
            .collect(),
    );
    o.push_str("</div>");
    if o == "<div class=\"patterns\"></div>" {
        o = "<div class=\"note\">No repeated patterns yet.</div>".into();
    }
    card("Patterns", "What the agent does again and again.", &o)
}

fn token_chart(rows: &[Row], link: &dyn Fn(&str) -> String) -> String {
    let mut ranked: Vec<&Row> = rows.iter().filter(|r| r.sum.tokens_in > 0).collect();
    if ranked.is_empty() {
        return card("Tokens per session", "No model calls yet.", "");
    }
    ranked.sort_by_key(|r| std::cmp::Reverse(r.sum.tokens_in));
    let more = ranked.len().saturating_sub(TOKEN_ROWS);
    ranked.truncate(TOKEN_ROWS);
    let max = ranked[0].sum.tokens_in.max(1) as f64;
    let (wd, left, right, row) = (560.0, 150.0, 56.0, 24.0);
    let plot = wd - left - right;
    let h = row * ranked.len() as f64 + 4.0;
    let mut s = format!(
        "<svg viewBox=\"0 0 {wd} {h}\" role=\"img\" aria-label=\"Prompt tokens per session, cached and fresh\">"
    );
    for (i, r) in ranked.iter().enumerate() {
        let y = row * i as f64;
        let sum = &r.sum;
        let cached = sum.cached.min(sum.tokens_in);
        let cw = cached as f64 / max * plot;
        let tw = (sum.tokens_in as f64 / max * plot).max(2.0);
        w!(
            s,
            "<a href=\"{}\"><g class=\"row\"><title>{}: {} prompt tokens, {} cached ({}), {} out</title><rect class=\"hit\" x=\"0\" y=\"{y}\" width=\"{wd}\" height=\"{row}\" rx=\"3\"/>",
            esc(&link(&sum.session)),
            esc(&sum.session),
            int(sum.tokens_in),
            int(cached),
            pct(ratio(cached, sum.tokens_in)),
            int(sum.tokens_out)
        );
        w!(
            s,
            "<text x=\"{}\" y=\"{}\" text-anchor=\"end\" class=\"lbl\">{}</text>",
            left - 10.0,
            y + 16.0,
            esc(&clip(&r.short, 24))
        );
        let fresh = sum.tokens_in - cached;
        if cached > 0 && fresh > 0 && cw >= 2.0 && tw - cw >= 3.0 {
            s.push_str(&bar_h(left, y + 6.0, cw - 1.0, 12.0, "cc", false));
            s.push_str(&bar_h(
                left + cw + 1.0,
                y + 6.0,
                tw - cw - 1.0,
                12.0,
                "cm",
                true,
            ));
        } else {
            let cls = if fresh == 0 { "cc" } else { "cm" };
            s.push_str(&bar_h(left, y + 6.0, tw, 12.0, cls, true));
        }
        w!(
            s,
            "<text x=\"{:.1}\" y=\"{}\" class=\"lbl tick\">{}</text></g></a>",
            left + tw + 6.0,
            y + 16.0,
            compact(sum.tokens_in)
        );
    }
    s.push_str("</svg>");
    let note = if more > 0 {
        format!("<div class=\"note\">{more} smaller sessions not drawn.</div>")
    } else {
        String::new()
    };
    card(
        "Tokens per session",
        "Prompt tokens each session sent, and how much of that the cache served.",
        &format!(
            "<div class=\"legend\"><span><i class=\"key cc\"></i>cached</span><span><i class=\"key cm\"></i>fresh</span></div>{s}{note}"
        ),
    )
}

fn search_card(traces: &[Trace], st: &Stats, pal: &Palette) -> String {
    let mut searches: Vec<(String, String, Vec<String>, Vec<String>)> = Vec::new();
    for t in traces {
        let cs = calls(t);
        for e in &t.events {
            if let EventKind::ToolSearched {
                looking_for, found, ..
            } = &e.kind
            {
                let used: Vec<String> = found
                    .iter()
                    .filter(|f| cs.iter().any(|c| c.seq > e.seq && &&c.tool == f))
                    .cloned()
                    .collect();
                searches.push((t.session.clone(), looking_for.clone(), found.clone(), used));
            }
        }
    }
    if searches.is_empty() {
        return card(
            "Tool search",
            "No session searched for a tool. Runs with tools.start = \"search\" show here.",
            "",
        );
    }
    let mut o = format!(
        "<div class=\"legend\"><span>{}</span><span>{} found a tool the session then called ({})</span></div><table class=\"tools\"><thead><tr><th>Looking for</th><th class=\"num\">Found</th><th>Used</th></tr></thead><tbody>",
        plural(st.searches, "search", "searches"),
        st.search_hits,
        pct(st.search_hit_rate)
    );
    for (session, q, found, used) in searches.iter().take(SEARCH_ROWS) {
        w!(
            o,
            "<tr><td class=\"title\" title=\"{}: {}\">“{}”</td><td class=\"num\">{}</td><td>{}</td></tr>",
            esc(session),
            esc(q),
            esc(&clip(q, 48)),
            found.len(),
            if used.is_empty() {
                "<span class=\"fail\">✕ none</span>".to_string()
            } else {
                used.iter()
                    .map(|u| tool_chip(pal, u))
                    .collect::<Vec<_>>()
                    .join(" ")
            }
        );
    }
    o.push_str("</tbody></table>");
    if !st.searched_unused.is_empty() {
        let names: Vec<String> = st
            .searched_unused
            .iter()
            .map(|c| format!("{} {}×", esc(&c.name), c.count))
            .collect();
        w!(
            o,
            "<div class=\"note\">Found but never called: {}</div>",
            names.join(", ")
        );
    }
    card(
        "Tool search",
        "What sessions searched for, and whether they used what came back.",
        &o,
    )
}

/// The prefix every id shares, cut back to its last `-`, `_` or `.` so a
/// name never loses half a word: a bench run's `ot-20261204-221859-`.
/// Empty for fewer than two ids or a prefix too short to be worth taking.
fn shared_prefix<'a>(ids: impl Iterator<Item = &'a str>) -> String {
    let ids: Vec<&str> = ids.collect();
    let [first, rest @ ..] = ids.as_slice() else {
        return String::new();
    };
    if rest.is_empty() {
        return String::new();
    }
    let mut n = first.len();
    for id in rest {
        n = n.min(
            first
                .bytes()
                .zip(id.bytes())
                .take_while(|(a, b)| a == b)
                .count(),
        );
    }
    let cut = first[..n].rfind(['-', '_', '.']).map_or(0, |i| i + 1);
    if cut < 6 {
        String::new()
    } else {
        first[..cut].to_string()
    }
}
