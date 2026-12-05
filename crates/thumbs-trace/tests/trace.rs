use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Host, ToolCx, ToolResult};
use thumbs_proto::{Event, EventKind, Seq, SessionId, SessionInfo, ToolSource, ToolSpec};
use thumbs_trace::synth::{SAMPLE, Writer, write_sample};
use thumbs_trace::*;

/// A fresh, empty directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "thumbs-trace-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sample() -> TempDir {
    let d = TempDir::new();
    write_sample(d.path());
    d
}

#[test]
fn loads_every_traced_kind() {
    let d = sample();
    let t = load(d.path(), SAMPLE).unwrap();
    assert_eq!(
        t.skipped, 0,
        "session.opened with a duplicate parent key must still load"
    );
    let kinds: HashSet<&str> = t.events.iter().map(|e| e.kind.name()).collect();
    for k in [
        "session.opened",
        "turn.started",
        "turn.ended",
        "model.called",
        "message",
        "ask",
        "tool.called",
        "tool.returned",
        "tool.searched",
        "tools.changed",
        "inbox.received",
        "job.started",
        "job.finished",
        "agent.spawned",
        "error",
    ] {
        assert!(kinds.contains(k), "sample is missing {k}");
    }
    let sub = load(d.path(), "fix-parser.bench").unwrap();
    assert!(
        matches!(&sub.events[0].kind, EventKind::SessionOpened { parent: Some(p), .. } if p == SAMPLE)
    );
    assert_eq!(sub.events[0].parent, None);
}

#[test]
fn skips_torn_lines_and_reads_blobs() {
    let d = TempDir::new();
    let mut w = Writer::new(d.path(), "s", "2026-12-04T10:00:00Z");
    let r = w.blob("hello payload");
    w.emit(None, EventKind::Ask { text: "?".into() });
    let path = w.finish();
    let mut body = std::fs::read_to_string(&path).unwrap();
    body.push_str("{\"seq\":2,\"parent\":1,\"s\":\"s\",\"at\":\"2026");
    std::fs::write(&path, body).unwrap();
    let t = load(d.path(), "s").unwrap();
    assert_eq!((t.events.len(), t.skipped), (1, 1));
    assert_eq!(blob(d.path(), &r).as_deref(), Some("hello payload"));
    assert_eq!(blob(d.path(), "blob:../s.jsonl"), None);
    assert!(load(d.path(), "missing").is_err());
}

#[test]
fn list_is_newest_first() {
    let d = sample();
    let l = list(d.path());
    assert_eq!(l.len(), 6);
    assert_eq!(l[0].session, SAMPLE, "its last event is the latest");
    assert!(l.windows(2).all(|w| w[0].ended >= w[1].ended));
    assert_eq!(l.last().unwrap().session, "task-01");
    let fp = l.iter().find(|s| s.session == SAMPLE).unwrap();
    assert_eq!((fp.turns, fp.tool_calls, fp.model_calls), (2, 10, 14));
    assert_eq!(fp.model, "gemma-4-e4b");
    assert!(fp.title.starts_with("The tests in src/parse.rs"));
    assert!(render_list(&l).contains("task-03"));
}

#[test]
fn why_walks_a_call_back_to_the_user_message() {
    let d = sample();
    let t = load(d.path(), SAMPLE).unwrap();
    let edit_after_steer = calls(&t).into_iter().find(|c| c.call_id == "c6").unwrap();
    let chain = why(&t, edit_after_steer.seq).unwrap();
    assert!(matches!(
        &chain[0].kind,
        EventKind::InboxReceived { urgent: true, .. }
    ));
    assert_eq!(chain.last().unwrap().seq, edit_after_steer.seq);
    for pair in chain.windows(2) {
        assert_eq!(pair[1].parent, Some(pair[0].seq));
    }
    let text = render_why(&chain);
    assert!(text.lines().next().unwrap().contains("URGENT"));
    assert!(text.contains("call edit@1"));
    assert!(why(&t, 9999).is_err());
}

#[test]
fn why_survives_a_parent_cycle() {
    let mk = |seq: Seq, parent: Seq| Event {
        seq,
        parent: Some(parent),
        session: "c".into(),
        at: "2026-12-04T10:00:00.000Z".into(),
        kind: EventKind::TurnStarted {},
    };
    let t = Trace::new("c", vec![mk(1, 2), mk(2, 1)]);
    assert_eq!(why(&t, 1).unwrap().len(), 2);
    assert_eq!(render_tree(&t), "");
}

