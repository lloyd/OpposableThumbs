//! Synthetic traces that exercise every traced event kind, for tests and
//! demos in any crate that reads traces.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::json;
use thumbs_proto::{Event, EventKind, Seq, to_line};

use crate::time::{format_ms, parse_ms};

/// Writes one session's trace and blobs, advancing a fake clock as it goes.
pub struct Writer {
    dir: PathBuf,
    session: String,
    seq: Seq,
    now: i64,
    events: Vec<Event>,
}

impl Writer {
    pub fn new(dir: &Path, session: &str, start: &str) -> Self {
        Writer {
            dir: dir.to_path_buf(),
            session: session.into(),
            seq: 0,
            now: parse_ms(start).expect("start is RFC 3339"),
            events: Vec::new(),
        }
    }

    /// The seq of the newest event, which is what the node parents
    /// `turn.ended` on.
    pub fn last(&self) -> Seq {
        self.seq
    }

    /// Moves the clock forward.
    pub fn wait(&mut self, ms: u64) -> &mut Self {
        self.now += ms as i64;
        self
    }

    pub fn emit(&mut self, parent: Option<Seq>, kind: EventKind) -> Seq {
        self.seq += 1;
        self.events.push(Event {
            seq: self.seq,
            parent,
            session: self.session.clone(),
            at: format_ms(self.now),
            kind,
        });
        self.seq
    }

    /// Stores `body` in the blob store and returns its ref.  The name is a
    /// stable 64-hex digest of the body; readers never verify it, so a
    /// non-cryptographic one keeps this free of a hashing dependency.
    pub fn blob(&self, body: &str) -> String {
        let hex: String = (0..4u64)
            .map(|i| format!("{:016x}", fnv(body.as_bytes(), i)))
            .collect();
        let dir = self.dir.join("blobs");
        fs::create_dir_all(&dir).expect("blob dir");
        fs::write(dir.join(&hex), body).expect("blob write");
        format!("blob:{hex}")
    }

    /// A model call that took `ms` and ended now, as the node records it.
    // The arguments are the event's own fields in order, which reads better
    // at the call sites than a struct literal per call.
    #[allow(clippy::too_many_arguments)]
    pub fn model(
        &mut self,
        parent: Seq,
        tin: u64,
        cached: u64,
        tout: u64,
        ms: u64,
        finish: &str,
        said: &str,
    ) -> Seq {
        self.wait(ms);
        let req = self.blob(&format!("{{\"messages\":\"...{tin} tokens...\"}}"));
        let resp = self.blob(
            &json!({"text": said, "tool_calls": [], "usage": {"prompt": tin, "completion": tout, "cached": cached}, "finish": finish})
                .to_string(),
        );
        self.emit(
            Some(parent),
            EventKind::ModelCalled {
                model: "gemma-4-e4b".into(),
                req,
                resp,
                tokens_in: tin,
                tokens_out: tout,
                cached,
                ms,
                ttft_ms: ms / 5,
                finish: finish.into(),
            },
        )
    }

    /// A tool call and its result, returning the `tool.called` seq.
    #[allow(clippy::too_many_arguments)]
    pub fn tool(
        &mut self,
        parent: Seq,
        id: &str,
        tool: &str,
        args: &str,
        ok: bool,
        ms: u64,
        out: &str,
    ) -> Seq {
        let called = self.called(parent, id, tool, args);
        self.wait(ms);
        self.returned(called, id, tool, ok, ms, out);
        called
    }

    /// A `tool.called` with no result yet, for calls whose children come first.
    pub fn called(&mut self, parent: Seq, id: &str, tool: &str, args: &str) -> Seq {
        self.wait(15);
        let input = self.blob(args);
        self.emit(
            Some(parent),
            EventKind::ToolCalled {
                call_id: id.into(),
                tool: tool.into(),
                version: 1,
                args: args.into(),
                input,
            },
        )
    }

    pub fn returned(
        &mut self,
        called: Seq,
        id: &str,
        tool: &str,
        ok: bool,
        ms: u64,
        out: &str,
    ) -> Seq {
        let output = self.blob(out);
        self.emit(
            Some(called),
            EventKind::ToolReturned {
                call_id: id.into(),
                tool: tool.into(),
                ok,
                ms,
                preview: out.chars().take(200).collect(),
                output,
                bytes: out.len() as u64,
                effect: String::new(),
            },
        )
    }

