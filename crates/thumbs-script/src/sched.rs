//! The run thread and its scheduler.  Each branch of a run is a Lantern
//! coroutine the scheduler resumes itself.  A host call or a `parallel` is a
//! host yield (`Vm::request_host_yield`), which passes through any coroutines
//! the script made of its own.  Replies that arrive together resume their
//! branches in branch order, so the order a script sees depends only on which
//! replies were ready, and the trace can record that.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc;
use std::time::Instant;

use lantern::{Args, CoStatus, Error, Limits, Value, Vm};
use serde_json::Value as Json;
use tokio::sync::mpsc as tmpsc;
use tokio::task::{AbortHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::json::{State, from_json, to_json};
use crate::{Budget, HostFns, Limit, Run, ScriptError, Stop, Used};

/// Instructions between stop checks: about 20 microseconds of script.
const SLICE: u64 = 10_000;
/// Lantern's natives may use up to 512 KiB of the host stack for re-entry.
const THREAD_STACK: usize = 4 << 20;

const CALL: i64 = 1;
const PARALLEL: i64 = 2;
const DEADLINE: i64 = 3;
/// The scheduler's own host call, for `deadline`; never reaches `HostFns`.
const TIMER: &str = "__timer";

/// Turns replies into return values and errors, and hides the raw natives.
const PRELUDE: &str = r#"
local host_ = __host
local parallel_ = __parallel
local deadline_ = __deadline
local encode_ = __json_encode
local decode_ = __json_decode
local array_mt = __array_mt
__host = nil __parallel = nil __deadline = nil __json_encode = nil __json_decode = nil __array_mt = nil

function host_call(name, req)
  local r = host_(name, req)
  if r.err ~= nil then error(r.err, 2) end
  return r.value
end

function parallel(fns, opts)
  local settled = opts ~= nil and opts.settled
  local rs = parallel_(fns, not settled)
  if rs.failed ~= nil then error("branch " .. rs.failed .. ": " .. tostring(rs.err), 2) end
  if settled then return rs end
  local out = {}
  for i = 1, #fns do out[i] = rs[i].value end
  return out
end

function deadline(ms, f)
  local r = deadline_(ms, f)
  if r.timeout then return nil, "timeout" end
  if not r.ok then error(r.err, 0) end
  return r.value
end

http = { send = function(req) return host_call("http.send", req) end }
cli = { run = function(command, args) return host_call("cli.run", {command = command, args = args}) end }
kv = {
  get = function(key) return host_call("kv.get", {key = key}) end,
  set = function(key, value) return host_call("kv.set", {key = key, value = value}) end,
}
function sleep(ms) return host_call("sleep", {ms = ms}) end
function now() return host_call("now") end
function log(level, msg) return host_call("log", {level = level, msg = tostring(msg)}) end

json = {
  encode = encode_,
  decode = decode_,
  array = function(t) return setmetatable(t or {}, array_mt) end,
}
"#;

enum ToHost {
    Call { id: u64, name: String, args: Json },
    Abandon(u64),
    Done(Result<Run, ScriptError>),
}

enum ToVm {
    Reply {
        id: u64,
        result: Result<Json, String>,
    },
    Stop,
}

pub(crate) async fn run(
    src: &str,
    args: Json,
    host: Arc<dyn HostFns>,
    budget: Budget,
    cancel: CancellationToken,
    replay: Option<Vec<Vec<u64>>>,
) -> Result<Run, ScriptError> {
    let stop = Arc::new(AtomicU8::new(Stop::Go as u8));
    let (up, mut from_vm) = tmpsc::unbounded_channel();
    let (to_vm, down) = mpsc::channel();
    let thread_stop = stop.clone();
    let src = src.to_string();
    let started = Instant::now();
    std::thread::Builder::new()
        .name("thumbs-script".into())
        .stack_size(THREAD_STACK)
        .spawn(move || {
            let r = Thread::new(budget, thread_stop, up.clone(), down, replay)
                .and_then(|mut t| t.run(&src, &args));
            let _ = up.send(ToHost::Done(r));
        })
        .map_err(|e| ScriptError::Runtime(format!("can't start the script thread: {e}")))?;

    let mut tasks: JoinSet<(u64, Result<Json, String>)> = JoinSet::new();
    let mut aborts: HashMap<u64, AbortHandle> = HashMap::new();
    let deadline = tokio::time::sleep(budget.wall);
    tokio::pin!(deadline);
    let mut stopping = false;
    let mut credited = std::time::Duration::ZERO;
    let halt = |why: Stop, tasks: &mut JoinSet<_>| {
        stop.store(why as u8, Ordering::SeqCst);
        let _ = to_vm.send(ToVm::Stop);
        tasks.abort_all();
    };
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled(), if !stopping => {
                stopping = true;
                halt(Stop::Cancelled, &mut tasks);
            }
            _ = &mut deadline, if !stopping => {
                // Time a person took to answer is given back.
                let waited = host.waited();
                if waited > credited {
                    deadline.as_mut().reset(tokio::time::Instant::now() + (waited - credited));
                    credited = waited;
                    continue;
                }
                stopping = true;
                halt(Stop::Wall, &mut tasks);
            }
            msg = from_vm.recv() => match msg {
                Some(ToHost::Call { id, name, args }) if !stopping => {
                    let host = host.clone();
                    let h = tasks.spawn(async move {
                        if name == TIMER {
                            let ms = args["ms"].as_u64().unwrap_or(0);
                            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                            return (id, Ok(Json::Null));
                        }
                        (id, host.call(&name, args).await)
                    });
                    aborts.insert(id, h);
                }
                Some(ToHost::Call { .. }) => {}
                Some(ToHost::Abandon(id)) => {
                    if let Some(h) = aborts.remove(&id) {
                        h.abort();
                    }
                }
                Some(ToHost::Done(r)) => {
                    tasks.abort_all();
                    return r.map(|mut run| {
                        run.used.wall = started.elapsed();
                        run
                    });
                }
                None => return Err(ScriptError::Runtime("the script thread ended without a result".into())),
            },
            Some(done) = tasks.join_next(), if !tasks.is_empty() => {
                if let Ok((id, result)) = done {
                    aborts.remove(&id);
                    let _ = to_vm.send(ToVm::Reply { id, result });
                }
            }
        }
    }
}