#[test]
fn show_tree_and_at() {
    let d = sample();
    let t = load(d.path(), SAMPLE).unwrap();
    let tree = render_tree(&t);
    assert_eq!(
        tree.lines().filter(|l| !l.is_empty()).count(),
        t.events.len()
    );
    assert!(
        tree.lines()
            .next()
            .unwrap()
            .starts_with("#1 session opened")
    );
    assert!(
        tree.contains("├ #") && tree.contains("└ #"),
        "forks are drawn with guides"
    );

    let c3 = calls(&t).into_iter().find(|c| c.call_id == "c3").unwrap();
    let at = render_at(&t, c3.seq, 2).unwrap();
    assert!(at.contains(&format!("> #{}", c3.seq)));
    assert!(at.contains("parent: #"));
    assert!(at.contains("child:  #"));
    assert!(at.contains("args: {\"command\":\"cargo test parse\"}"));
    assert_eq!(at.lines().take_while(|l| !l.is_empty()).count(), 5);
}

#[test]
fn calls_pair_results() {
    let d = sample();
    let t = load(d.path(), SAMPLE).unwrap();
    let cs = calls(&t);
    let names: Vec<&str> = cs.iter().map(|c| c.tool.as_str()).collect();
    assert_eq!(
        names,
        [
            "tool_search",
            "read",
            "bash",
            "read",
            "edit",
            "edit",
            "bash",
            "tool_search",
            "agent_spawn",
            "tool_put"
        ]
    );
    assert_eq!(cs[2].ok, Some(false));
    assert_eq!(cs[2].ms, 4200);
    assert!(cs.iter().all(|c| c.returned_seq.is_some()));
    assert!(render_calls(&cs).contains("FAIL"));
    assert!(
        render_calls(&cs).contains("bash@1 {\"command\":\"cargo test parse\"}  -> "),
        "a failure carries its error"
    );
}

#[test]
fn stats_for_one_session() {
    let d = sample();
    let t = load(d.path(), SAMPLE).unwrap();
    let s = stats(std::slice::from_ref(&t));
    assert_eq!(
        (s.sessions, s.tasks, s.turns, s.tool_calls, s.model_calls),
        (1, 1, 2, 10, 14)
    );
    assert_eq!(s.calls_per_turn, 5.0);
    assert_eq!(s.errors, 2, "one failed bash and one error event");
    let (tin, cached) = t.events.iter().fold((0, 0), |acc, e| match &e.kind {
        EventKind::ModelCalled {
            tokens_in, cached, ..
        } => (acc.0 + tokens_in, acc.1 + cached),
        _ => acc,
    });
    assert_eq!((s.tokens_in, s.cached), (tin, cached));
    assert!((s.cache_hit_rate - cached as f64 / tin as f64).abs() < 1e-9);
    assert_eq!((s.searches, s.search_hits), (2, 2));
    let unused: Vec<&str> = s.searched_unused.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(unused, ["criterion_compare", "write"]);
    assert_eq!(s.retries.len(), 1);
    assert_eq!(
        (s.retries[0].failed.as_str(), s.retries[0].next.as_str()),
        ("bash", "read")
    );
    let bash = s.tools.iter().find(|t| t.tool == "bash").unwrap();
    assert_eq!(
        (bash.calls, bash.errors, bash.total_ms, bash.max_ms),
        (2, 1, 8100, 4200)
    );
    assert_eq!(bash.error_rate, 0.5);
}

#[test]
fn stats_across_a_directory() {
    let d = sample();
    let s = stats(&load_all(d.path()));
    assert_eq!((s.sessions, s.tasks, s.turns), (6, 6, 7));
    assert_eq!(s.tool_calls, 10 + 1 + 4 + 6 + 6 + 4);
    let top = &s.ngrams[0];
    assert_eq!(
        (top.tools.join(">"), top.count),
        ("edit>bash".to_string(), 5)
    );
    assert!(
        s.ngrams
            .iter()
            .all(|g| (2..=3).contains(&g.tools.len()) && g.count > 1)
    );
    assert!(
        s.retries
            .iter()
            .any(|r| r.failed == "edit" && r.next == "edit")
    );
    assert_eq!((s.searches, s.search_hits), (3, 3));
    assert!(s.searched_unused.iter().any(|c| c.name == "patch"));
    let text = render_stats(&s);
    for want in [
        "calls/turn",
        "cache hit",
        "common sequences",
        "after a failure",
        "searched but unused",
        "edit > bash",
    ] {
        assert!(text.contains(want), "stats text lacks {want}:\n{text}");
    }
    let json = serde_json::to_value(&s).unwrap();
    assert!(json["tools"].is_array());
}

