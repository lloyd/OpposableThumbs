# 20261204-first-node: a headless node with Pi's four tools, traced, that any number of clients can attach to

- owner: Lloyd
- amendment: no - it's the first code, built to the rules

## Why

Nothing exists yet.  Goal 1 (as good as Pi) gates every experiment, so the first build is the smallest harness that can take the smoke test.  It ships with the seams the rules call for already cut: the protocol (rules 3 and 4), the inbox (12), the live registry (8), tool search (10) and the trace (14 and 15).  Cutting seams while the code is small is cheap, and retrofitting them isn't.

The design below covers the whole harness, so later SOWs (MCP, WASM, subagents, the experiments) slot in without reshaping it.  This SOW builds the part listed under Steps.

## Out of scope

- MCP, WASM, subagents, chests, just-in-time tools and code mode.  The design has a place for each, and each gets its own SOW.
- Any UI beyond `thumbs attach`, a plain line client.
- Terminal-Bench 2.0 and Aider Polyglot.  This SOW stops at the Pi smoke test.

## Design

### Parts

```
crates/
  thumbs-proto   wire types: client messages, events, ids.  serde and nothing else.
  thumbs-core    the node: sessions, the loop, inboxes, the registry, search, the trace writer.
                 Defines the Tool, Searcher and Model traits, and implements none of the sources.
  thumbs-model   model clients.  OpenAI-compatible chat completions first.
  thumbs-tools   built-in tools: read, write, edit, bash, tool_search, tool_call, tool_put, agent_*
  thumbs-mcp     MCP servers as a tool source
  thumbs-wasm    WASM components as a tool source
  thumbs-trace   reading traces: show, why, calls, stats
  thumbs         the binary: node, run, attach, trace, tools
xtask            the gate (rule 26)
```

```
UIs (TUI, Mac app, web view, voice, tiny, bench runner)
   |  thumbs-proto only
   v
thumbs-core  <---  thumbs-model, thumbs-tools, thumbs-mcp, thumbs-wasm
   ^                (implement core's traits, core never depends on them)
   |
thumbs (binary) wires them together.  thumbs-trace reads what core wrote.
```

### The node and the protocol

A node is one process, or one library instance, that owns sessions.  Clients reach it over newline-delimited JSON on any transport: stdio (a UI that spawns its own node), a Unix socket (`~/.thumbs/node.sock`, for local multi-attach), WebSocket (the web view, remote clients) or a Rust channel (in-process UIs).  The messages are the same on all of them.

Client to node:

| Message | What it does |
|---|---|
| `hello {client, filter}` | Names the client.  `filter` picks the event kinds it wants, all by default |
| `open {cwd, config}` | Starts a session and returns its id |
| `attach {session, from}` | Subscribes, replaying the trace from sequence number `from` |
| `say {session, text}` | User input.  Starts a turn when idle, lands in the inbox otherwise |
| `steer {session, text, urgent}` | An inbox message.  `urgent` cuts off the model call in progress |
| `cancel {session}` | Stops the turn and the tools it's running |
| `tools.put {spec, source}` / `tools.drop {name}` | Live tool edits (rule 8) |

Node to client: `event {seq, parent, session, at, kind, ...}`.

| Kind | When |
|---|---|
| `session.opened` | A session starts, with the hash of its prompt and tool set (rule 17) |
| `turn.started` / `turn.ended` | A turn starts or ends, with tokens and time |
| `model.called` | A model call, with its request and response as blob refs, and its prompt tokens split into cached and fresh (rule 11) |
| `text.delta` | Streamed text.  Not traced (rule 14) |
| `message` | A finished assistant message |
| `ask` | The agent needs the user.  A voice loop speaks it, a watch buzzes |
| `tool.called` / `tool.returned` | A tool call and its result, with the tool's version |
| `tool.searched` | A search: the request, what came back, the searcher |
| `tools.changed` | A registry change.  Sessions that use the tool get it as a message (rule 11) |
| `inbox.received` | A message from a client, an agent or a finished job |
| `job.started` / `job.finished` | Background work (rule 12) |
| `agent.spawned` | A subagent session starts |
| `error` | Something failed.  The message says what to do next |