struct Branch {
    co: Value,
    /// The branch whose `parallel` started this one, and this one's place in it.
    parent: Option<(usize, usize)>,
    alive: bool,
}

struct Join {
    results: Vec<Option<Value>>,
    remaining: usize,
    fail_fast: bool,
    children: Vec<usize>,
    /// A `deadline`'s timer: the join holds one branch and races it.
    timer: Option<u64>,
}

struct Thread {
    vm: Vm<State>,
    budget: Budget,
    up: tmpsc::UnboundedSender<ToHost>,
    down: mpsc::Receiver<ToVm>,
    branches: Vec<Branch>,
    joins: HashMap<usize, Join>,
    /// Branches to resume, with the values to resume them with (pinned).
    ready: VecDeque<(usize, Vec<Value>)>,
    /// Host calls in flight, by id: the branch waiting on each.
    pending: HashMap<u64, usize>,
    next_id: u64,
    requests: u32,
    /// Deadline timers in flight: the branch each one would wake.
    timers: HashMap<u64, usize>,
    /// The ids of the replies each wait delivered, in order.
    batches: Vec<Vec<u64>>,
    /// When replaying, the batches to deliver, and replies held until their
    /// batch is complete.
    replay: Option<VecDeque<Vec<u64>>>,
    held: HashMap<u64, Result<Json, String>>,
}

impl Thread {
    fn new(
        budget: Budget,
        stop: Arc<AtomicU8>,
        up: tmpsc::UnboundedSender<ToHost>,
        down: mpsc::Receiver<ToVm>,
        replay: Option<Vec<Vec<u64>>>,
    ) -> Result<Thread, ScriptError> {
        let limits = Limits {
            fuel: budget.fuel,
            max_memory: budget.memory,
            slice: SLICE,
            ..Limits::default()
        };
        let mut vm = Vm::new(
            limits,
            State {
                stop,
                array_mt: Value::NIL,
            },
        );
        vm.open_stdlib();
        vm.set_check(|s| s.stop.load(Ordering::Relaxed) == Stop::Go as u8);
        vm.register("__host", host_native);
        vm.register("__parallel", parallel_native);
        vm.register("__deadline", deadline_native);
        vm.register("__json_encode", encode_native);
        vm.register("__json_decode", decode_native);
        let mt = vm.new_table();
        vm.pin(mt);
        vm.host_mut().array_mt = mt;
        vm.set_global("__array_mt", mt);
        vm.exec(PRELUDE.as_bytes(), Some("prelude"))
            .map_err(|e| ScriptError::Runtime(format!("prelude: {e}")))?;
        Ok(Thread {
            vm,
            budget,
            up,
            down,
            branches: Vec::new(),
            joins: HashMap::new(),
            ready: VecDeque::new(),
            pending: HashMap::new(),
            next_id: 1,
            requests: 0,
            timers: HashMap::new(),
            batches: Vec::new(),
            replay: replay.map(VecDeque::from),
            held: HashMap::new(),
        })
    }

