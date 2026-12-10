//! How long things took: a session's events as timed spans (turns, model
//! calls, tool calls, the requests under them, researchers out), and the
//! roll-ups the Sessions view shows.  Built from the same events as the
//! chat, as they arrive, so a replay draws the same waterfall as a live run.

use thumbs_proto::EventKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanKind {
    Turn,
    Model,
    Tool,
    Http,
    /// A researcher (or any agent) out on its own, from spawn to report.
    Agent,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub kind: SpanKind,
    /// The tool, the model or the request line.
    pub label: String,
    /// Milliseconds from the session's first event.
    pub start: i64,
    /// None while it's still running.
    pub ms: Option<u64>,
    pub ok: bool,
    /// 0 for a turn, 1 for what the turn did, 2 for a tool's requests.
    pub depth: u8,
    /// Which turn it belongs to, counted from 0; a span before any turn is 0.
    pub turn: usize,
    /// A model call's tokens: in, out, and how many of in the cache served.
    pub tokens: [u64; 3],
    /// What a hover shows beyond the bar: a model call's first token and
    /// finish, a request's status and size, a tool's input.
    pub detail: Vec<(&'static str, String)>,
}

impl Span {
    pub fn end(&self) -> Option<i64> {
        self.ms.map(|ms| self.start + ms as i64)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Timeline {
    pub spans: Vec<Span>,
    /// The first event's time, as milliseconds since the epoch.
    pub origin: Option<i64>,
    /// The newest event's time, relative to `origin`.
    pub last: i64,
    turns: usize,
    open_turn: Option<usize>,
    open_tools: Vec<(String, usize)>,
    open_agents: Vec<(String, usize)>,
}

/// A tool's calls, added up.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolStat {
    pub name: String,
    pub calls: usize,
    pub total_ms: u64,
    pub median_ms: u64,
    pub errors: usize,
}

/// A session or a turn, added up.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rollup {
    pub wall_ms: u64,
    pub model_ms: u64,
    pub tool_ms: u64,
    pub model_calls: usize,
    pub tool_calls: usize,
    pub requests: usize,
    pub errors: usize,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cached: u64,
}

impl Timeline {
    /// Takes in one event at `at` (RFC 3339, UTC).
    pub fn apply(&mut self, kind: &EventKind, at: &str) {
        let Some(abs) = epoch_ms(at) else {
            return;
        };
        let origin = *self.origin.get_or_insert(abs);
        let t = abs - origin;
        self.last = self.last.max(t);
        match kind {
            EventKind::TurnStarted {} => {
                // Counted first, so the turn's own span is in it, not the last.
                self.turns += 1;
                self.open_turn = Some(self.push(SpanKind::Turn, "turn".into(), t, None, 0));
            }
            EventKind::TurnEnded { reason, ms, .. } => {
                if let Some(n) = self.open_turn.take() {
                    let s = &mut self.spans[n];
                    s.ms = Some((*ms).max((t - s.start).max(0) as u64));
                    s.ok = reason != "error";
                }
                // A turn that ends leaves nothing of its own running.
                for (_, n) in std::mem::take(&mut self.open_tools) {
                    let s = &mut self.spans[n];
                    s.ms = Some((t - s.start).max(0) as u64);
                }
            }
            EventKind::ModelCalled {
                model,
                ms,
                tokens_in,
                tokens_out,
                cached,
                ttft_ms,
                finish,
                ..
            } => {
                let start = t - *ms as i64;
                let n = self.push(SpanKind::Model, model.clone(), start, Some(*ms), 1);
                let s = &mut self.spans[n];
                s.tokens = [*tokens_in, *tokens_out, *cached];
                if *ttft_ms > 0 {
                    s.detail.push(("first token", format!("{ttft_ms} ms")));
                }
                if !finish.is_empty() {
                    s.detail.push(("stopped for", finish.replace('_', " ")));
                }
            }
            EventKind::ToolCalled {
                call_id,
                tool,
                args,
                ..
            } => {
                let n = self.push(SpanKind::Tool, tool.clone(), t, None, 1);
                let args = args.trim();
                if !args.is_empty() && args != "{}" {
                    self.spans[n].detail.push(("input", args.to_string()));
                }
                self.open_tools.push((call_id.clone(), n));
            }
            EventKind::ToolReturned {
                call_id,
                tool,
                ok,
                ms,
                ..
            } => match self.open_tools.iter().position(|(id, _)| id == call_id) {
                Some(i) => {
                    let (_, n) = self.open_tools.remove(i);
                    let s = &mut self.spans[n];
                    s.ms = Some(*ms);
                    s.ok = *ok;
                }
                None => {
                    let n = self.push(SpanKind::Tool, tool.clone(), t - *ms as i64, Some(*ms), 1);
                    self.spans[n].ok = *ok;
                }
            },
            EventKind::ScriptStep { what, text, .. } if what == "http" => {
                let ms = request_ms(text).unwrap_or(0);
                let n = self.push(
                    SpanKind::Http,
                    request_label(text),
                    t - ms as i64,
                    Some(ms),
                    2,
                );
                self.spans[n].ok = request_ok(text);
                if let Some(b) = request_bytes(text) {
                    self.spans[n].detail.push(("size", bytes(b)));
                }
            }
            EventKind::AgentSpawned { name, session } => {
                let n = self.push(SpanKind::Agent, name.clone(), t, None, 1);
                self.spans[n].detail.push(("session", session.to_string()));
                self.open_agents.push((format!("agent:{name}"), n));
            }
            EventKind::InboxReceived { from, .. } => {
                if let Some(i) = self.open_agents.iter().position(|(f, _)| f == from) {
                    let (_, n) = self.open_agents.remove(i);
                    let s = &mut self.spans[n];
                    s.ms = Some((t - s.start).max(0) as u64);
                }
            }
            _ => {}
        }
    }

    fn push(
        &mut self,
        kind: SpanKind,
        label: String,
        start: i64,
        ms: Option<u64>,
        depth: u8,
    ) -> usize {
        self.spans.push(Span {
            kind,
            label,
            start,
            ms,
            ok: true,
            depth,
            turn: self.turns.saturating_sub(1),
            tokens: [0; 3],
            detail: Vec::new(),
        });
        self.spans.len() - 1
    }

    pub fn turns(&self) -> usize {
        self.turns
    }

    /// The spans of one turn, a run of turns, or the whole session.
    pub fn of_turn(&self, scope: impl Into<Scope>) -> Vec<&Span> {
        let scope = scope.into();
        self.spans
            .iter()
            .filter(|s| match scope {
                Scope::All => true,
                Scope::Turns(a, b) => (a..b).contains(&s.turn),
            })
            .collect()
    }

    /// Adds up spans: wall time from the first start to the last end, a
    /// running span counting up to the newest event.
    pub fn rollup(&self, turn: impl Into<Scope>) -> Rollup {
        let spans = self.of_turn(turn);
        let mut r = Rollup::default();
        let (mut first, mut end) = (i64::MAX, i64::MIN);
        for s in &spans {
            first = first.min(s.start);
            end = end.max(s.end().unwrap_or(self.last));
            let ms = s.ms.unwrap_or(0);
            match s.kind {
                SpanKind::Model => {
                    r.model_calls += 1;
                    r.model_ms += ms;
                    r.tokens_in += s.tokens[0];
                    r.tokens_out += s.tokens[1];
                    r.cached += s.tokens[2];
                }
                SpanKind::Tool => {
                    r.tool_calls += 1;
                    r.tool_ms += ms;
                    r.errors += usize::from(!s.ok);
                }
                SpanKind::Http => {
                    r.requests += 1;
                    r.errors += usize::from(!s.ok);
                }
                SpanKind::Turn | SpanKind::Agent => {}
            }
        }
        if first <= end && first != i64::MAX {
            r.wall_ms = (end - first) as u64;
        }
        r
    }

    /// Each tool's calls, slowest total first.
    pub fn tool_stats(&self, turn: impl Into<Scope>) -> Vec<ToolStat> {
        let mut by: std::collections::BTreeMap<&str, Vec<&Span>> = Default::default();
        for s in self.of_turn(turn) {
            if s.kind == SpanKind::Tool && s.ms.is_some() {
                by.entry(s.label.as_str()).or_default().push(s);
            }
        }
        let mut out: Vec<ToolStat> = by
            .into_iter()
            .map(|(name, spans)| {
                let mut ms: Vec<u64> = spans.iter().filter_map(|s| s.ms).collect();
                ms.sort_unstable();
                ToolStat {
                    name: name.to_string(),
                    calls: spans.len(),
                    total_ms: ms.iter().sum(),
                    median_ms: ms[ms.len() / 2],
                    errors: spans.iter().filter(|s| !s.ok).count(),
                }
            })
            .collect();
        out.sort_by(|a, b| b.total_ms.cmp(&a.total_ms).then(a.name.cmp(&b.name)));
        out
    }
}

/// Which turns a waterfall or a roll-up covers: all of them, or turns
/// `a..b`, one turn or the turns of one goal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scope {
    All,
    Turns(usize, usize),
}