A voice loop asks for `{"kinds": ["message", "ask", "turn.ended"]}` and talks over the agent with `steer {urgent: true}`.  A watch-sized UI asks for `ask` alone.

### The loop

```
loop:
  drain the inbox into the conversation, each message tagged with who sent it
  if there's nothing to do: wait on the inbox
  call the model, streaming.  An urgent inbox message cancels the call.
  for each tool call: start it
    a call that finishes in time returns its result
    a slow one returns a job handle now, and posts its result to the inbox later
  wait for the results or an urgent inbox message, whichever comes first
```

Every step emits an event, and every event's parent is the step that caused it.

### Tools

```rust
pub trait Tool: Send + Sync {
    fn spec(&self) -> &ToolSpec;
    async fn call(&self, cx: &ToolCx, input: serde_json::Value) -> ToolResult;
}

pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub version: u32,
    pub source: Source,          // Builtin, Mcp, Wasm, Script
    pub domains: Vec<String>,    // github.com, strava.com, ...
    pub chest: Option<String>,
}

// What a running tool can do: cx.invoke(name, input) calls another tool as a
// traced child (rule 7), cx.job() goes to the background, cx.cancelled() says stop.
pub struct ToolCx { .. }
```

The registry holds every tool.  A session's config says how much of it the model sees, and where it sits on the range from everything loaded to search alone (rule 10):

```toml
[tools]
start = "search"      # "all": every tool in the tool list from the first turn
                      # "search": only tool_search and tool_call
                      # or a list of names: those, plus tool_search and tool_call
scope = "turn"        # "turn": a found tool lasts until the turn ends.  "session": it stays
loading = "inline"    # "inline": found tools arrive as messages, called through tool_call
                      # "list": rebuild the tool list instead, and pay for the lost cache
searcher = "lexical"
```

The tool list is fixed when the session opens (rule 11).  With `loading = "inline"`, a search's result carries each found tool's schema, and the model calls it with `tool_call {name, input}`.  `tool_call` checks the name against what this session has found (and, with `scope = "turn"`, found this turn), then runs it like any other call, traced under its own name.  E1 runs `start = "all"`.  Every search experiment runs both ends of the range against it.

**Text tools** (rule 9) take `{"text": "...", "respond_with": "..."}` and return `{"text": "..."}`.  `respond_with` is the caller saying, in words, what it wants back: "a JSON list of repo names", "one sentence", "yes or no and why".  `text_tool(name, description, f)` turns a closure into one.  A tier-two agent or a chest is a text tool whose closure runs a session.

**Tool search** (rule 10):

```json
{
  "looking_for": "list my recent rides with distance and elevation",
  "goal": "summarize this week's training for the user",
  "domains": ["strava.com"]
}
```

It returns the tools it found, each with its schema, as a message in the conversation, so the prompt prefix stays put (rule 11).  A `Searcher` takes the request and a view of the registry and returns tools to load, plus an optional note.  Planned searchers:

| Searcher | Does | For |
|---|---|---|
| `all` | Nothing.  Everything's loaded | E1 |
| `lexical` | BM25 over names, descriptions and domains | E2 |
| `embed` | Embedding similarity | E2 |
| `chests` | Routes by domain to a chest's text tool | E3, E4 |
| `jit` | Wraps another searcher.  When it finds nothing good, hands the request (with its goal and domains) to a builder that writes the tool and `tool_put`s it, then returns it like any find | E5 |

**Live edits** (rule 8) come from the `tool_put` built-in (the agent writes a tool: a script, a text tool backed by a prompt, or a WASM module) or from a client's `tools.put`.  A session that has found the tool gets the new schema as a message, and its next `tool_call` runs the new version.

### Subagents