    fn run(&mut self, src: &str, args: &Json) -> Result<Run, ScriptError> {
        let main = self
            .vm
            .load(src.as_bytes(), Some("script"))
            .map_err(|e| ScriptError::Syntax(e.message().to_string()))?;
        // A script can always read args.x: no args is an empty table.
        let empty = Json::Object(Default::default());
        let args = if args.is_null() { &empty } else { args };
        let a = from_json(&mut self.vm, args).map_err(|e| self.fail(e.message()))?;
        self.vm.set_global("args", a);
        let co = self.vm.new_coroutine(main);
        self.vm.pin(co);
        self.branches.push(Branch {
            co,
            parent: None,
            alive: true,
        });
        self.ready.push_back((0, Vec::new()));
        let fuel_start = self.vm.fuel_left().unwrap_or(0);

        let value = loop {
            if let Some(result) = self.step()? {
                break result;
            }
        };
        let value = to_json(&mut self.vm, value)
            .map_err(|e| ScriptError::Runtime(format!("the script's result: {e}")))?;
        let output = self
            .vm
            .take_output()
            .iter()
            .map(|l| String::from_utf8_lossy(l).into_owned())
            .collect();
        let used = Used {
            fuel: fuel_start - self.vm.fuel_left().unwrap_or(0),
            memory_peak: self.vm.memory_peak(),
            requests: self.requests,
            wall: Default::default(),
        };
        Ok(Run {
            value,
            output,
            used,
            batches: std::mem::take(&mut self.batches),
        })
    }

    /// Resumes everything ready, then waits for replies.  Some(value) once the
    /// main branch returns.
    fn step(&mut self) -> Result<Option<Value>, ScriptError> {
        while let Some((b, args)) = self.ready.pop_front() {
            if self.stopped().is_some() {
                return Err(self.fail(""));
            }
            if !self.branches[b].alive {
                self.unpin_all(&args);
                continue;
            }
            let co = self.branches[b].co;
            let r = self.vm.resume(co, &args);
            self.unpin_all(&args);
            let r = r.map_err(|e| self.fail(e.message()))?;
            if self.vm.host_yield_pending() {
                let vals = r.unwrap_or_default();
                self.request(b, &vals)?;
                continue;
            }
            let outcome = match r {
                Ok(vals) if self.vm.coroutine_status(co) == CoStatus::Dead => {
                    Ok(vals.first().copied().unwrap_or(Value::NIL))
                }
                Ok(_) => Err(self.vm.intern(b"attempt to yield from outside a coroutine")),
                Err(e) => Err(e),
            };
            if let Some(v) = self.finish(b, outcome)? {
                return Ok(Some(v));
            }
        }
        self.wait()?;
        Ok(None)
    }

