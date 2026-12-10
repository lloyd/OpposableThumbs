use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_script::{Budget, HostFns, Limit, ScriptError, run};
use tokio_util::sync::CancellationToken;

/// `echo` returns its input, `delay {ms, v}` returns `v` after `ms`, `never`
/// never answers, `fail` fails.  `dropped` counts calls dropped unfinished.
#[derive(Default)]
struct Stub {
    calls: AtomicUsize,
    dropped: Arc<AtomicUsize>,
}

struct Guard(Arc<AtomicUsize>, bool);
impl Drop for Guard {
    fn drop(&mut self) {
        if !self.1 {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[async_trait]
impl HostFns for Stub {
    async fn call(&self, name: &str, args: Json) -> Result<Json, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut guard = Guard(self.dropped.clone(), false);
        let r = match name {
            "echo" | "http.send" | "log" => Ok(args),
            "delay" => {
                tokio::time::sleep(Duration::from_millis(args["ms"].as_u64().unwrap_or(0))).await;
                Ok(args["v"].clone())
            }
            "never" => std::future::pending().await,
            "fail" => Err(format!("failed: {}", args)),
            _ => Err(format!("no host function {name}")),
        };
        guard.1 = true;
        r
    }
}

async fn go(src: &str, budget: Budget) -> (Result<thumbs_script::Run, ScriptError>, Arc<Stub>) {
    let stub = Arc::new(Stub::default());
    let r = run(
        src,
        json!({"who": "test"}),
        stub.clone(),
        budget,
        CancellationToken::new(),
    )
    .await;
    (r, stub)
}

async fn value(src: &str) -> Json {
    match go(src, Budget::default()).await.0 {
        Ok(r) => r.value,
        Err(e) => panic!("{src}: {e}"),
    }
}

#[tokio::test]
async fn returns_json_shaped_values() {
    assert_eq!(
        value("return {a = 1, b = {1, 2, 3}, c = json.array(), d = 'x', e = 1.5, f = true}").await,
        json!({"a": 1, "b": [1, 2, 3], "c": [], "d": "x", "e": 1.5, "f": true})
    );
    assert_eq!(value("return args.who").await, json!("test"));
    assert_eq!(value("return {}").await, json!({}));
    // Integers stay exact: past 64 bits they arrive as strings.
    assert_eq!(
        value("return json.decode('[1125899906842624, 140737488355327, 18446744073709551615]')")
            .await,
        json!([
            1125899906842624u64,
            140737488355327i64,
            "18446744073709551615"
        ])
    );
    // An empty array survives a round trip.
    assert_eq!(
        value("return json.decode(json.encode(json.decode('{\"a\": []}')))").await,
        json!({"a": []})
    );
    let (r, _) = go("local t = {} t.self = t return t", Budget::default()).await;
    assert!(matches!(r, Err(ScriptError::Runtime(m)) if m.contains("nested too deeply")));
}

#[tokio::test]
async fn host_calls_read_as_straight_line_code() {
    assert_eq!(
        value("local r = host_call('echo', {n = 1}) return r.n + host_call('echo', {n = 2}).n")
            .await,
        json!(3)
    );
    let (r, _) = go("return host_call('fail', {x = 1})", Budget::default()).await;
    assert!(
        matches!(&r, Err(ScriptError::Runtime(m)) if m.contains("failed: {\"x\":1}")),
        "{r:?}"
    );
    assert_eq!(
        value("local ok, e = pcall(host_call, 'fail', 1) return {ok, e}")
            .await
            .get(0),
        Some(&json!(false))
    );
    // A paginator built on coroutine.wrap makes host calls.
    assert_eq!(value(
        "local function pages()
           return coroutine.wrap(function() for i = 1, 3 do coroutine.yield(host_call('echo', i)) end end)
         end
         local s = 0
         for p in pages() do s = s + p end
         return s").await, json!(6));
}

#[tokio::test]
async fn parallel_returns_by_position_and_fails_fast() {
    // The slowest branch is first, and still lands first.
    let src = "return parallel{
        function() return host_call('delay', {ms = 60, v = 'a'}) end,
        function() return host_call('delay', {ms = 1, v = 'b'}) end,
        function() return host_call('delay', {ms = 30, v = 'c'}) end,
    }";
    let t = Instant::now();
    assert_eq!(value(src).await, json!(["a", "b", "c"]));
    assert!(
        t.elapsed() < Duration::from_millis(500),
        "branches ran one after another: {:?}",
        t.elapsed()
    );

    let (r, stub) = go(
        "return parallel{
            function() return host_call('never', 1) end,
            function() return parallel{ function() return host_call('never', 2) end } end,
            function() host_call('delay', {ms = 5}) error('boom', 0) end,
        }",
        Budget::default(),
    )
    .await;
    assert_eq!(
        r,
        Err(ScriptError::Runtime("script:1: branch 3: boom".into()))
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        stub.dropped.load(Ordering::SeqCst),
        2,
        "the siblings' calls are dropped"
    );

    assert_eq!(value(
        "local rs = parallel({ function() return 1 end, function() error('no', 0) end }, {settled = true})
         return {rs[1].ok, rs[1].value, rs[2].ok, rs[2].err}").await,
        json!([true, 1, false, "no"]));
    assert_eq!(value("return #parallel{}").await, json!(0));
}

#[tokio::test]
async fn budgets_end_runs_with_their_reason() {
    let (r, _) = go("while true do end", Budget::default()).await;
    assert_eq!(r, Err(ScriptError::OutOfBudget(Limit::Fuel)));
    let (r, _) = go(
        "while true do pcall(function() while true do end end) end",
        Budget::default(),
    )
    .await;
    assert_eq!(r, Err(ScriptError::OutOfBudget(Limit::Fuel)));

    let short = Budget {
        wall: Duration::from_millis(100),
        ..Budget::default()
    };
    let (r, stub) = go("return host_call('never', 1)", short).await;
    assert_eq!(r, Err(ScriptError::OutOfBudget(Limit::Wall)));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(stub.dropped.load(Ordering::SeqCst), 1);
    let unlimited = Budget {
        fuel: 0,
        wall: Duration::from_millis(100),
        ..Budget::default()
    };
    let t = Instant::now();
    let (r, _) = go("while true do end", unlimited).await;
    assert_eq!(r, Err(ScriptError::OutOfBudget(Limit::Wall)));
    assert!(
        t.elapsed() < Duration::from_millis(400),
        "{:?}",
        t.elapsed()
    );

    let (r, _) = go(
        "local t = {} for i = 1, 1000000 do t[i] = string.rep('x', 100) .. i end",
        Budget {
            memory: 1 << 20,
            ..Budget::default()
        },
    )
    .await;
    assert_eq!(r, Err(ScriptError::OutOfBudget(Limit::Memory)));

    let (r, stub) = go(
        "for i = 1, 10 do http.send{n = i} log('info', i) end",
        Budget {
            requests: 3,
            ..Budget::default()
        },
    )
    .await;
    assert_eq!(r, Err(ScriptError::OutOfBudget(Limit::Requests)));
    // Three sends and their logs: the fourth send is over budget.
    assert_eq!(stub.calls.load(Ordering::SeqCst), 6);
}

#[tokio::test]
async fn a_cancel_stops_a_run_wherever_it_is() {
    for src in [
        "while true do end",
        "return host_call('never', 1)",
        "return parallel{function() while true do end end}",
    ] {
        let stub = Arc::new(Stub::default());
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            c.cancel();
        });
        let t = Instant::now();
        let budget = Budget {
            fuel: 0,
            ..Budget::default()
        };
        let r = run(src, json!(null), stub, budget, cancel).await;
        assert_eq!(r, Err(ScriptError::Cancelled), "{src}");
        assert!(
            t.elapsed() < Duration::from_millis(300),
            "{src}: {:?}",
            t.elapsed()
        );
    }
}

#[tokio::test]
async fn reports_what_a_run_used() {
    let (r, _) = go(
        "local s = 0 for i = 1, 1000 do s = s + i end print(s) http.send{} host_call('echo', 1) return s",
        Budget::default(),
    )
    .await;
    let r = r.unwrap();
    assert_eq!(r.value, json!(500500));
    assert_eq!(r.output, ["500500"]);
    assert_eq!(r.used.requests, 1);
    assert!(r.used.fuel > 2000 && r.used.fuel < 10_000, "{:?}", r.used);
    assert!(r.used.memory_peak > 0);
    let (r, _) = go("return (", Budget::default()).await;
    assert!(matches!(r, Err(ScriptError::Syntax(_))), "{r:?}");
}

/// A model's script reads args.x whether or not it was given any.
#[tokio::test]
async fn no_args_is_an_empty_table() {
    let r = run(
        "return args.owner or 'none'",
        Json::Null,
        Arc::new(Stub::default()),
        Budget::default(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(r.value, json!("none"));
}
