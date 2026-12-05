# Opposable thumbs

## Purpose

Opposable thumbs is a tiny tool harness, in Rust, for finding out how far tool search can go.  The engine is a node that runs agent sessions, and every UI is a client of that node.  One node can drive a Mac app, a TUI, a web view, a voice loop, a watch-sized screen or nothing at all, and several of them at once.

It exists because the interesting questions about agents and tools are now about scale and shape.  What happens with 30,000 tools?  With tools behind other agents?  With tools written the moment they're needed?  The harnesses we'd ask with are big, closed or built around one UI.  A harness small enough to read in an afternoon, that logs everything it does, lets us change one thing and measure what happened.

Before any experiment counts, the harness has to be good at the boring job.  With the same small local model, it should do as well as [Pi](https://github.com/badlogic/pi-mono) on a smoke set, and from there compete with Pi, Claude Code and Codex on Terminal-Bench 2.0 and Aider Polyglot.

### Goals

These are where we're headed, not what's true today: How it works says what is.

1. **As good as Pi at the basics.**  Same local model, same smoke tasks, a pass rate at least as good as Pi's.  This gates everything below, because an experiment on a weak harness measures the harness.
2. **Competitive on real benches:** Terminal-Bench 2.0 and Aider Polyglot, against Pi, Claude Code and Codex.
3. **Any UI, several at once:** headless first, then a TUI, a Mac app, a web view, a voice loop and drastically small UIs, attached to the same node at the same time when you want.
4. **Tools from anywhere:** built in, MCP servers, WASM components, text tools and scripts, all behind one interface and editable while sessions run.
5. **Tool search that says why,** so a searcher can find, route to or build the tool the agent needs.
6. **Subagents** the harness can spawn, list and talk to.
7. **Live steering:** the user and other agents talk to a session while it works, and it answers without dropping what it's doing.
8. **Traces you can read:** step forward and back through any session, and see the patterns in its tool calls across a whole bench run.

### Experiments

The reason the harness exists.  Each runs on the same binary, tasks and model as the baseline, and changes one thing (rule 16).

| # | Experiment | What changes | The question |
|---|---|---|---|
| E1 | Baseline | Pi's four tools: read, write, edit, bash | Is the harness good enough to test with? |
| E2 | 30k tools | 30,000 tools in the registry, found through `tool_search` | Which searcher holds up at that scale, and what does it cost? |
| E3 | Two tiers | Tier one sees groups of tools as text tools, each backed by a tier-two agent | Does a text API between agents beat one flat search? |
| E4 | Tool chests | The groups are one chest per domain (github.com, strava.com, gmail.com) | Are domains better groups than whatever E3 used? |
| E5 | Just in time | When a search comes back empty, a builder writes the tool | Can the agent get what it needs from what its search says it wants? |
| E6 | Code mode | The agent writes scripts that call several tools, and a good script can become a tool | Do scripts beat step-by-step calls on multi-tool tasks? |

Every experiment reports pass rate, tokens, wall time and tool calls per task.  From E2 on it also reports search quality: how often a search loaded the tool that ended up being used.

## Rules

Each rule must always hold.  Changing one is an amendment, and Lloyd rules on amendments.

### Shape

1. **The harness is Rust only.**  Engine, tools, UIs and the gate are Rust, in one Cargo workspace.  Two things can be in other languages, and neither is ever part of the harness.  A benchmark adapter in the benchmark's own language (Terminal-Bench's harness is Python) lives in `bench/`, outside the workspace, and drives `thumbs` through the CLI.  A UI in another language (a Swift shell for the Mac app) lives outside this repo and speaks the protocol.  Why: one language to build, test and read, and test glue never leaks into the core.
2. **Tiny.**  The engine crate, `thumbs-core`, stays under 5,000 lines with tests excluded.  A feature that doesn't fit goes in a crate of its own, or nowhere.  Why: we can only trust an experiment on a harness we can read.
3. **The engine never knows who's watching.**  No engine crate depends on a UI, and a UI depends on `thumbs-proto` and nothing else from the engine.  An in-process UI sends the same messages over a channel.  Why: to the node, a Mac app, a voice loop and a bench runner are the same kind of thing.
4. **One protocol, many clients.**  Any number of clients can attach to a session at once.  They all see the same events in the same order, and any of them can send input.  A client can ask for a filtered stream, such as only messages and questions for a voice loop or a watch.  Why: a session today has a user on a laptop, the same user on a phone and an agent watching, all at once.
5. **Headless is the reference UI.**  Everything works with no client attached, and `thumbs run` drives benches with nothing but a prompt and a working directory.  Why: if it needs a UI to work, it isn't the engine's.

### Tools