    /// Blocks for at least one reply, then takes every reply already here and
    /// queues their branches in branch order.  A replay instead waits for the
    /// whole of the next recorded batch, so the script sees the same order.
    fn wait(&mut self) -> Result<(), ScriptError> {
        let ids = loop {
            if let Some(ids) = self.next_batch() {
                break ids;
            }
            let mut msgs = vec![self.down.recv().map_err(|_| ScriptError::Cancelled)?];
            msgs.extend(self.down.try_iter());
            for m in msgs {
                match m {
                    ToVm::Stop => return Err(self.fail("")),
                    ToVm::Reply { id, result } => {
                        if self.pending.contains_key(&id) || self.timers.contains_key(&id) {
                            self.held.insert(id, result);
                        }
                    }
                }
            }
        };
        let mut replies: Vec<(usize, u64, Result<Json, String>)> = Vec::new();
        for id in ids {
            let Some(result) = self.held.remove(&id) else {
                continue;
            };
            let b = self
                .pending
                .get(&id)
                .or(self.timers.get(&id))
                .copied()
                .unwrap();
            replies.push((b, id, result));
        }
        replies.sort_by_key(|(b, id, _)| (*b, *id));
        self.batches
            .push(replies.iter().map(|(_, id, _)| *id).collect());
        for (b, id, result) in replies {
            if self.timers.remove(&id).is_some() {
                self.timed_out(b)?;
                continue;
            }
            self.pending.remove(&id);
            let t = self.vm.new_table();
            self.vm.pin(t);
            match result {
                Ok(j) => {
                    let v = from_json(&mut self.vm, &j).map_err(|e| self.fail(e.message()))?;
                    self.vm
                        .raw_set_str(t, "value", v)
                        .map_err(|e| self.fail(e.message()))?;
                }
                Err(msg) => {
                    let s = self
                        .vm
                        .new_str(msg.as_bytes())
                        .map_err(|e| self.fail(e.message()))?;
                    self.vm
                        .raw_set_str(t, "err", s)
                        .map_err(|e| self.fail(e.message()))?;
                }
            }
            self.ready.push_back((b, vec![t]));
        }
        Ok(())
    }

    /// The replies to deliver now, if any: everything held, or when replaying,
    /// the next recorded batch once all of it is here.
    fn next_batch(&mut self) -> Option<Vec<u64>> {
        if let Some(next) = self.replay.as_ref().and_then(|b| b.front()) {
            let complete = next.iter().all(|id| self.held.contains_key(id));
            return if complete {
                self.replay.as_mut().and_then(VecDeque::pop_front)
            } else {
                None
            };
        }
        (!self.held.is_empty()).then(|| self.held.keys().copied().collect())
    }

    /// A deadline's timer beat its branch: drop the branch, tell the waiter.
    fn timed_out(&mut self, b: usize) -> Result<(), ScriptError> {
        let Some(join) = self.joins.remove(&b) else {
            return Ok(());
        };
        for c in join.children {
            self.abandon(c);
        }
        let t = self.vm.new_table();
        self.vm.pin(t);
        self.vm
            .raw_set_str(t, "timeout", Value::TRUE)
            .map_err(|e| self.fail(e.message()))?;
        self.ready.push_back((b, vec![t]));
        Ok(())
    }

    /// Handles a host yield from branch `b`.
    fn request(&mut self, b: usize, vals: &[Value]) -> Result<(), ScriptError> {
        match vals.first().and_then(|v| self.vm.to_int(*v)) {
            Some(CALL) => {
                let name = self.vm.str_lossy(vals[1]).unwrap_or_default();
                let payload = vals.get(2).copied().unwrap_or(Value::NIL);
                let args = match to_json(&mut self.vm, payload) {
                    Ok(j) => j,
                    Err(msg) => return self.reply_err(b, &format!("{name}: {msg}")),
                };
                if name.starts_with("__") {
                    return self.reply_err(b, &format!("no host function {name}"));
                }
                if name == "http.send" || name == "cli.run" {
                    self.requests += 1;
                    if self.requests > self.budget.requests {
                        return Err(ScriptError::OutOfBudget(Limit::Requests));
                    }
                }
                let id = self.next_id;
                self.next_id += 1;
                self.pending.insert(id, b);
                let _ = self.up.send(ToHost::Call { id, name, args });
                Ok(())
            }
            Some(PARALLEL) => {
                let fns = vals[1];
                let fail_fast = vals.get(2).is_some_and(|v| v.truthy());
                let n = self.vm.table(fns).len();
                let mut children = Vec::with_capacity(n);
                for i in 1..=n {
                    let k = self.vm.int(i as i64);
                    let f = self.vm.raw_get(fns, k);
                    if !f.is_callable_fn() {
                        return self.reply_err(
                            b,
                            &format!("parallel: entry {i} is a {}, not a function", f.type_name()),
                        );
                    }
                    let co = self.vm.new_coroutine(f);
                    self.vm.pin(co);
                    children.push(self.branches.len());
                    self.branches.push(Branch {
                        co,
                        parent: Some((b, i - 1)),
                        alive: true,
                    });
                }
                if n == 0 {
                    let t = self.vm.new_table();
                    self.vm.pin(t);
                    self.ready.push_back((b, vec![t]));
                    return Ok(());
                }
                for &c in &children {
                    self.ready.push_back((c, Vec::new()));
                }
                self.joins.insert(
                    b,
                    Join {
                        results: vec![None; n],
                        remaining: n,
                        fail_fast,
                        children,
                        timer: None,
                    },
                );
                Ok(())
            }
            Some(DEADLINE) => {
                let ms = self.vm.to_int(vals[1]).unwrap_or(0).max(0);
                let f = vals[2];
                let co = self.vm.new_coroutine(f);
                self.vm.pin(co);
                let c = self.branches.len();
                self.branches.push(Branch {
                    co,
                    parent: Some((b, 0)),
                    alive: true,
                });
                let id = self.next_id;
                self.next_id += 1;
                self.timers.insert(id, b);
                let _ = self.up.send(ToHost::Call {
                    id,
                    name: TIMER.into(),
                    args: serde_json::json!({ "ms": ms }),
                });
                self.joins.insert(
                    b,
                    Join {
                        results: vec![None],
                        remaining: 1,
                        fail_fast: false,
                        children: vec![c],
                        timer: Some(id),
                    },
                );
                self.ready.push_back((c, Vec::new()));
                Ok(())
            }
            _ => Err(ScriptError::Runtime(
                "internal: an unknown host yield".into(),
            )),
        }
    }