#[test]
fn search_text_regex_and_filters() {
    let d = sample();
    let q = |text: &str| TraceQuery {
        text: text.into(),
        ..Default::default()
    };

    let hits = search(d.path(), &q("UNKNOWNUNIT")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        (hits[0].session.as_str(), hits[0].kind.as_str()),
        (SAMPLE, "tool.returned")
    );
    assert!(hits[0].snippet.contains("UnknownUnit"));

    assert!(
        search(
            d.path(),
            &TraceQuery {
                case_sensitive: true,
                ..q("UNKNOWNUNIT")
            }
        )
        .unwrap()
        .is_empty()
    );

    let re = TraceQuery {
        regex: true,
        ..q(r"cargo (test|bench)")
    };
    let sessions: HashSet<String> = search(d.path(), &re)
        .unwrap()
        .into_iter()
        .map(|h| h.session)
        .collect();
    assert_eq!(
        sessions,
        HashSet::from([SAMPLE.to_string(), "fix-parser.bench".to_string()])
    );

    let kinds = TraceQuery {
        kinds: vec!["error".into()],
        ..Default::default()
    };
    let hits = search(d.path(), &kinds).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("503"));

    let tool = TraceQuery {
        tool: Some("bash".into()),
        session: Some(SAMPLE.into()),
        ..Default::default()
    };
    assert_eq!(search(d.path(), &tool).unwrap().len(), 4);

    let found = TraceQuery {
        tool: Some("criterion_compare".into()),
        ..Default::default()
    };
    assert_eq!(search(d.path(), &found).unwrap()[0].kind, "tool.searched");

    let window = TraceQuery {
        since: Some("2026-12-04T15:00:00Z".into()),
        until: Some("2026-12-04T16:00:00Z".into()),
        ..Default::default()
    };
    let hits = search(d.path(), &window).unwrap();
    assert!(!hits.is_empty() && hits.iter().all(|h| h.session == "task-02"));

    assert_eq!(
        search(
            d.path(),
            &TraceQuery {
                limit: 3,
                ..Default::default()
            }
        )
        .unwrap()
        .len(),
        3
    );
    assert!(
        search(
            d.path(),
            &TraceQuery {
                regex: true,
                ..q("(")
            }
        )
        .is_err()
    );
    assert!(render_hits(&search(d.path(), &q("503")).unwrap()).contains("#"));
}

#[test]
fn search_inside_payloads() {
    let d = sample();
    let plain = TraceQuery {
        text: "Duration::from_millis".into(),
        ..Default::default()
    };
    let deep = TraceQuery {
        in_payloads: true,
        ..plain.clone()
    };
    let shallow = search(d.path(), &plain).unwrap();
    let hits = search(d.path(), &deep).unwrap();
    assert!(hits.len() > shallow.len());
    assert!(hits.iter().any(|h| h.field.as_deref() == Some("output")));
}

#[test]
fn session_html_is_self_contained_and_scriptless() {
    let d = sample();
    let html = render_session_html(d.path(), SAMPLE).unwrap();
    assert!(html.starts_with("<!doctype html>"));
    assert!(!html.to_lowercase().contains("<script"));
    assert!(!html.contains(" onclick=") && !html.contains(" onload="));
    assert!(
        html.matches("<svg").count() >= 3,
        "timeline, tokens and ribbon"
    );
    for want in [
        "Timeline",
        "Prompt tokens per model call",
        "Tool sequence",
        "Conversation",
        "Causal tree",
        "<details class=\"call\"",
        "<title>",
        "Prompt cache hit",
        "✕ failed",
        "fix-parser.bench.html",
    ] {
        assert!(html.contains(want), "session page lacks {want}");
    }
    assert!(!html.contains("unreadable"));
    let tricky = TempDir::new();
    let mut w = Writer::new(tricky.path(), "x", "2026-12-04T10:00:00Z");
    let root = w.emit(
        None,
        EventKind::InboxReceived {
            from: "user".into(),
            text: "<script>alert(1)</script>".into(),
            urgent: false,
        },
    );
    w.emit(Some(root), EventKind::TurnStarted {});
    w.finish();
    let html = render_session_html(tricky.path(), "x").unwrap();
    assert!(!html.contains("<script"));
    assert!(html.contains("&lt;script&gt;"));
}

