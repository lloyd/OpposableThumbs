//! Adapters as registry tools (rules 6 and 10).  Each operation and saved
//! tool is a tool whose domains are its adapter's hosts, so `tool_search`
//! finds it like any other, and `run` takes a script against any loaded
//! adapter.  Everything a script does lands in the trace as a `script.step`
//! under the call that ran it (rules 7 and 29).

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::{EventKind, ToolSpec};

use crate::adapter::Adapter;
use crate::connect::{Connect, Event};
use crate::{Budget, Run, run};

/// Text a step line keeps; the rest of a body goes to its blob.
const LINE: usize = 160;

/// Connections `run`'s schema names one by one; past this, one is named
/// and the rest are found with `tool_search`, so a node with thousands
/// doesn't spend them on every prompt.
const NAMED: usize = 32;

/// The loaded adapters, shared by `run`, `tools.put` and the builder, which
/// adds one while the node runs.
#[derive(Clone, Default)]
pub struct Adapters(Arc<RwLock<BTreeMap<String, Arc<Adapter>>>>);

impl Adapters {
    pub fn new(all: impl IntoIterator<Item = Adapter>) -> Adapters {
        let map = all
            .into_iter()
            .map(|a| (a.spec.name.clone(), Arc::new(a)))
            .collect();
        Adapters(Arc::new(RwLock::new(map)))
    }
    pub fn get(&self, name: &str) -> Option<Arc<Adapter>> {
        self.0.read().unwrap().get(name).cloned()
    }
    pub fn names(&self) -> Vec<String> {
        self.0.read().unwrap().keys().cloned().collect()
    }
    pub fn all(&self) -> Vec<Arc<Adapter>> {
        self.0.read().unwrap().values().cloned().collect()
    }
    /// The connections, for a message: all of them when there are few, else
    /// how many and one to show the naming.
    pub fn listed(&self) -> String {
        let names = self.names();
        match names.first() {
            None => "none yet".into(),
            Some(first) if names.len() > NAMED => format!(
                "{} of them, such as {first}: tool_search finds them as <connection>_<operation>",
                names.len()
            ),
            Some(_) => names.join(", "),
        }
    }
    /// Adds or replaces an adapter, returning it.
    pub fn insert(&self, mut a: Adapter) -> Arc<Adapter> {
        let mut all = self.0.write().unwrap();
        // Its store outlives a new version of it.
        if let Some(old) = all.get(&a.spec.name) {
            a.connect.kv = old.connect.kv.clone();
        }
        let a = Arc::new(a);
        all.insert(a.spec.name.clone(), a.clone());
        a
    }
}

/// Every tool the adapters give, one per operation and saved tool, and `run`.
pub fn tools(adapters: Adapters) -> Vec<Arc<dyn Tool>> {
    let mut out = Vec::new();
    for a in adapters.all() {
        out.extend(adapter_tools(&a));
    }
    out.push(Arc::new(RunTool { adapters }) as Arc<dyn Tool>);
    out
}

/// One adapter's operations and saved tools.
pub fn adapter_tools(a: &Arc<Adapter>) -> Vec<Arc<dyn Tool>> {
    let mut out: Vec<Arc<dyn Tool>> = Vec::new();
    {
        for (name, _) in a.spec.operations.iter().filter(|(_, op)| !op.hidden) {
            out.push(Arc::new(OpTool {
                adapter: a.clone(),
                name: name.clone(),
            }));
        }
        for (name, meta) in &a.spec.tools {
            let mut s = spec(
                a,
                name,
                meta.description.clone(),
                schema_or_any(&meta.input),
            );
            s.keywords = meta.keywords.clone();
            out.push(Arc::new(ScriptTool {
                spec: s,
                adapter: a.clone(),
                source: a.sources[name].clone(),
                short: name.clone(),
            }));
        }
    }
    out
}

fn spec(a: &Adapter, name: &str, description: String, input_schema: Json) -> ToolSpec {
    ToolSpec {
        name: format!("{}_{name}", a.spec.name),
        description,
        input_schema,
        version: 1,
        source: "lua".into(),
        domains: a.spec.hosts.clone(),
        chest: Some(a.spec.name.clone()),
        keywords: String::new(),
    }
}

fn schema_or_any(s: &Json) -> Json {
    if s.is_object() {
        s.clone()
    } else {
        json!({"type": "object"})
    }
}