    fn reply_err(&mut self, b: usize, msg: &str) -> Result<(), ScriptError> {
        let t = self.vm.new_table();
        self.vm.pin(t);
        let s = self
            .vm
            .new_str(msg.as_bytes())
            .map_err(|e| self.fail(e.message()))?;
        self.vm
            .raw_set_str(t, "err", s)
            .map_err(|e| self.fail(e.message()))?;
        self.ready.push_back((b, vec![t]));
        Ok(())
    }

    /// Branch `b` ended.  Some(value) when it was the main branch and succeeded.
    fn finish(
        &mut self,
        b: usize,
        outcome: Result<Value, Value>,
    ) -> Result<Option<Value>, ScriptError> {
        let co = self.branches[b].co;
        self.branches[b].alive = false;
        self.vm.unpin(co);
        let Some((p, i)) = self.branches[b].parent else {
            return match outcome {
                Ok(v) => Ok(Some(v)),
                Err(e) => {
                    let msg = self.vm.display_string(e);
                    Err(self.fail(&msg))
                }
            };
        };
        if !self.joins.contains_key(&p) {
            return Ok(None);
        }
        let t = self.vm.new_table();
        self.vm.pin(t);
        let failed = outcome.is_err();
        let set = |vm: &mut Vm<State>, k: &str, v: Value| vm.raw_set_str(t, k, v);
        let r = match outcome {
            Ok(v) => {
                set(&mut self.vm, "ok", Value::TRUE).and_then(|_| set(&mut self.vm, "value", v))
            }
            Err(e) => {
                set(&mut self.vm, "ok", Value::FALSE).and_then(|_| set(&mut self.vm, "err", e))
            }
        };
        r.map_err(|e| self.fail(e.message()))?;
        let join = self.joins.get_mut(&p).unwrap();
        if failed && join.fail_fast {
            let join = self.joins.remove(&p).unwrap();
            for c in join.children {
                self.abandon(c);
            }
            for v in join.results.into_iter().flatten() {
                self.vm.unpin(v);
            }
            let k = self.vm.int(i as i64 + 1);
            self.vm
                .raw_set_str(t, "failed", k)
                .map_err(|e| self.fail(e.message()))?;
            self.ready.push_back((p, vec![t]));
            return Ok(None);
        }
        join.results[i] = Some(t);
        join.remaining -= 1;
        if join.remaining == 0 {
            let join = self.joins.remove(&p).unwrap();
            if let Some(timer) = join.timer {
                self.timers.remove(&timer);
                let _ = self.up.send(ToHost::Abandon(timer));
                self.ready.push_back((p, vec![t]));
                return Ok(None);
            }
            let list = self.vm.new_table_with(join.results.len(), 0);
            self.vm.pin(list);
            for (k, v) in join.results.into_iter().enumerate() {
                let v = v.unwrap_or(Value::NIL);
                let k = self.vm.int(k as i64 + 1);
                self.vm
                    .raw_set(list, k, v)
                    .map_err(|e| self.fail(e.message()))?;
                self.vm.unpin(v);
            }
            self.ready.push_back((p, vec![list]));
        }
        Ok(None)
    }