impl From<Option<usize>> for Scope {
    fn from(turn: Option<usize>) -> Scope {
        match turn {
            Some(t) => Scope::Turns(t, t + 1),
            None => Scope::All,
        }
    }
}

/// `2026-12-07T19:51:41.567Z` as milliseconds since the epoch.
pub fn epoch_ms(at: &str) -> Option<i64> {
    let (date, time) = at.split_once('T')?;
    let mut d = date.split('-');
    let y: i64 = d.next()?.parse().ok()?;
    let m: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    let num = |r: std::ops::Range<usize>| time.get(r)?.parse::<i64>().ok();
    let secs = num(0..2)? * 3600 + num(3..5)? * 60 + num(6..8)?;
    let frac = match time.as_bytes().get(8) {
        Some(b'.') => {
            let digits: String = time[9..].chars().take_while(char::is_ascii_digit).collect();
            let three = format!("{digits:0<3}");
            three[..3].parse::<i64>().ok()?
        }
        _ => 0,
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((days * 86_400 + secs) * 1000 + frac)
}

/// The milliseconds in `GET host/path -> 200  640ms  44665B`.
fn request_ms(text: &str) -> Option<u64> {
    text.split_whitespace()
        .find_map(|w| w.strip_suffix("ms")?.parse().ok())
}

/// The request line without its numbers: `GET host/path -> 200`.
fn request_label(text: &str) -> String {
    match text.find("  ") {
        Some(i) => text[..i].to_string(),
        None => text.to_string(),
    }
}

/// The body's size from `... 640ms  44665B`.
fn request_bytes(text: &str) -> Option<u64> {
    text.split_whitespace()
        .find_map(|w| w.strip_suffix('B')?.parse().ok())
}

/// 44665 as 43.6 KB.
pub fn bytes(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.1} KB", n as f64 / 1024.0),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}

/// A request label's parts: method, host, path, status.
pub fn request_parts(label: &str) -> (&str, &str, &str, Option<&str>) {
    let (line, status) = match label.split_once(" -> ") {
        Some((l, s)) => (l, Some(s.trim())),
        None => (label, None),
    };
    let (method, url) = line.split_once(' ').unwrap_or(("", line));
    let url = url.trim();
    let url = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let (host, path) = match url.find('/') {
        Some(i) => (&url[..i], &url[i..]),
        None => (url, "/"),
    };
    (method, host, path, status)
}

fn request_ok(text: &str) -> bool {
    let status = text
        .split_once("-> ")
        .and_then(|(_, r)| r.split_whitespace().next())
        .and_then(|s| s.parse::<u16>().ok());
    status.is_none_or(|s| s < 400)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: i64) -> String {
        format!("2026-12-07T19:51:{:02}.{:03}Z", ms / 1000, ms % 1000)
    }

    #[test]
    fn times_read_to_the_millisecond() {
        assert_eq!(epoch_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(epoch_ms("1970-01-02T00:00:01.5Z"), Some(86_401_500));
        assert_eq!(
            epoch_ms("2026-12-07T19:51:41.567Z"),
            Some(1_796_673_101_567)
        );
        assert_eq!(epoch_ms("nope"), None);
    }

    #[test]
    fn a_turn_becomes_a_waterfall_and_adds_up() {
        let mut t = Timeline::default();
        let call = |id: &str, tool: &str| EventKind::ToolCalled {
            call_id: id.into(),
            tool: tool.into(),
            version: 1,
            args: String::new(),
            input: String::new(),
        };
        let ret = |id: &str, tool: &str, ms: u64, ok: bool| EventKind::ToolReturned {
            call_id: id.into(),
            tool: tool.into(),
            ok,
            ms,
            preview: String::new(),
            output: String::new(),
            bytes: 0,
            effect: String::new(),
        };
        let model = |ms: u64| EventKind::ModelCalled {
            model: "haiku".into(),
            req: String::new(),
            resp: String::new(),
            tokens_in: 10,
            tokens_out: 2,
            cached: 0,
            ms,
            ttft_ms: 0,
            finish: "tool_use".into(),
        };
        let http = |text: &str| EventKind::ScriptStep {
            what: "http".into(),
            text: text.into(),
            body: None,
        };
        t.apply(&EventKind::TurnStarted {}, &at(1000));
        t.apply(&model(900), &at(1900));
        t.apply(&call("a", "adapter_test"), &at(1910));
        t.apply(
            &http("GET api.github.com/users/lloyd/events/public -> 200  640ms  44665B"),
            &at(2560),
        );
        t.apply(&ret("a", "adapter_test", 660, true), &at(2570));
        t.apply(&call("b", "adapter_test"), &at(2600));
        t.apply(&ret("b", "adapter_test", 100, false), &at(2700));
        t.apply(&model(300), &at(3000));
        t.apply(
            &EventKind::TurnEnded {
                reason: "done".into(),
                ms: 2000,
                steps: 2,
                tokens_in: 0,
                tokens_out: 0,
                cached: 0,
            },
            &at(3000),
        );
        let kinds: Vec<(SpanKind, i64, Option<u64>, u8)> = t
            .spans
            .iter()
            .map(|s| (s.kind, s.start, s.ms, s.depth))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (SpanKind::Turn, 0, Some(2000), 0),
                (SpanKind::Model, 0, Some(900), 1),
                (SpanKind::Tool, 910, Some(660), 1),
                (SpanKind::Http, 920, Some(640), 2),
                (SpanKind::Tool, 1600, Some(100), 1),
                (SpanKind::Model, 1700, Some(300), 1),
            ]
        );
        assert_eq!(
            t.spans[3].label,
            "GET api.github.com/users/lloyd/events/public -> 200"
        );
        let r = t.rollup(None);
        assert_eq!(
            r,
            Rollup {
                wall_ms: 2000,
                model_ms: 1200,
                tool_ms: 760,
                model_calls: 2,
                tool_calls: 2,
                requests: 1,
                errors: 1,
                tokens_in: 20,
                tokens_out: 4,
                cached: 0,
            }
        );
        assert_eq!(
            t.tool_stats(Some(0)),
            vec![ToolStat {
                name: "adapter_test".into(),
                calls: 2,
                total_ms: 760,
                median_ms: 660,
                errors: 1,
            }]
        );
    }

    #[test]
    fn a_turn_span_belongs_to_its_own_turn() {
        let mut t = Timeline::default();
        let end = || EventKind::TurnEnded {
            reason: "done".into(),
            ms: 0,
            steps: 1,
            tokens_in: 0,
            tokens_out: 0,
            cached: 0,
        };
        t.apply(&EventKind::TurnStarted {}, &at(1000));
        t.apply(&end(), &at(2000));
        t.apply(&EventKind::TurnStarted {}, &at(30_000));
        t.apply(&end(), &at(46_000));
        let turns: Vec<usize> = t.spans.iter().map(|s| s.turn).collect();
        assert_eq!(turns, vec![0, 1]);
        // The first turn's waterfall ends where the first turn does.
        assert_eq!(t.rollup(Some(0)).wall_ms, 1000);
    }

    #[test]
    fn a_request_label_splits_into_its_parts() {
        assert_eq!(
            request_parts("GET api.github.com/users/lloyd/events/public -> 200"),
            (
                "GET",
                "api.github.com",
                "/users/lloyd/events/public",
                Some("200")
            )
        );
        assert_eq!(bytes(44_665), "43.6 KB");
    }

    #[test]
    fn a_researcher_is_out_from_its_spawn_to_its_report() {
        let mut t = Timeline::default();
        t.apply(
            &EventKind::AgentSpawned {
                name: "research_club".into(),
                session: "main.research_club".into(),
            },
            &at(1000),
        );
        assert_eq!(t.spans[0].ms, None);
        t.apply(
            &EventKind::InboxReceived {
                from: "agent:research_club".into(),
                text: "done".into(),
                urgent: false,
            },
            &at(41_000),
        );
        assert_eq!(
            (t.spans[0].kind, t.spans[0].ms),
            (SpanKind::Agent, Some(40_000))
        );
    }
}