#[test]
fn index_html_lists_sessions() {
    let d = sample();
    let html = render_index_html(d.path()).unwrap();
    assert!(!html.to_lowercase().contains("<script"));
    assert!(html.contains("<svg"));
    for id in [
        "fix-parser.html",
        "task-01.html",
        "Common call sequences",
        "Search hit",
    ] {
        assert!(html.contains(id), "index lacks {id}");
    }
    let routed = render_index_html_with(d.path(), &|s| format!("/trace/{s}")).unwrap();
    assert!(routed.contains("href=\"/trace/task-02\""));
    assert!(render_index_html(&d.path().join("nope")).is_err());
}

struct FakeHost(PathBuf);

#[async_trait]
impl Host for FakeHost {
    async fn invoke(&self, _: &ToolCx, _: &str, _: Value) -> ToolResult {
        ToolResult::err("not in this test")
    }
    fn emit(&self, _: &SessionId, _: Option<Seq>, _: EventKind) -> Seq {
        0
    }
    async fn spawn_agent(
        &self,
        _: &SessionId,
        _: &str,
        _: &str,
        _: Option<Value>,
    ) -> anyhow::Result<SessionId> {
        anyhow::bail!("not in this test")
    }
    async fn send(&self, _: &SessionId, _: &str, _: &str) -> anyhow::Result<()> {
        anyhow::bail!("not in this test")
    }
    fn sessions(&self) -> Vec<SessionInfo> {
        Vec::new()
    }
    fn tools(&self) -> Vec<ToolSpec> {
        Vec::new()
    }
    async fn put_tool(&self, _: ToolSpec, _: ToolSource) -> anyhow::Result<u32> {
        anyhow::bail!("not in this test")
    }
    fn trace_dir(&self) -> PathBuf {
        self.0.clone()
    }
}

async fn run(dir: &Path, name: &str, input: Value) -> ToolResult {
    let tool = tools().into_iter().find(|t| t.spec().name == name).unwrap();
    let cx = ToolCx {
        session: SAMPLE.into(),
        cwd: dir.to_path_buf(),
        call_seq: 10_000,
        host: Arc::new(FakeHost(dir.to_path_buf())),
        cancel: tokio_util::sync::CancellationToken::new(),
    };
    tool.call(cx, input).await
}