/// Builds a saved tool from `tools.put`'s `ToolSource::Script`.
pub fn saved(
    adapters: &Adapters,
    mut spec: ToolSpec,
    adapter: &str,
    source: String,
) -> Result<Arc<dyn Tool>, String> {
    let a = adapters
        .get(adapter)
        .ok_or_else(|| format!("no adapter {adapter} is loaded"))?;
    if spec.source.is_empty() {
        spec.source = "script".into();
    }
    if spec.domains.is_empty() {
        spec.domains = a.spec.hosts.clone();
    }
    spec.input_schema = schema_or_any(&spec.input_schema);
    let short = spec
        .name
        .strip_prefix(&format!("{adapter}_"))
        .unwrap_or(&spec.name)
        .to_string();
    Ok(Arc::new(ScriptTool {
        spec,
        adapter: a.clone(),
        source,
        short,
    }))
}

/// One of an adapter's operations.  Its spec and Lua are made when asked
/// for, since the registry keeps the spec and an adapter can have
/// thousands.
struct OpTool {
    adapter: Arc<Adapter>,
    name: String,
}

#[async_trait]
impl Tool for OpTool {
    fn spec(&self) -> ToolSpec {
        let (a, op) = (&self.adapter, &self.adapter.spec.operations[&self.name]);
        let description = if op.description.is_empty() {
            format!("{} on {}", op.how(), a.spec.name)
        } else {
            op.description.clone()
        };
        let mut s = spec(a, &self.name, description, a.operation_schema(op));
        s.source = "api".into();
        s.keywords = op.keywords.clone();
        s
    }
    fn source(&self) -> Option<(String, String)> {
        let op = &self.adapter.spec.operations[&self.name];
        let src = self.adapter.operation_source(&self.name, op);
        Some(("lua".into(), crate::tidy(&src)))
    }
    fn spec_on_demand(&self) -> bool {
        true
    }
    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let op = &self.adapter.spec.operations[&self.name];
        let src = self.adapter.operation_source(&self.name, op);
        let budget = budget_for(op.timeout_s.or(self.adapter.spec.timeout_s));
        traced_run(
            &cx,
            self.adapter.connect_for(&cx.session),
            &src,
            input,
            budget,
        )
        .await
    }
}

struct ScriptTool {
    spec: ToolSpec,
    adapter: Arc<Adapter>,
    source: String,
    /// Its name within the adapter: tools/<short>.lua.
    short: String,
}

#[async_trait]
impl Tool for ScriptTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn source(&self) -> Option<(String, String)> {
        Some(("lua".into(), crate::tidy(&self.source)))
    }
    /// A tool thumbs saved goes with its files; one that ships with a
    /// connector has none in the adapters folder, and stays.
    fn forget(&self) -> Result<(), String> {
        let tools = self.adapter.dir.join("tools");
        let lua = tools.join(format!("{}.lua", self.short));
        let shipped = crate::packed::find(&self.adapter.spec.name)
            .is_some_and(|p| p.tools.iter().any(|(t, _)| *t == self.short));
        if shipped || self.adapter.dir.as_os_str().is_empty() || !lua.is_file() {
            return Err(format!(
                "it ships with the {} connector",
                self.adapter.spec.name
            ));
        }
        // The manifest still names it, so a marker says it went on purpose.
        let marker = tools.join(format!("{}.deleted", self.short));
        std::fs::write(&marker, "").map_err(|e| format!("{}: {e}", marker.display()))?;
        for f in [lua, tools.join(format!("{}.json", self.short))] {
            match std::fs::remove_file(&f) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(format!("{}: {e}", f.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }
    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let src = self.adapter.with_ops(&self.source);
        let mut connect = self.adapter.connect_for(&cx.session);
        connect.signed_out |= self.adapter.public(&self.spec.name);
        let timeout_s = self
            .adapter
            .spec
            .tools
            .get(&self.short)
            .and_then(|m| m.timeout_s)
            .or(self.adapter.spec.timeout_s);
        traced_run(&cx, connect, &src, input, budget_for(timeout_s)).await
    }
}

struct RunTool {
    adapters: Adapters,
}

#[async_trait]
impl Tool for RunTool {
    fn spec(&self) -> ToolSpec {
        let names = self.adapters.names();
        let connection = if names.is_empty() {
            json!({"type": "string", "description": "None yet: adapter_learn builds one"})
        } else if names.len() > NAMED {
            json!({"type": "string", "description": format!(
                "One of {} connections, such as {}: a connection's tools are named <connection>_<operation>",
                names.len(),
                names[0]
            )})
        } else {
            json!({"type": "string", "enum": names})
        };
        let listed = if names.len() > NAMED {
            format!("{} of them", names.len())
        } else {
            names.join(", ")
        };
        ToolSpec {
            name: "run".into(),
            description: format!(
                "Run a Lua script against a connection ({listed}). Scripts read as straight-line \
                 code: http.send{{method, url, headers, body}} returns {{status, headers, body}}; \
                 also json.encode/decode/array, parallel{{f, g}}, deadline(ms, f), sleep(ms), \
                 now(), kv.get/set, log(level, msg). ops.<operation>{{...}} calls one of the \
                 connection's operations by name and returns {{status, body}}, or {{code, body}} \
                 for one that runs a program. The input is the global `args`; return the answer."
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "connection": connection,
                    "source": {"type": "string", "description": "The Lua script"},
                    "args": {"type": "object"}
                },
                "required": ["connection", "source"]
            }),
            version: 1,
            source: "builtin".into(),
            domains: self
                .adapters
                .all()
                .iter()
                .flat_map(|a| a.spec.hosts.clone())
                .collect(),
            chest: None,
            keywords: String::new(),
        }
    }
    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let name = input["connection"].as_str().unwrap_or("");
        let Some(a) = self.adapters.get(name) else {
            return ToolResult::err(format!(
                "no connection {name:?}; there are {}",
                self.adapters.listed()
            ));
        };
        let Some(src) = input["source"].as_str() else {
            return ToolResult::err("run needs a Lua `source`");
        };
        let args = input.get("args").cloned().unwrap_or(Json::Null);
        let budget = budget_for(a.spec.timeout_s);
        traced_run(
            &cx,
            a.connect_for(&cx.session),
            &a.with_ops(src),
            args,
            budget,
        )
        .await
    }
}

