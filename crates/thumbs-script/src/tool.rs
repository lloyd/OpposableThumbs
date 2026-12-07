//! Adapters as registry tools (rules 6 and 10).  Each operation and saved
//! tool is a tool whose domains are its adapter's hosts, so `tool_search`
//! finds it like any other, and `run` takes a script against any loaded
//! adapter.  Everything a script does lands in the trace as a `script.step`
//! under the call that ran it (rules 7 and 29).

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::{EventKind, ToolSpec};

use crate::adapter::Adapter;
use crate::connect::{Connect, Event};
use crate::{Budget, Run, run};

/// Text a step line keeps; the rest of a body goes to its blob.
const LINE: usize = 160;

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
    /// Adds or replaces an adapter, returning it.
    pub fn insert(&self, a: Adapter) -> Arc<Adapter> {
        let a = Arc::new(a);
        self.0
            .write()
            .unwrap()
            .insert(a.spec.name.clone(), a.clone());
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
        for (name, op) in &a.spec.operations {
            let description = if op.description.is_empty() {
                format!("{} {} on {}", op.method, op.path, a.spec.name)
            } else {
                op.description.clone()
            };
            let mut op_spec = spec(a, name, description, a.operation_schema(op));
            op_spec.source = "api".into();
            out.push(Arc::new(ScriptTool {
                spec: op_spec,
                adapter: a.clone(),
                source: a.operation_source(op),
            }));
        }
        for (name, meta) in &a.spec.tools {
            out.push(Arc::new(ScriptTool {
                spec: spec(
                    a,
                    name,
                    meta.description.clone(),
                    schema_or_any(&meta.input),
                ),
                adapter: a.clone(),
                source: a.sources[name].clone(),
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
    Ok(Arc::new(ScriptTool {
        spec,
        adapter: a.clone(),
        source,
    }))
}

struct ScriptTool {
    spec: ToolSpec,
    adapter: Arc<Adapter>,
    source: String,
}

#[async_trait]
impl Tool for ScriptTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn source(&self) -> Option<(String, String)> {
        Some(("lua".into(), self.source.clone()))
    }
    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let src = self.adapter.with_ops(&self.source);
        traced_run(&cx, &self.adapter.connect, &src, input).await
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
        } else {
            json!({"type": "string", "enum": names})
        };
        ToolSpec {
            name: "run".into(),
            description: format!(
                "Run a Lua script against a connection ({}). Scripts read as straight-line code: \
                 http.send{{method, url, headers, body}} returns {{status, headers, body}}; also \
                 json.encode/decode/array, parallel{{f, g}}, deadline(ms, f), sleep(ms), now(), \
                 kv.get/set, log(level, msg). ops.<operation>{{...}} calls one of the \
                 connection's operations by name and returns {{status, body}}. The input is the \
                 global `args`; return the answer.",
                names.join(", ")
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
        }
    }
    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let name = input["connection"].as_str().unwrap_or("");
        let Some(a) = self.adapters.get(name) else {
            return ToolResult::err(format!(
                "no connection {name:?}; there are {:?}",
                self.adapters.names()
            ));
        };
        let Some(src) = input["source"].as_str() else {
            return ToolResult::err("run needs a Lua `source`");
        };
        let args = input.get("args").cloned().unwrap_or(Json::Null);
        traced_run(&cx, &a.connect, &a.with_ops(src), args).await
    }
}

/// Runs `src` with `connect`'s host functions, each step an event under the call.
async fn traced_run(cx: &ToolCx, connect: &Connect, src: &str, args: Json) -> ToolResult {
    let mut c = connect.clone();
    let tcx = cx.clone();
    c.sink = Arc::new(move |e| {
        step(&tcx, e);
    });
    traced(cx, Arc::new(c), src, args, Budget::default()).await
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

/// Emits one step under the call, returning its line.
pub(crate) fn step(cx: &ToolCx, e: Event) -> String {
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