#[tokio::test]
async fn tools_read_the_hosts_traces() {
    let d = sample();
    let names: Vec<String> = tools().iter().map(|t| t.spec().name).collect();
    assert_eq!(
        names,
        [
            "trace_list",
            "trace_search",
            "trace_show",
            "trace_why",
            "trace_stats"
        ]
    );
    for t in tools() {
        let spec = t.spec();
        assert_eq!(spec.input_schema["type"], "object");
        assert!(!spec.description.is_empty());
    }

    let r = run(d.path(), "trace_list", json!({})).await;
    assert!(r.ok && r.content.contains("task-04"));

    let r = run(
        d.path(),
        "trace_search",
        json!({"query": "503", "kind": "error"}),
    )
    .await;
    assert!(r.ok && r.content.contains("fix-parser #"), "{}", r.content);

    let r = run(d.path(), "trace_search", json!({"query": "zzzz-nothing"})).await;
    assert!(r.content.starts_with("nothing found."), "{}", r.content);
    let r = run(
        d.path(),
        "trace_search",
        json!({"query": "*", "kind": "tool.called"}),
    )
    .await;
    assert!(r.content.contains("call bash@1"), "* means every event");

    let r = run(d.path(), "trace_show", json!({})).await;
    assert!(
        r.ok && r.content.starts_with(&format!("session {SAMPLE} ")),
        "defaults to a summary of the calling session: {}",
        r.content
    );
    assert!(r.content.contains("FAIL: "), "{}", r.content);
    assert!(r.content.contains("\nturn 2 "), "{}", r.content);

    let r = run(d.path(), "trace_show", json!({"tree": true})).await;
    assert!(r.ok && r.content.starts_with("#1 session opened"));

    let r = run(
        d.path(),
        "trace_search",
        json!({"query": "cargo test", "session": "all"}),
    )
    .await;
    assert!(
        r.content
            .starts_with(&format!("(you are session {SAMPLE})"))
    );
    assert!(!r.content.contains("blob:"), "{}", r.content);
    let r = run(d.path(), "trace_search", json!({"query": "Smoke task"})).await;
    assert!(
        r.content.starts_with("nothing found."),
        "own session only by default"
    );

    let r = run(d.path(), "trace_why", json!({"tool": "bash"})).await;
    assert!(
        r.ok && r.content.starts_with("bash was called 2 times"),
        "{}",
        r.content
    );
    assert!(r.content.contains("result: FAILED"), "{}", r.content);
    assert!(
        r.content.contains("earlier calls this turn:"),
        "{}",
        r.content
    );
    let r = run(d.path(), "trace_why", json!({"tool": "nope"})).await;
    assert!(r.ok && r.content.contains("never called nope"));

    let r = run(d.path(), "trace_show", json!({"at": 5, "around": 1})).await;
    assert!(r.ok && r.content.contains("> #5"));
    let c = calls(&load(d.path(), SAMPLE).unwrap())[2].clone();
    let r = run(d.path(), "trace_show", json!({"at": c.returned_seq})).await;
    assert!(r.content.contains("full output:"), "{}", r.content);

    let r = run(
        d.path(),
        "trace_show",
        json!({"calls": true, "session": "task-01"}),
    )
    .await;
    assert_eq!(r.content.lines().count(), 4);

    let seq = load(d.path(), SAMPLE)
        .unwrap()
        .events
        .iter()
        .find(|e| e.kind.name() == "tools.changed")
        .unwrap()
        .seq;
    let r = run(d.path(), "trace_why", json!({"seq": seq})).await;
    assert!(
        r.ok && r.content.starts_with("event: #") && r.content.contains("inbox from user"),
        "{}",
        r.content
    );

    let r = run(d.path(), "trace_why", json!({})).await;
    assert!(!r.ok);

    let r = run(d.path(), "trace_stats", json!({})).await;
    assert!(
        r.ok && r
            .content
            .starts_with(&format!("session {SAMPLE}\nsessions 1")),
        "{}",
        r.content
    );
    let r = run(d.path(), "trace_stats", json!({"session": "self"})).await;
    assert!(r.content.starts_with(&format!("session {SAMPLE}\n")));
    let r = run(d.path(), "trace_stats", json!({"session": "all"})).await;
    assert!(r.ok && r.content.starts_with("all sessions\nsessions 6"));

    let r = run(d.path(), "trace_stats", json!({"session": "nope"})).await;
    assert!(!r.ok);
}