fn budget_for(timeout_s: Option<u64>) -> Budget {
    let mut b = Budget::default();
    if let Some(secs) = timeout_s {
        b.wall = Duration::from_secs(secs.max(1));
    }
    b
}

/// Runs `src` with `connect`'s host functions, each step an event under the call.
async fn traced_run(cx: &ToolCx, c: Connect, src: &str, args: Json, budget: Budget) -> ToolResult {
    let mut c = c.asking(Arc::new(Asker(cx.clone())));
    let tcx = cx.clone();
    c.sink = Arc::new(move |e| {
        step(&tcx, e);
    });
    traced(cx, Arc::new(c), src, args, budget).await
}

/// Asks the clients watching a call's session before its script writes.
pub(crate) struct Asker(pub ToolCx);

#[async_trait]
impl crate::connect::Confirm for Asker {
    async fn ask(&self, connection: &str, what: &str) -> Result<(), String> {
        let cx = &self.0;
        match cx.host.confirm(&cx.session, connection, what).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!("{what} is a write, and it wasn't allowed")),
            Err(_) => Err(format!(
                "{what} is a write, and nobody is here to confirm it"
            )),
        }
    }
}

/// Runs `src` with `host`'s functions, its output and end as events under the call.
pub(crate) async fn traced(
    cx: &ToolCx,
    host: Arc<dyn crate::HostFns>,
    src: &str,
    args: Json,
    budget: Budget,
) -> ToolResult {
    let r = run(src, args, host, budget, cx.cancel.clone()).await;
    match r {
        Ok(Run {
            value,
            output,
            used,
            batches,
        }) => {
            for line in output {
                step(
                    cx,
                    Event::Log {
                        level: "print".into(),
                        msg: line,
                    },
                );
            }
            let body = cx
                .host
                .put_blob(json!({"batches": batches}).to_string().as_bytes());
            let text = format!(
                "ended ok  fuel={} requests={} memory={}KB {}ms",
                used.fuel,
                used.requests,
                used.memory_peak / 1024,
                used.wall.as_millis()
            );
            cx.host.emit(
                &cx.session,
                Some(cx.call_seq),
                EventKind::ScriptStep {
                    what: "end".into(),
                    text,
                    body: Some(body),
                },
            );
            ToolResult::ok(serde_json::to_string_pretty(&value).unwrap_or_default())
        }
        Err(e) => {
            cx.host.emit(
                &cx.session,
                Some(cx.call_seq),
                EventKind::ScriptStep {
                    what: "end".into(),
                    text: format!("ended: {e}"),
                    body: None,
                },
            );
            ToolResult::err(e.to_string())
        }
    }
}