    /// Stops branch `b` and everything it started; their host calls are dropped.
    fn abandon(&mut self, b: usize) {
        if self.branches[b].alive {
            self.branches[b].alive = false;
            let co = self.branches[b].co;
            self.vm.unpin(co);
        }
        let ids: Vec<u64> = self
            .pending
            .iter()
            .filter(|&(_, &w)| w == b)
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            self.pending.remove(&id);
            let _ = self.up.send(ToHost::Abandon(id));
        }
        if let Some(join) = self.joins.remove(&b) {
            if let Some(timer) = join.timer {
                self.timers.remove(&timer);
                let _ = self.up.send(ToHost::Abandon(timer));
            }
            for v in join.results.into_iter().flatten() {
                self.vm.unpin(v);
            }
            for c in join.children {
                self.abandon(c);
            }
        }
    }

    fn unpin_all(&mut self, vals: &[Value]) {
        for &v in vals {
            self.vm.unpin(v);
        }
    }

    fn stopped(&self) -> Option<Stop> {
        match self.vm.host().stop.load(Ordering::SeqCst) {
            1 => Some(Stop::Wall),
            2 => Some(Stop::Cancelled),
            _ => None,
        }
    }

    /// Names a failure: a stop or a spent budget wins over the message, since
    /// the script only saw their symptoms.
    fn fail(&self, msg: &str) -> ScriptError {
        match self.stopped() {
            Some(Stop::Wall) => return ScriptError::OutOfBudget(Limit::Wall),
            Some(_) => return ScriptError::Cancelled,
            None => {}
        }
        if self.vm.fuel_left() == Some(0) {
            return ScriptError::OutOfBudget(Limit::Fuel);
        }
        if msg.ends_with("not enough memory") {
            return ScriptError::OutOfBudget(Limit::Memory);
        }
        ScriptError::Runtime(msg.to_string())
    }
}

fn host_native(vm: &mut Vm<State>, a: Args) -> Result<(), Error> {
    let name = vm.arg(&a, 0);
    if !name.is_str() {
        return Err(vm.arg_error(1, "host_call", "string expected"));
    }
    let payload = vm.arg(&a, 1);
    let op = vm.int(CALL);
    vm.request_host_yield(&[op, name, payload])
}

fn parallel_native(vm: &mut Vm<State>, a: Args) -> Result<(), Error> {
    let fns = vm.arg(&a, 0);
    if !fns.is_table() {
        return Err(vm.arg_error(1, "parallel", "table of functions expected"));
    }
    let fail_fast = vm.arg(&a, 1);
    let op = vm.int(PARALLEL);
    vm.request_host_yield(&[op, fns, fail_fast])
}

fn deadline_native(vm: &mut Vm<State>, a: Args) -> Result<(), Error> {
    let ms = vm.arg(&a, 0);
    if !ms.is_number() {
        return Err(vm.arg_error(1, "deadline", "number of milliseconds expected"));
    }
    let f = vm.arg(&a, 1);
    if !f.is_callable_fn() {
        return Err(vm.arg_error(2, "deadline", "function expected"));
    }
    let op = vm.int(DEADLINE);
    vm.request_host_yield(&[op, ms, f])
}

fn encode_native(vm: &mut Vm<State>, a: Args) -> Result<(), Error> {
    let v = vm.arg(&a, 0);
    let j = to_json(vm, v).map_err(|m| vm.error_msg(&format!("json.encode: {m}")))?;
    let s = vm.new_str(j.to_string().as_bytes())?;
    vm.ret1(s)
}

fn decode_native(vm: &mut Vm<State>, a: Args) -> Result<(), Error> {
    let s = vm.arg(&a, 0);
    let Some(len) = vm.str_bytes(s).map(<[u8]>::len) else {
        return Err(vm.arg_error(1, "json.decode", "string expected"));
    };
    vm.charge(len as u64 / lantern::vm::BYTES_PER_FUEL)?;
    let parsed = serde_json::from_slice::<Json>(vm.str_bytes(s).unwrap_or_default());
    let j = parsed.map_err(|e| vm.error_msg(&format!("json.decode: {e}")))?;
    let v = from_json(vm, &j)?;
    vm.ret1(v)
}