    pub fn finish(self) -> PathBuf {
        fs::create_dir_all(&self.dir).expect("trace dir");
        let path = self.dir.join(format!("{}.jsonl", self.session));
        let body: String = self.events.iter().map(|e| to_line(e) + "\n").collect();
        fs::write(&path, body).expect("trace write");
        path
    }
}

fn fnv(bytes: &[u8], seed: u64) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn opened(w: &mut Writer, parent: Option<&str>) -> Seq {
    w.emit(
        None,
        EventKind::SessionOpened {
            cwd: "/work/parser".into(),
            model: "gemma-4-e4b".into(),
            prompt_hash: "3f9a1c07".into(),
            tools_hash: "b2e4d915".into(),
            config: json!({"tools": {"start": "search", "scope": "turn", "loading": "inline"}}),
            parent: parent.map(str::to_string),
        },
    )
}

fn user(w: &mut Writer, text: &str, urgent: bool) -> Seq {
    w.emit(
        None,
        EventKind::InboxReceived {
            from: "user".into(),
            text: text.into(),
            urgent,
        },
    )
}

/// The session id of the rich sample [`write_sample`] writes.
pub const SAMPLE: &str = "fix-parser";

/// Writes a rich two-turn session that uses every traced event kind, a
/// subagent session it spawns, and a few small bench-style sessions.
/// Returns the session ids written.
pub fn write_sample(dir: &Path) -> Vec<String> {
    let mut w = Writer::new(dir, SAMPLE, "2026-12-04T19:30:00.000Z");
    opened(&mut w, None);
    w.wait(400);
    let ask = user(
        &mut w,
        "The tests in src/parse.rs started failing after yesterday's change. Find out why and fix it.",
        false,
    );
    let turn = w.emit(Some(ask), EventKind::TurnStarted {});

    let m = w.model(turn, 1840, 0, 64, 2100, "tool_calls", "");
    let c = w.called(m, "c1", "tool_search", r#"{"looking_for":"read and edit source files","goal":"fix failing parser tests","domains":[]}"#);
    w.emit(
        Some(c),
        EventKind::ToolSearched {
            looking_for: "read and edit source files".into(),
            goal: "fix failing parser tests".into(),
            domains: vec![],
            searcher: "lexical".into(),
            found: vec!["read".into(), "edit".into(), "write".into()],
        },
    );
    w.wait(12);
    w.returned(
        c,
        "c1",
        "tool_search",
        true,
        12,
        "found read, edit, write (schemas attached)",
    );

    let m = w.model(turn, 2310, 1840, 41, 900, "tool_calls", "");
    w.tool(m, "c2", "read", r#"{"path":"src/parse.rs"}"#, true, 9, "pub fn parse_duration(s: &str) -> Result<Duration, ParseError> {\n    let (num, unit) = s.split_at(s.len() - 1);\n    ...");
    let m = w.model(turn, 3920, 2310, 38, 1100, "tool_calls", "");
    w.tool(m, "c3", "bash", r#"{"command":"cargo test parse"}"#, false, 4200, "test parse::ms_suffix ... FAILED\nthread 'parse::ms_suffix' panicked: called `Result::unwrap()` on an `Err` value: UnknownUnit('s')\nexit 101");
    let m = w.model(turn, 4380, 3920, 52, 1300, "tool_calls", "");
    w.tool(m, "c4", "read", r#"{"path":"tests/parse.rs","range":"40-80"}"#, true, 7, "#[test]\nfn ms_suffix() {\n    assert_eq!(parse_duration(\"250ms\").unwrap(), Duration::from_millis(250));\n}");
    let m = w.model(turn, 4790, 4380, 120, 2600, "tool_calls", "");
    w.tool(
        m,
        "c5",
        "edit",
        r#"{"path":"src/parse.rs","old":"s.split_at(s.len() - 1)","new":"split_unit(s)"}"#,
        true,
        11,
        "replaced 1 occurrence",
    );

    w.wait(300);
    let steer = user(
        &mut w,
        "Keep the old error message text, other tools grep for it.",
        true,
    );
    let m = w.model(steer, 4930, 4790, 9, 450, "cancelled", "");
    let m = w.model(m, 5010, 4790, 88, 1900, "tool_calls", "");
    w.tool(
        m,
        "c6",
        "edit",
        r#"{"path":"src/parse.rs","old":"\"unit not recognised\"","new":"\"unknown unit\""}"#,
        true,
        10,
        "replaced 1 occurrence",
    );
    let m = w.model(turn, 5190, 5010, 31, 800, "tool_calls", "");
    w.tool(
        m,
        "c7",
        "bash",
        r#"{"command":"cargo test parse"}"#,
        true,
        3900,
        "running 14 tests\n..............\ntest result: ok. 14 passed; 0 failed",
    );
    let said = "Fixed. `parse_duration` split off only the last character, so `250ms` read as unit `s`. It now splits at the first letter, and the error text is unchanged. All 14 parser tests pass.";
    let m = w.model(turn, 5420, 5190, 74, 1600, "stop", said);
    w.emit(
        Some(m),
        EventKind::Message {
            role: "assistant".into(),
            text: said.into(),
            from: None,
        },
    );
    w.wait(5);
    w.emit(
        Some(w.last()),
        EventKind::TurnEnded {
            reason: "done".into(),
            ms: 24_600,
            steps: 9,
            tokens_in: 39_790,
            tokens_out: 517,
            cached: 34_530,
        },
    );

    w.wait(42_000);
    let ask = user(
        &mut w,
        "Nice. Can you also check the benchmarks didn't regress?",
        false,
    );
    let turn = w.emit(Some(ask), EventKind::TurnStarted {});
    let m = w.model(turn, 5610, 5420, 58, 1200, "tool_calls", "");
    let c = w.called(m, "c8", "tool_search", r#"{"looking_for":"run cargo benchmarks and compare","goal":"check for regressions","domains":["crates.io"]}"#);
    w.emit(
        Some(c),
        EventKind::ToolSearched {
            looking_for: "run cargo benchmarks and compare".into(),
            goal: "check for regressions".into(),
            domains: vec!["crates.io".into()],
            searcher: "lexical".into(),
            found: vec!["agent_spawn".into(), "criterion_compare".into()],
        },
    );
    w.wait(9);
    w.returned(
        c,
        "c8",
        "tool_search",
        true,
        9,
        "found agent_spawn, criterion_compare",
    );
    let m = w.model(turn, 5980, 5610, 66, 1000, "tool_calls", "");
    let spawn = w.called(
        m,
        "c9",
        "agent_spawn",
        r#"{"name":"bench","task":"run cargo bench for parse and report changes over 5%"}"#,
    );
    w.wait(40);
    w.emit(
        Some(spawn),
        EventKind::AgentSpawned {
            name: "bench".into(),
            session: "fix-parser.bench".into(),
        },
    );
    let job = w.emit(
        Some(spawn),
        EventKind::JobStarted {
            job: "j1".into(),
            tool: "agent_spawn".into(),
        },
    );
    w.wait(5);
    w.returned(
        spawn,
        "c9",
        "agent_spawn",
        true,
        45,
        "started agent bench as job j1",
    );
    let m = w.model(turn, 6120, 5980, 22, 700, "tool_calls", "");
    w.tool(
        m,
        "c10",
        "tool_put",
        r#"{"name":"flamegraph","source":{"type":"command","command":"cargo flamegraph"}}"#,
        true,
        30,
        "flamegraph@1 registered",
    );
    let last = w.events.last().map(|e| e.seq).unwrap_or(m);
    w.emit(
        Some(last),
        EventKind::ToolsChanged {
            name: "flamegraph".into(),
            version: 1,
            change: "added".into(),
        },
    );
    w.wait(2000);
    w.emit(
        Some(turn),
        EventKind::Error {
            message: "model endpoint returned 503; retrying in 2s".into(),
        },
    );
    w.wait(2000);
    let m = w.model(turn, 6200, 6120, 35, 900, "stop", "");
    w.emit(Some(m), EventKind::Ask { text: "Benchmarks are running in a subagent. Want a flamegraph too? It takes about five minutes.".into() });
    w.wait(31_000);
    let fin = w.emit(
        Some(job),
        EventKind::JobFinished {
            job: "j1".into(),
            ok: true,
        },
    );
    let inbox = w.emit(
        Some(fin),
        EventKind::InboxReceived {
            from: "agent:bench".into(),
            text: "parse_duration: 41.2ns -> 39.8ns (-3.4%), within noise. No regressions.".into(),
            urgent: false,
        },
    );
    let said = "Benchmarks are fine: parse_duration went from 41.2ns to 39.8ns, within noise.";
    let m = w.model(inbox, 6390, 6200, 29, 800, "stop", said);
    w.emit(
        Some(m),
        EventKind::Message {
            role: "assistant".into(),
            text: said.into(),
            from: None,
        },
    );
    w.emit(
        Some(w.last()),
        EventKind::TurnEnded {
            reason: "done".into(),
            ms: 40_100,
            steps: 6,
            tokens_in: 36_320,
            tokens_out: 210,
            cached: 35_330,
        },
    );
    w.finish();

    let mut b = Writer::new(dir, "fix-parser.bench", "2026-12-04T19:31:13.000Z");
    opened(&mut b, Some(SAMPLE));
    let ask = b.emit(
        None,
        EventKind::InboxReceived {
            from: "agent:fix-parser".into(),
            text: "run cargo bench for parse and report changes over 5%".into(),
            urgent: false,
        },
    );
    let turn = b.emit(Some(ask), EventKind::TurnStarted {});
    let m = b.model(turn, 900, 0, 30, 800, "tool_calls", "");
    b.tool(
        m,
        "b1",
        "bash",
        r#"{"command":"cargo bench --bench parse"}"#,
        true,
        27_000,
        "parse_duration  time: [39.6 ns 39.8 ns 40.1 ns]  change: -3.4%",
    );
    let m = b.model(turn, 1300, 900, 40, 700, "stop", "");
    b.emit(
        Some(m),
        EventKind::Message {
            role: "assistant".into(),
            text: "parse_duration: 41.2ns -> 39.8ns (-3.4%), within noise. No regressions.".into(),
            from: None,
        },
    );
    b.emit(
        Some(b.last()),
        EventKind::TurnEnded {
            reason: "done".into(),
            ms: 28_600,
            steps: 2,
            tokens_in: 2200,
            tokens_out: 70,
            cached: 900,
        },
    );
    b.finish();

    let mut ids = vec![SAMPLE.to_string(), "fix-parser.bench".to_string()];
    let plans: [&[(&str, bool)]; 4] = [
        &[
            ("read", true),
            ("bash", false),
            ("edit", true),
            ("bash", true),
        ],
        &[
            ("tool_search", true),
            ("read", true),
            ("read", true),
            ("edit", false),
            ("edit", true),
            ("bash", true),
        ],
        &[
            ("read", true),
            ("edit", true),
            ("bash", false),
            ("read", true),
            ("edit", true),
            ("bash", true),
        ],
        &[
            ("bash", true),
            ("read", true),
            ("write", true),
            ("bash", true),
        ],
    ];
    for (i, plan) in plans.iter().enumerate() {
        let id = format!("task-{:02}", i + 1);
        let mut t = Writer::new(dir, &id, &format!("2026-12-04T1{}:00:00.000Z", i + 4));
        opened(&mut t, None);
        let ask = user(
            &mut t,
            &format!("Smoke task {}: make the failing test pass.", i + 1),
            false,
        );
        let turn = t.emit(Some(ask), EventKind::TurnStarted {});
        let mut cached = 0;
        for (j, (tool, ok)) in plan.iter().enumerate() {
            let tin = 1500 + 400 * j as u64;
            let m = t.model(
                turn,
                tin,
                cached,
                40,
                700 + 150 * j as u64,
                "tool_calls",
                "",
            );
            cached = tin;
            if *tool == "tool_search" {
                let c = t.called(
                    m,
                    &format!("t{j}"),
                    tool,
                    r#"{"looking_for":"patch a file"}"#,
                );
                t.emit(
                    Some(c),
                    EventKind::ToolSearched {
                        looking_for: "patch a file".into(),
                        goal: "make the test pass".into(),
                        domains: vec![],
                        searcher: "lexical".into(),
                        found: vec!["edit".into(), "patch".into()],
                    },
                );
                t.returned(c, &format!("t{j}"), tool, true, 8, "found edit, patch");
            } else {
                let out = if *ok { "ok" } else { "error: exit 1" };
                t.tool(
                    m,
                    &format!("t{j}"),
                    tool,
                    r#"{"path":"src/lib.rs"}"#,
                    *ok,
                    20 + 300 * (j as u64 % 3),
                    out,
                );
            }
        }
        let m = t.model(
            turn,
            1500 + 400 * plan.len() as u64,
            cached,
            30,
            600,
            "stop",
            "done",
        );
        t.emit(
            Some(m),
            EventKind::Message {
                role: "assistant".into(),
                text: "Done, the test passes.".into(),
                from: None,
            },
        );
        t.emit(
            Some(t.last()),
            EventKind::TurnEnded {
                reason: "done".into(),
                ms: 9000,
                steps: plan.len() as u32 + 1,
                tokens_in: 0,
                tokens_out: 0,
                cached: 0,
            },
        );
        t.finish();
        ids.push(id);
    }
    ids
}