/// A session shaped the way thumbs-core really writes one: `turn.ended`
/// parented on the turn's last step, an urgent message as a new root in
/// the middle of the turn with an interrupted model call, and a call made
/// through `tool_call` as a child of that call.
fn real_shape(dir: &Path) {
    let mut w = Writer::new(dir, "real", "2026-12-04T10:00:00.000Z");
    w.emit(
        None,
        EventKind::SessionOpened {
            cwd: "/tmp/x".into(),
            model: "gemma-4-e4b".into(),
            prompt_hash: "p".into(),
            tools_hash: "t".into(),
            config: json!({"tools": {"start": "search"}}),
            parent: None,
        },
    );
    let ask = w.emit(
        None,
        EventKind::InboxReceived {
            from: "user".into(),
            text: "find gamma".into(),
            urgent: false,
        },
    );
    let turn = w.emit(Some(ask), EventKind::TurnStarted {});
    let m = w.model(turn, 500, 0, 80, 2000, "tool_calls", "");
    let s = w.called(m, "s1", "tool_search", r#"{"looking_for":"grep"}"#);
    w.emit(
        Some(s),
        EventKind::ToolSearched {
            looking_for: "grep".into(),
            goal: String::new(),
            domains: vec![],
            searcher: "lexical".into(),
            found: vec!["grep".into(), "find".into()],
        },
    );
    let sr = w.returned(s, "s1", "tool_search", true, 1, "found grep, find");
    let cut = w.model(sr, 0, 0, 0, 0, "interrupted", "");
    let steer = w.emit(
        None,
        EventKind::InboxReceived {
            from: "user".into(),
            text: "only look in b.txt".into(),
            urgent: true,
        },
    );
    let m = w.model(steer, 900, 500, 60, 1500, "tool_calls", "");
    let tc = w.called(m, "c1", "tool_call", r#"{"name":"grep","input":{}}"#);
    let g = w.called(tc, "c1.call", "grep", r#"{"pattern":"gamma"}"#);
    w.returned(g, "c1.call", "grep", false, 3, "no such file b.txt");
    let tr = w.returned(tc, "c1", "tool_call", false, 4, "no such file b.txt");
    let m = w.model(tr, 1000, 900, 20, 800, "stop", "no gamma");
    let said = w.emit(
        Some(m),
        EventKind::Message {
            role: "assistant".into(),
            text: "b.txt doesn't exist".into(),
            from: None,
        },
    );
    w.emit(
        Some(said),
        EventKind::TurnEnded {
            reason: "done".into(),
            ms: 4400,
            steps: 3,
            tokens_in: 2400,
            tokens_out: 160,
            cached: 1400,
        },
    );
    let _ = cut;
    w.finish();
}

#[test]
fn turns_follow_trace_order_not_parents() {
    let d = TempDir::new();
    real_shape(d.path());
    let t = load(d.path(), "real").unwrap();
    let tus = turns(&t);
    assert_eq!(tus.len(), 1);
    let tu = &tus[0];
    assert_eq!(tu.reason.as_deref(), Some("done"));
    assert_eq!(
        (tu.opener.as_str(), tu.opener_from.as_str()),
        ("find gamma", "user")
    );
    assert_eq!(
        (tu.model_calls, tu.calls, tu.failed, tu.steers),
        (4, 3, 2, 1)
    );
    assert_eq!(tu.answer, "b.txt doesn't exist");
    assert_eq!(
        tu.tool_ms,
        1 + 4,
        "a nested call's time is inside its caller's"
    );
    let last = t.events.last().unwrap().seq;
    assert!(tu.contains(&t, last));
}

#[test]
fn nested_calls_know_their_caller() {
    let d = TempDir::new();
    real_shape(d.path());
    let t = load(d.path(), "real").unwrap();
    let cs = calls(&t);
    let grep = cs.iter().find(|c| c.tool == "grep").unwrap();
    let tc = cs.iter().find(|c| c.tool == "tool_call").unwrap();
    assert_eq!(grep.via.as_deref(), Some("tool_call"));
    assert_eq!(grep.caller, Some(tc.seq));
    let steps: Vec<String> = model_steps(&cs).iter().map(|c| c.tool.clone()).collect();
    assert_eq!(
        steps,
        ["tool_search", "grep"],
        "tool_call counts as what it ran"
    );
    let st = stats(std::slice::from_ref(&t));
    assert_eq!((st.searches, st.search_hits), (1, 1));
    assert_eq!(st.retries.len(), 0, "the failure was the last step");
}

#[test]
fn summary_and_explain_read_like_answers() {
    let d = TempDir::new();
    real_shape(d.path());
    let t = load(d.path(), "real").unwrap();
    let s = render_summary(&t);
    assert!(s.starts_with("session real  model gemma-4-e4b"), "{s}");
    assert!(
        s.contains("1 turn, 4 model calls, 3 tool calls (2 failed)"),
        "{s}"
    );
    assert!(s.contains("call grep (via tool_call)"), "{s}");
    assert!(s.contains("FAIL: no such file b.txt"), "{s}");
    assert!(
        s.contains("search \"grep\" found 2 tools (grep, find), used: grep"),
        "{s}"
    );
    assert!(
        s.contains("urgent message from user: only look in b.txt"),
        "{s}"
    );
    assert!(s.contains("model call interrupted"), "{s}");
    assert!(s.contains("answer: b.txt doesn't exist"), "{s}");

    let grep = calls(&t).into_iter().find(|c| c.tool == "grep").unwrap();
    let e = explain(&t, grep.seq).unwrap();
    assert!(
        e.starts_with(&format!("event: #{} call grep@1", grep.seq)),
        "{e}"
    );
    assert!(e.contains("because of: #"), "{e}");
    assert!(e.contains("URGENT from user: only look in b.txt"), "{e}");
    assert!(
        e.contains("result: FAILED after 3ms: no such file b.txt"),
        "{e}"
    );
    assert!(e.contains("called through: tool_call"), "{e}");
    assert!(
        e.contains("earlier calls this turn: tool_search, tool_call"),
        "{e}"
    );

    let tree = render_tree(&t);
    assert!(
        tree.contains("\n#3 turn started\n#4 model"),
        "a run of single children stays in one column: {tree}"
    );
    assert!(
        tree.contains("\n\n#"),
        "the urgent message starts its own tree: {tree}"
    );
}

#[test]
fn long_why_chains_fold_the_middle() {
    let d = TempDir::new();
    let mut w = Writer::new(d.path(), "long", "2026-12-04T10:00:00.000Z");
    let ask = w.emit(
        None,
        EventKind::InboxReceived {
            from: "user".into(),
            text: "go".into(),
            urgent: false,
        },
    );
    let mut cur = w.emit(Some(ask), EventKind::TurnStarted {});
    for i in 0..6 {
        let m = w.model(cur, 100, 0, 10, 100, "tool_calls", "");
        let id = format!("c{i}");
        let c = w.called(m, &id, "bash", "{}");
        cur = w.returned(c, &id, "bash", i % 2 == 0, 5, "out");
    }
    w.finish();
    let t = load(d.path(), "long").unwrap();
    let chain = why(&t, cur).unwrap();
    assert_eq!(chain.len(), 2 + 18);
    let text = render_why(&chain);
    assert_eq!(text.lines().count(), 2 + 1 + 5, "{text}");
    assert!(
        text.contains("… 13 steps: 5 model calls, 4 tool calls (bash, bash FAIL, bash, bash FAIL)"),
        "{text}"
    );
}

#[test]
fn session_page_draws_the_real_shape() {
    let d = TempDir::new();
    real_shape(d.path());
    let html = render_session_html(d.path(), "real").unwrap();
    for want in [
        "Turns</h2>",
        "Where the time went",
        "until first token",
        "urgent message",
        "interrupted",
        "→ grep",
        "calls it made",
        "<span class=\"used\">",
        "class=\"g\">├ </span>",
        "prefers-color-scheme:dark",
        "✓ done",
    ] {
        assert!(html.contains(want), "session page lacks {want}");
    }
    assert!(
        !html.contains("running"),
        "a finished turn never reads as running"
    );
    assert!(!html.to_lowercase().contains("<script"));
    assert!(
        !html.contains("fill=\"#"),
        "marks take their colors from CSS variables"
    );
}

#[test]
fn index_folds_empty_sessions_and_nests_subagents() {
    let d = sample();
    let mut w = Writer::new(d.path(), "idle", "2026-12-04T09:00:00.000Z");
    w.emit(
        None,
        EventKind::SessionOpened {
            cwd: "/".into(),
            model: "m".into(),
            prompt_hash: "p".into(),
            tools_hash: "t".into(),
            config: Value::Null,
            parent: None,
        },
    );
    w.finish();
    let html = render_index_html(d.path()).unwrap();
    assert!(html.contains("opened but never ran a turn: <a href=\"idle.html\">idle</a>"));
    assert!(
        html.contains("class=\"sub\""),
        "the bench subagent sits under its parent"
    );
    for want in [
        "How turns ended",
        "Tokens per session",
        "Tool search",
        "class=\"rib\"",
    ] {
        assert!(html.contains(want), "index lacks {want}");
    }
}

#[test]
fn index_names_sessions_without_the_run_prefix() {
    let d = TempDir::new();
    for task in ["python-dominoes", "rust-grep"] {
        let mut w = Writer::new(
            d.path(),
            &format!("ot-20261204-221859-{task}"),
            "2026-12-04T10:00:00.000Z",
        );
        let ask = w.emit(
            None,
            EventKind::InboxReceived {
                from: "user".into(),
                text: task.into(),
                urgent: false,
            },
        );
        w.emit(Some(ask), EventKind::TurnStarted {});
        w.finish();
    }
    let html = render_index_html(d.path()).unwrap();
    assert!(html.contains("every id starts <b class=\"mono\">ot-20261204-221859-</b>"));
    assert!(html.contains("href=\"ot-20261204-221859-rust-grep.html\">rust-grep</a>"));
}