6. **One tool interface.**  Built-in tools, MCP tools, WASM tools, text tools and scripts register through the same registry, and the model can't tell them apart.  Why: an experiment changes where tools come from without touching the loop.
7. **Tools can call tools.**  A built-in tool's context can invoke any registered tool, and each nested call is traced as a child of the call that made it.  Why: chests, code mode and subagents are all tools calling tools.
8. **The registry is live.**  Tools can be added, replaced and removed while sessions run.  Every change is an event and bumps the tool's version, and a call in flight finishes on the version it started with.  The session hears about a change as a message (rule 11).  Why: building tools just in time means changing the toolbox mid-task.
9. **Text tools are a convention, not a subsystem.**  A text tool takes `text` and `respond_with` (what the caller wants back, in words) and returns `text`.  Any tool can take that shape, and the engine adds a helper for it and nothing more.  Why: it's the API between agents we most want to explore, so it has to stay cheap to change.
10. **Tool search says why.**  Every `tool_search` call says what it's looking for, the goal behind it and the domains it touches, if any.  Searchers are pluggable, and every search is traced with what it returned and whether the session used it.  How much a session leans on search is config, across the whole range in one harness: every tool loaded from the first turn, `tool_search` alone on every turn, or anything between.  Why: a searcher can only route to or build the right tool if it knows the intent, we can only grade it if it's logged, and we can only measure the range if both ends run on the same harness.
11. **The prompt prefix doesn't move.**  A session's system prompt and tool list are set when it opens and never change.  Tools a search finds, and tools changed while it runs, arrive in the conversation with their schemas and are called through `tool_call {name, input}`.  Rebuilding the tool list instead is a config switch, so we can measure what it costs, and every model call records how many prompt tokens came from cache.  Why: a changed prefix throws away the prompt cache, and on a local model that means reading the whole context again every time a tool shows up.

### Sessions

12. **Nothing blocks the inbox.**  Every session has one inbox, for input from any client, messages from other agents and finished background jobs.  The loop reads it before every model call, and an urgent message cuts off a model call in progress.  A slow tool returns a job handle and finishes later.  Why: a voice user talks over the agent, and an agent waiting on three jobs should still answer a question.
13. **Subagents are sessions.**  A subagent is a session on the same node, spawned by a tool, reached through its inbox, with its own trace.  Clients attach to it like any session.  Why: one way to steer, log and watch, whoever is on the other end.
14. **The trace is the stream.**  Every event a client sees is a line in the session's trace, except streamed text deltas, which the finished message repeats in full.  Nothing happens in a session that isn't an event, and a client that attaches late replays the trace.  Lines stay short: big payloads go to a content-addressed blob store beside the trace.  Why: logging can't be skipped when it's the only way anything happens, and people (and agents) read a short log.
15. **Every event knows its cause.**  Each trace line carries its sequence number and its parent's, so a session is a tree you can walk forward and back.  Why: "why did it call that?" should be one command.

### Experiments

16. **Experiments are config, not forks.**  An experiment is a config file plus, at most, a new searcher or tool.  It runs the same binary, tasks and model as the baseline it's compared to.  Why: comparing harnesses means changing one thing.
17. **Prompts are code.**  The system prompt and every built-in tool description live in the tree, and each trace records the hash of the prompt and tool set it ran with.  Why: a one-word prompt change is an experiment too.
18. **Local first.**  The reference model runs locally behind an OpenAI-compatible endpoint.  Nothing touches the network except that endpoint, MCP servers and tools you configure.  Why: runs are free, private and repeatable on a laptop.
19. **Big data stays out of the tree.**  Tool corpora (the 30k), bench tasks and results live outside it, pinned by sha256, and the command that makes or fetches them lives in it.  No binaries.  Why: the tree stays reviewable.

### Working rules (Sassy defaults)

20. **No docs outside this README, the code and `wip/`.**  `wip/` holds one statement of work (SOW) per change in flight, deleted when it lands or is abandoned.  `CLAUDE.md` says only `Read README.md.`  Why: an agent never has to guess which doc is current.
21. **Comments say why, never what.**  Banned: commented-out code, TODOs, changelogs and references to SOWs.
22. **SOW refs live in commit titles only,** as a `[SOW <id>]` prefix.
23. **Commit messages are in Lloyd's voice.**  `[area] lowercase imperative` titles (`[SOW <id>]` counts as the area), no em dashes, no agent attribution.  Why: one voice for everything someone reads.
24. **Numbers come with the command that made them,** in this README, SOWs and commits.  Why: a claim about a harness is a measurement.
25. **A new dependency says in its commit why it's worth carrying.**  Why: rule 2 is easier to keep one crate at a time.
26. **The gate runs before every commit.**  `cargo xtask check` runs format, clippy with warnings as errors, tests, the line budget (rule 2), non-Rust code outside `bench/` (rule 1), stray docs (rule 20), TODOs (rule 21) and the commit title (rule 23).  A Claude Code hook in `.claude/settings.json` runs it, so no session can skip it.  Why: a rule an agent can break without noticing is a wish.

## How it works

Nothing is built yet.  [`wip/20261204-first-node.md`](wip/20261204-first-node.md) is the first SOW.  It holds the design for the node, the protocol, the loop, the registry, search and the trace, and the order we build them in.  This section grows as that lands.