/// A short status for a sign-in: its first step, a failure, or the token kept.
/// `what` reads `login [step N of M ]METHOD host/path`.
fn sign_in_status(what: &str, status: u16) -> Option<String> {
    let rest = what.strip_prefix("login ")?;
    // `login signed in to HOST in N steps`: the token is kept.
    if let Some(done) = rest.strip_prefix("signed in to ") {
        let (host, n) = done.rsplit_once(" in ")?;
        let n: u32 = n.strip_suffix(" steps")?.parse().ok()?;
        return Some(if n > 1 {
            format!("Signed in ({n} steps)")
        } else {
            format!("Signed in to {host}")
        });
    }
    let (n, m, rest) = match rest.strip_prefix("step ") {
        Some(r) => {
            let mut w = r.splitn(4, ' ');
            let n: u32 = w.next()?.parse().ok()?;
            let _of = w.next()?;
            let m: u32 = w.next()?.parse().ok()?;
            (n, m, w.next()?)
        }
        None => (1, 1, rest),
    };
    let host = rest.split(' ').nth(1)?.split('/').next()?;
    if status >= 400 {
        return Some(if m > 1 {
            format!("Sign-in failed at step {n} of {m} ({host})")
        } else {
            format!("Sign-in to {host} failed")
        });
    }
    (n == 1).then(|| format!("Signing in to {host}"))
}

/// Emits one step under the call, returning its line.
pub(crate) fn step(cx: &ToolCx, e: Event) -> String {
    if let Event::Auth { what, status, .. } = &e
        && let Some(s) = sign_in_status(what, *status)
    {
        crate::map::status(cx, &s);
    }
    let (what, text, body) = match e {
        Event::Http {
            method,
            host,
            path,
            status,
            ms,
            request_body,
            response_body,
        } => {
            let blob = json!({"request": request_body, "response": response_body}).to_string();
            (
                "http",
                format!(
                    "{method} {host}{path} -> {status}  {ms}ms  {}B",
                    response_body.len()
                ),
                Some(blob),
            )
        }
        Event::Denied { method, url, why } => ("denied", format!("{method} {url}: {why}"), None),
        Event::Kv { op, key } => ("kv", format!("{op} {key}"), None),
        Event::Log { level, msg } => ("log", format!("[{level}] {msg}"), None),
        Event::Auth { what, status, ms } => ("auth", format!("{what} -> {status}  {ms}ms"), None),
        Event::Run {
            argv,
            code,
            ms,
            stdout,
            stderr,
        } => {
            let line = format!("{} -> {code}  {ms}ms  {}B", argv.join(" "), stdout.len());
            let blob = json!({"argv": argv, "stdout": stdout, "stderr": stderr}).to_string();
            ("cli", line, Some(blob))
        }
    };
    let body = body.map(|b| cx.host.put_blob(b.as_bytes()));
    let text: String = text.chars().take(LINE).collect();
    let line = format!("{what}: {text}");
    crate::research::forward(cx, what, &text);
    cx.host.emit(
        &cx.session,
        Some(cx.call_seq),
        EventKind::ScriptStep {
            what: what.into(),
            text,
            body,
        },
    );
    line
}

#[cfg(test)]
mod sign_in_tests {
    use super::sign_in_status as s;

    #[test]
    fn sign_in_steps_read_as_short_statuses() {
        assert_eq!(
            s("login step 1 of 4 POST id.example.com/api/authn", 200).as_deref(),
            Some("Signing in to id.example.com")
        );
        assert_eq!(
            s("login step 2 of 4 GET id.example.com/authorize", 302),
            None
        );
        assert_eq!(s("login step 4 of 4 POST api.example.com/x", 200), None);
        assert_eq!(
            s("login signed in to id.example.com in 4 steps", 200).as_deref(),
            Some("Signed in (4 steps)")
        );
        assert_eq!(
            s("login step 3 of 4 POST id.example.com/token", 400).as_deref(),
            Some("Sign-in failed at step 3 of 4 (id.example.com)")
        );
        assert_eq!(
            s("login signed in to app.example.com in 1 steps", 200).as_deref(),
            Some("Signed in to app.example.com")
        );
        assert_eq!(s("token expired", 401), None);
    }
}