`agent_spawn {name, task, tools}` starts a session on the same node and returns its name.  `agent_list` shows them with their state.  `agent_send {name, text}` puts a message in a subagent's inbox.  A subagent's messages to its parent arrive in the parent's inbox as `inbox.received {from: "agent:<name>"}`, so steering and agent chatter are one mechanism (rule 13).

### The trace

One JSONL file per session in `~/.thumbs/traces/` (a run can point it elsewhere), with blobs in `~/.thumbs/blobs/<sha256>`.  A session's trace is also how it's saved: resuming a session replays it.

```
{"seq":41,"parent":40,"s":"a1","at":"19:30:01.120","kind":"tool.called","tool":"read@1","in":"blob:9f2c"}
{"seq":42,"parent":41,"s":"a1","at":"19:30:01.133","kind":"tool.returned","ms":13,"out":"blob:77ab","bytes":5120}
```

| Command | Shows |
|---|---|
| `thumbs trace ls` | Sessions, newest first |
| `thumbs trace show <s> [--at N]` | The session as a tree, or one step and its neighbors |
| `thumbs trace why <s> <seq>` | The chain of causes from a step back to the user message |
| `thumbs trace calls <s>` | The tool-call sequence, one line each |
| `thumbs trace stats <dir>` | Across many runs: calls per task, common call sequences, errors followed by retries, searched but unused tools, prompt cache hit rate, tokens and time per tool |

### Models

A `Model` streams a chat completion with tools.  The first is an OpenAI-compatible `/v1/chat/completions` client with streaming and tool calls, configured with a base URL, a model name and the name of an env var holding the key.

## Decisions

- **The baseline tools are Pi's:** read, write, edit and bash, with a short system prompt like Pi's.  Why: E1 compares harnesses, not toolsets.
- **First dependencies:** tokio, serde, serde_json, toml (session config), reqwest (the model client), clap (the CLI) and sha2 (blobs).  wasmtime and rmcp (the official Rust MCP SDK) come with their SOWs.  Each one's commit says why (rule 25).
- **JSON lines on every transport.**  Easy to read in a terminal, easy for any language to speak.
- **Sessions persist as traces and nothing else.**  One source of truth.
- **Found tools are called through `tool_call` by default**, not added to the tool list (rule 11).  The open question is whether a local model calls a tool as well through `tool_call` as it does natively.  `loading = "list"` exists so E2 can measure that against the cache it costs.
- **Benchmark adapters live in `bench/`** in whatever language the benchmark wants, outside the workspace (rule 1).

## Steps

1. `xtask` gate and the `.claude/settings.json` hook (rule 26).
2. `thumbs-proto` and `thumbs-core`: the loop, inboxes, the registry and the trace writer, tested against a scripted fake model.
3. `thumbs-model`: the OpenAI-compatible client.
4. `thumbs-tools`: read, write, edit, bash, `tool_search` (with `all` and `lexical`), `tool_call` and `tool_put`, with `start`, `scope` and `loading` working end to end.
5. `thumbs`: `run`, `node`, `attach` and `trace show|why|calls|stats`.
6. The smoke set and its runner, then Pi and `thumbs` on a small local model.

## Done when

- `thumbs run` passes the smoke set at least as often as Pi with the same model, with the numbers and the command that made them in the README (rule 24).
- Two `thumbs attach` clients on one session both see every event, and either one can steer a running turn.
- `thumbs trace why` walks any tool call back to the user message that caused it.
- The same smoke run with `start = "search"` finds and calls tools without the tool list changing, and the trace shows the prompt cache holding across the search.
- `thumbs-core` is under 5,000 lines (rule 2).

## Open questions

- Which tasks make the smoke set, and how many?
- How is that model served locally, and does Pi reach it through the same endpoint?
- Code mode's script language.  JavaScript in an embedded Rust engine (boa) is what models write best, and Rhai is smaller.  E6's SOW decides.
- Where the 30k tools come from: public MCP server catalogs, OpenAPI specs, synthetic, or a mix.
