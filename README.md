# Opposable thumbs

## Purpose

Opposable thumbs, thumbs for short, is an efficient, ultralight agent harness in Rust with sophisticated tool support, including extensions authored in Lua.  It exists to find out how far tool search can go.  The engine is a node that runs agent sessions, and every UI is a client of that node.  One node can drive a Mac app, a TUI, a web view, a voice loop, a watch-sized screen or nothing at all, and several of them at once.

We built it because the interesting questions about agents and tools are now about scale and shape.  What happens with 30,000 tools?  With tools behind other agents?  With tools written the moment they're needed?  The harnesses we'd ask with are big, closed or built around one UI.  A harness small enough to read in an afternoon, that logs everything it does, lets us change one thing and measure what happened.

Before any experiment counts, the harness has to be good at the boring job.  With the same small local model, it should do as well as [Pi](https://github.com/badlogic/pi-mono) on a smoke set, and from there compete with Pi, Claude Code and Codex on Terminal-Bench 2.0 and Aider Polyglot.

### Goals

These are where we're headed, not what's true today: How it works says what is.

1. **As good as Pi at the basics.**  Same local model, same smoke tasks, a pass rate at least as good as Pi's.  This gates everything below, because an experiment on a weak harness measures the harness.
2. **Competitive on real benches:** Terminal-Bench 2.0 and Aider Polyglot, against Pi, Claude Code and Codex.
3. **Any UI, several at once:** headless first, then a TUI, a Mac app, a web view, a voice loop and drastically small UIs, attached to the same node at the same time when you want.
4. **Tools from anywhere:** built in, MCP servers, WASM components, text tools and Lua, all behind one interface and editable while sessions run.
5. **Extensions in Lua.**  An adapter for a site or API, and the tools built on it, are Lua that a person or an agent can write, on a small set of host functions the harness owns.  They run on [Lantern](https://github.com/lloyd/lantern), a sandboxed, deterministic dialect of Lua with hard limits.
6. **Tool search that says why,** so a searcher can find, route to or build the tool the agent needs.
7. **Subagents** the harness can spawn, list and talk to.
8. **Live steering:** the user and other agents talk to a session while it works, and it answers without dropping what it's doing.
9. **Traces you can read:** step forward and back through any session, and see the patterns in its tool calls across a whole bench run.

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

## Sassy core 0.3: don't edit in place, override below

*[Sassy](https://github.com/lloyd/sassy) 0.3, by Lloyd Hilaiel: a minimal spec system of one README plus one statement of work (SOW) per change in flight. To override a rule, delete it here and write your own under Local rules.*

- **This README is the source of truth** for what this project is and why. *Why:* one source can't drift from itself.
- **One SOW per piece of work in `wip/`, opening with a TL;DR (Goal, Context, In, Out); when it's done or abandoned, fold what matters into this README and delete it.** *Why:* truth lives here, history in git.
- **A SOW's TL;DR runs 100 words at most, and the whole SOW 600 words at most.** *Why:* the approver can read what they approve.
- **If the code and this README disagree, that's a bug.** Fix one of them. *Why:* drift is what Sassy exists to stop.
- **The owner named under Local rules accepts every SOW, and every change to Purpose or the rules, before its work lands.** *Why:* humans decide, agents execute.

## Local rules

Each rule must always hold.  Changing one is an amendment.  The owner is Lloyd Hilaiel, who accepts SOWs and rules on amendments.

### Shape

1. **The harness is Rust; extensions are Lua.**  Engine, tools, UIs and the gate are Rust, in one Cargo workspace.  Four things can be in other languages, and none is ever part of the harness.  Extensions (adapters and the tools built on them) are Lua, live in `adapters/` and run only on Lantern (rules 27 to 29).  The Chrome extension that shows the node a site's traffic is JavaScript and HTML, since a browser runs nothing else, and lives in `extension/`.  A benchmark adapter in the benchmark's own language (Terminal-Bench's harness is Python) lives in `bench/`, outside the workspace, and drives `thumbs` through the CLI.  A UI in another language (a Swift shell for the Mac app) lives outside this repo and speaks the protocol.  Why: one language to build, test and read, and test glue never leaks into the core.
2. **Tiny.**  The engine crate, `thumbs-core`, stays under 5,000 lines with tests excluded.  A feature that doesn't fit goes in a crate of its own, or nowhere.  Why: we can only trust an experiment on a harness we can read.
3. **The engine never knows who's watching.**  No engine crate depends on a UI, and a UI depends on `thumbs-proto` and `thumbs-client` (which finds, starts and reaches the node) and nothing else from the engine.  An in-process UI sends the same messages over a channel.  Why: to the node, a Mac app, a voice loop and a bench runner are the same kind of thing, and every one of them starts the node the same way.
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

### Working rules

20. **No docs outside this README, the code and `wip/`.**  `wip/` holds one statement of work (SOW) per change in flight, deleted when it lands or is abandoned.  `CLAUDE.md` says only `Read README.md.`  Why: an agent never has to guess which doc is current.
21. **Comments say why, never what.**  Banned: commented-out code, TODOs, changelogs and references to SOWs.
22. **SOW refs live in commit titles only,** as a `[SOW <id>]` prefix.
23. **Commit messages are in Lloyd's voice.**  `[area] lowercase imperative` titles (`[SOW <id>]` counts as the area), no em dashes, no agent attribution.  Why: one voice for everything someone reads.
24. **Numbers come with the command that made them,** in this README, SOWs and commits.  Why: a claim about a harness is a measurement.
25. **A new dependency says in its commit why it's worth carrying.**  Why: rule 2 is easier to keep one crate at a time.
26. **The gate runs before every commit.**  `cargo xtask check` runs format (Rust, and Lua in Lantern's layout, which `cargo xtask lua` applies), clippy with warnings as errors, tests, the line budget (rule 2), non-Rust code outside `bench/`, except Lua in `adapters/` and JavaScript and HTML in `extension/` (rule 1), HTTP clients outside the few places that may have one (rule 34), stray docs (rule 20), TODOs (rule 21) and the commit title (rule 23).  A Claude Code hook in `.claude/settings.json` runs it, so no session can skip it.  On GitHub, `.github/workflows/ci.yml` runs only Sassy, through its shared workflow at a pinned tag: its checks, and a Gemini review of each pull request that comments and blocks nothing.  Why: a rule an agent can break without noticing is a wish.

### Extensions

27. **Async all the way down.**  Nothing in the harness or in a script waits by holding a thread.  A script reads as straight-line code, and every host function that does I/O yields its coroutine while the harness drives the I/O, so one node runs many scripts at once.  Scripts never see a callback.  Fan-out returns results by position, and a run ends only when every branch has.  A cancel reaches a script at its next yield or fuel slice, and the script can't catch it.  Every host result is recorded in the order the script received it, so a run replays exactly.  Work that outlives a call is a job (rule 12): a poll, a subscription, a long-running export.  The harness owns its timer or connection, and the extension supplies handlers.  Each tick or delivery runs as a fresh, budgeted script, one at a time per job, and its state is saved only when it succeeds.  What it finds arrives in the session's inbox as a message.  Why: an agent's tools wait on networks, people and other agents, and a harness that blocks on any of them can't answer while it waits.
28. **Scripts never hold a secret.**  The harness owns the network, the programs it runs, credentials and policy.  It adds auth to a request the way the adapter's manifest says, sends requests only to hosts the manifest names, runs a program only as one of the manifest's commands and only when the node's config names that program, and strips credentials from everything a script, a trace or a fixture can see.  Why: a script is code an agent may have just written, and so is a manifest.
29. **Every script runs on a budget, and its trace says what it did.**  Instructions, wall time, memory and requests are capped, and running out ends the run with a typed error.  Each request, program run, store write and log line a script makes is an event under the call that ran it (rules 7 and 14).  Big bodies go to the blob store.  Why: a script is a loop the model wrote, and "what did it do?" should be as easy to answer as for any other tool.

### Design

Made to make tools.  Ask for the outcome, keep the tool.  The mark is an ink gorilla gripping a copper wrench, the thumb crossing the handle; at 16 px it is just the wrench and thumb.  The wordmark is lowercase `thumbs`.

30. **Every status is a real event.**  A line on screen is a `note`, `status`, `http`, `sign_in` or saved tool from the trace.  No percentages, fake logs, typing effects or a mascot that moves to look busy.  Why: the product's claim is that the work is real, and a faked step spends that.
31. **The answer comes first, the tool second.**  A finished request shows the result, then the tool it kept, with Run again and Inspect.  A partial result says what is missing and never wears the done headline.  Lua, requests and logs live behind Inspect.  Why: people asked for an outcome; the tool is the bonus.
32. **Secrets are asked for by the harness, in its own sheet,** never in the chat, and the sheet says the model never sees them (rule 28).  Why: where you type a password is how you know who gets it.
33. **One palette, two appearances.**  Bone (light, the default) and Workshop (dark).  Copper `#F28B54` is making and the primary action, always with ink text on it; as text on bone it is `#9B4524`.  Sage `#A7C6A0` is ready, `#355C3D` as text.  Ink `#202722`, muted `#626E63`, divider `#D6DCD1`; Workshop `#171D1A` with `#222B25` raised.  Native system sans; a serif (Fraunces) only for the wordmark and one headline per screen; monospace only in Inspect.  Space on 4 px; radii 8 buttons (pills where they stand alone), 14 cards, 20 tool cards.  Motion 120, 180 and 240 ms, none under reduced motion.  Color never carries state alone.  Why: a small system kept in one place doesn't drift.

### Connections

34. **Other sites are reached only through Lua connectors.**  A connection to a third-party site is made by a connector (an adapter) in Lua, and its manifest says which hosts, how to sign in and, where a key is powerful, which requests.  That goes for the harness's own reading too: public pages are fetched through the `web` connector.  A sign-in the manifest describes is the connector's, though the harness runs it (rule 28).  Three things aren't connections to a site in this sense: the model that answers (rule 18) and signing in to it, MCP servers the user configures, and what the user's own shell runs.  A connector signs in only when the user asks for something from their account there; looking for another site's API is never a reason, so research uses GitHub signed out even when the vault holds a token.  Why: one place to see, limit and trace everything that leaves the machine.
35. **Every change lands through a pull request, and the agent that opens it sees it through.**  GitHub refuses direct pushes to `main`.  The agent fixes failing checks, answers each review finding with a fix or a reason, then merges with a merge commit, never bypassing a check.  It needs Lloyd's yes first for a new SOW or a change to Purpose or the rules, given in its session or by Lloyd on the pull request, and says there where it got it.  Anything else merges once checks pass.  Why: people decide what changes, and agents do the rest.

## How it works

The first version is on master: a node with sessions, inboxes and a live registry, Pi's tools plus search, MCP, traces you can read and draw, three UIs and a Python driver for benchmarks.

### Parts

| Crate | What it is |
|---|---|
| `thumbs-proto` | The wire types.  serde and nothing else |
| `thumbs-client` | How a client finds, starts and reaches the node: the socket, the lock and `node.json` in `~/.thumbs` |
| `thumbs-core` | The node: sessions, the loop, inboxes, the registry, the trace writer, config.  It defines the `Tool`, `Host` and `Model` traits |
| `thumbs-search` | Tool search (rule 10): the `tool_search` and `tool_call` specs, the `Searcher` trait and the `all` and `lexical` searchers |
| `thumbs-model` | Streaming clients for OpenAI-compatible servers, OpenAI's Responses API and the Anthropic Messages API |
| `thumbs-tools` | read, write, edit, bash, grep, find, ls (Pi's set, in pure Rust), the edit designs (`edit_lines`, `edit_anchor`, `apply_patch`), the agent tools and `tool_put` |
| `thumbs-mcp` | MCP servers as tools, over stdio or streamable HTTP |
| `thumbs-script` | Lua extensions on Lantern: a thread per run, a scheduler that turns host yields into async host calls, `parallel` and `deadline`, JSON across the boundary, and budgets for fuel, wall time, memory and requests.  `Connect` is an adapter's host functions (`http.send`, `cli.run`, `sleep`, `now`, `kv`, `log`) behind its manifest's hosts and commands, with secrets redacted and every step an event.  `FakeNet` answers from fixtures, `Recorder` makes them, and `replay` delivers replies in a recorded run's order.  `capture` cleans what the teaching extension sends.  `api_map` reads a whole web app through the `web` connector and turns what `thumbs-map` finds, and any recordings, into a connector's operations |
| `thumbs-map` | Finds a web app's API in its code: parses its JavaScript, follows each request back through its wrappers to the path, and pulls out GraphQL operations to the letter.  No network |
| `thumbs-trace` | Reading, searching and analysing traces, the HTML pages and the `trace_*` tools the agent uses on itself |
| `thumbs-web` | The node's HTTP endpoint: the WebSocket transport, a live web UI with no JavaScript, and `/capture` for the teaching extension |
| `thumbs-tui` | The terminal client, after Claude Code's, and the one-off runner behind `thumbs -p` |
| `thumbs-mac` | The Mac app (egui), and the bundler that builds `OpposableThumbs.app` |
| `thumbs` | The binary: the session (alone, `-p` or `exec`), `login`, `logout`, `node`, `run`, `tools`, `trace`, `mcp`, `replay` |
| `xtask` | The gate (rule 26) |
| `bench/` | Python: the Polyglot runner, the replay scorer, the token-counting proxy, the Harbor adapter and the `opposablethumbs` driver package |

### Running it

```sh
cargo build --release -p thumbs -p thumbs-mac
target/release/thumbs-mac-bundle          # target/OpposableThumbs.app, with the node inside
```

A local model, through any OpenAI-compatible server.  Gemma 4 on llama.cpp needs `--special`, or its string tool arguments get lost on the way out of the server:

```sh
llama-server -m gemma-4-e4b-it-q4_k_m.gguf --jinja --special -c 65536 --port 8080 --alias gemma-4-e4b
```

Then any mix of these, all on the same session (`main`), in lock step:

```sh
open target/OpposableThumbs.app           # starts the node if none is running
target/release/thumbs                     # the terminal client, which does too
open http://127.0.0.1:7878/               # the web UI
target/release/thumbs node                # or start a node yourself
```

Nobody has to start or stop the node.  There's one per user, on the Unix socket `~/.thumbs/node.sock`, and a client that finds nothing there runs `thumbs node --auto` and waits for it (up to 5 s).  The node holds `~/.thumbs/node.lock` while it runs, so two clients starting at once end up on one node, and the other steps aside.  A node a client started exits once nobody has been attached and no turn has run for `idle_exit` seconds (600 unless the config says, 0 for never), and as soon as no turn is running after its binary is rebuilt, so a rebuild takes effect on the next connect.  Clients reconnect and start a node again on their own.  `thumbs node status` says where it is and `thumbs node stop` stops it; its log is `~/.thumbs/node.log`.  It also serves HTTP on 127.0.0.1:7878 for the web UI and the extension, and goes without when the port is taken, so two users on one machine each get a node.  A node started by hand doesn't idle out, and serves HTTP alone when another node has the socket.

The app opens its session as the assistant (`system_prompt = "assistant"` names that prompt, so any client can ask for it per session): it works as an assistant for the person's sites, which searches for a tool, writes one with `code_run` when none fits, and saves what worked with `code_save` (with `site`, so the tool sits with that site's others) before it answers.  The terminal client's sessions keep the coding prompt, and `thumbs node --assistant` makes the assistant every session's default.  `--view tools|sessions|models` and `--tool NAME` open the app's window there.

The demo and a seven-screen walkthrough are at <https://lloyd.github.io/OpposableThumbs/>, served from the `gh-pages` branch; the Mac app is on the releases page.

### The terminal

`thumbs` works like `claude`: run it in a project for a session, or pass `-p` for one job.  Both start the node when it isn't running, and the session runs in your directory with your environment, which goes to the node with `open` and never into a trace.

```sh
thumbs                                     # a session here
thumbs "fix the failing test"              # one that starts with that
thumbs -p "what does this repo do?"        # the answer on stdout, then exit
git diff | thumbs -p "review this"         # piped input goes before the prompt
thumbs -p --output-format json "..."       # one result in Claude's fields; stream-json is every event
thumbs exec "..."                          # Codex's name for -p
thumbs -c                                  # the newest session in this directory
thumbs -r                                  # pick one to resume; -r ID or --session-id ID for one
thumbs --model gemini                      # a model by name, for this session
```

Piped input that hasn't started after 3 s is skipped with a warning, as `claude -p` does, since a script's stdin can be a pipe nobody writes to.  It opens on the ape with the wrench, drawn in half blocks.  It draws into the terminal's own scrollback, so scrolling, search and copy are the terminal's.  A message goes up a paragraph at a time as it streams, and only what can still change redraws under it: the paragraph being written, the tools running, the working line, the prompt and pickers.  Answers are Markdown, drawn rather than shown as typed: headings, emphasis, code, lists, quotes, rules, tables in box lines that wrap their cells to fit, and links you can click (OSC 8).  A tool call shows as `⏺ Bash(cargo test)` with the first lines of its output under `⎿`.  Calls side by side are one run: while it goes, a line says what's done and the newest call shows open, and once it's over the run folds into one line, as Claude Code's do: `⏺ Read 2 files, ran 3 shell commands · 124k tokens · 12.6s`.  The window's title is the session's goal, named in one to three words.  Enter sends, and queues while the agent works; Esc interrupts; Shift+Enter, Ctrl+J or `\` then Enter make a new line; Up and Down walk history; the basic Emacs keys edit (Ctrl+A, E, B, F, P, N, D, H, T, Alt+B and F by word, and Ctrl+K, U, W and Alt+D cut what Ctrl+Y puts back), though while a write waits for an answer Ctrl+Y allows it and Ctrl+N refuses; Ctrl+O shows tool output in full; Ctrl+C clears the prompt and twice exits.  `/help`, `/clear`, `/resume`, `/model`, `/login`, `/logout`, `/status`, `/cost`, `/mcp` and `/exit` are Claude Code's commands, and a picker narrows as you type.  A secret a tool asks for is typed into the prompt as stars, and goes to the node alone.

Typing while the agent works steers it, and urgent cuts off the model call in flight.  A model call whose stream breaks partway is kept as an `error` event and asked again, at most twice in a turn, since the request itself was fine; one the server refuses ends the turn.  `thumbs run --cwd DIR --json "prompt"` runs one turn headless, and `--continue --session ID` picks a session back up from its trace.

### Connecting a model

With no `[model]` in the config, the Mac app opens on Connect a model: a ChatGPT plan (you approve it in your browser), an Anthropic API key or an OpenAI one; Models and the TUI's `/login` take a Gemini API key from Google AI Studio too, which answers through Gemini's OpenAI-compatible endpoint.  A Gemini key lists models it can't use (closed to new keys, or with no free quota), so each is asked at once and those are left out.  The node lists its models through the `anthropic`, `openai` or `gemini` connector, checks it with a real request, keeps it in the vault (rule 28) and answers with it from the next message on, in sessions already open too.  Which account and model answer is in `~/.thumbs/accounts.json`; the sidebar's foot opens Models, to change it.  With nothing connected, a node uses the local reference model.  A config or flag that names a model wins over all of this.

A key the user's shell exports (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY` or `GOOGLE_API_KEY`) is offered, and not used until they say so.  Claude's Pro and Max plans only sign in to Anthropic's own apps, so Claude takes a key.

`/model` lists the models smartest first, then cheapest, by [Artificial Analysis](https://artificialanalysis.ai/)'s Intelligence Index and its cost per index task (or price per million tokens), and the unrated after them; its title credits them, as their terms ask.  A snapshot of their leaderboard is in the tree (`crates/thumbs/src/ratings.rs`).  A free Artificial Analysis API key, given in `/login` or to the `artificialanalysis` connector's `sign_in`, has the node read their API through that connector at most once a day and keep it in `~/.thumbs/ratings.json`; their `ratings` tool answers an agent the same way.

### Credentials

Every secret (a model's API key, a site's token or password, a session learned in Chrome) is in one vault, which only the harness reads (rule 28).  Nothing else keeps one: not `accounts.json`, the config, a trace or a connector.  What the vault is depends on the build:

| Build | Secrets | Key to them |
|---|---|---|
| Development: anything not signed with a Developer ID, such as `cargo run` and the app as bundled by default | `~/.thumbs/vault-dev.sealed` | In the source.  This is obfuscation: it stops a glance or a `grep`, not someone who has the file.  It never touches the Keychain |
| Release: signed with a Developer ID | `~/.thumbs/vault.sealed`, AES-256-GCM | One item in the login Keychain, `dev.opposablethumbs.vault` |
| Not a Mac | `~/.thumbs/vault.json`, in the clear | None |

All are readable only by their owner, and `THUMBS_VAULT=<file>` uses a plain file instead, for tests.  The node picks by checking its own signature, so there is no switch to get wrong, and the two Mac vaults never mix: moving from one build to the other means connecting accounts again.

A development build stays out of the Keychain because the Keychain gives an item to the app that made it without asking, and knows that app by its signature.  An ad hoc signature is a hash of one build, so to the Keychain every rebuild is a stranger, and it asks.  A Developer ID is the same in every version, so a released app should never ask.  To keep it that way:

- **One item.**  The Keychain asks per item, so it holds the vault's key and never a secret.
- **One program.**  Only the `thumbs` node opens it; the app asks the node.  A second program reading the item would be asked about.
- **One identity.**  Every release is signed with the same team and identifier.  Changing either asks every user again.
- **Only when needed.**  Nothing is read until there's a vault file to open, then once a launch, and everyone who needs it waits on that one read.
- **A no is final.**  If the Keychain is locked or the user declines, thumbs says the vault is locked and doesn't ask for the secrets again, or write over them.

To build a release (notarizing it is a step of its own):

```sh
target/release/thumbs-mac-bundle --sign "Developer ID Application: NAME (TEAM)"
```

### Config

`~/.thumbs/config.toml` (or `--config`) sets the model, the tools, MCP servers and named profiles, and `--profile NAME` switches between them.  A gateway that speaks the Anthropic Messages API looks like this:

```toml
[model]
base_url = "http://127.0.0.1:8080/v1"
model = "gemma-4-e4b"

[profiles.sonnet.model]
kind = "anthropic"
base_url = "https://your-gateway.example"
model = "claude-sonnet-5-5"
api_key_cmd = "your-credential-helper"    # stdout is the key, like a git credential helper

[[mcp]]
name = "echo"
command = "/path/to/an/mcp/server"
```

#### Providers

A provider names an endpoint once, and the node asks it what models it serves when it starts, so a new model shows up without touching the config.  Every model of every provider is a choice in the TUI's `/model` and the Mac app's Models.  This is three gateways that sign requests themselves, so they take no key, only a proxy:

```toml
model = "opus"                        # which model answers, by name

[model_providers.claude]
kind = "anthropic"                    # the Messages API; lists /v1/models
base_url = "http://claude.gateway.example"
proxy = "http://localhost:8888"

[model_providers.gemini]
kind = "vertex"                       # Gemini on Vertex AI; lists Google's catalog
base_url = "http://vertex.gateway.example"
project = "my-project"                # and location, "global" by default
proxy = "http://localhost:8888"

[model_providers.gpt]
kind = "responses"                    # OpenAI's Responses API
discover = false                      # this gateway can't list its models,
models_cmd = "~/bin/gpt-models"       # so a command prints them as JSON
proxy = "http://localhost:8888"
```

`kind` is `anthropic`, `anthropic-bearer`, `openai` (chat completions, which most servers speak, Gemini's API key endpoint too), `responses` or `vertex`.  A provider takes `api_key_env` or `api_key_cmd` for a key, `headers`, and `models`, a list of ids or of `{id, name, base_url, wire}` tables for models served somewhere else or under another name, which is also what `models_cmd` prints.  `exclude` keeps models out by id or by a word in their ids, as `exclude = ["fable"]` does for models an account can see and not use.  With no key nothing is sent, for a gateway that signs requests itself.  Gemini's thought signatures go back with its tool calls, which it refuses without.

A name picks a model the way Claude Code's do: `provider/model`, a model's id, a provider's name (its first model), or a word in ids, which takes the newest model that has it, so `opus` is the newest Claude Opus, `gemini` the newest Gemini and `sol` the newest GPT Sol.  `ANTHROPIC_DEFAULT_OPUS_MODEL`, `_SONNET_` and `_HAIKU_` pin Claude's three words, as they do for Claude Code.  `model` in the config is the default, a model picked in `/model` or Models wins over it, and `--model` wins for one run.  A name no provider serves fails the turn rather than answering with another model.  With no provider configured, `ANTHROPIC_BASE_URL` (with `ANTHROPIC_AUTH_TOKEN` or `ANTHROPIC_API_KEY`, and `ANTHROPIC_CUSTOM_HEADERS`) and `OPENAI_BASE_URL` make one, read the way Claude Code reads them.

A machine's managed config, `/Library/Application Support/thumbs/managed.toml` or `/etc/thumbs/managed.toml`, sits over the user's like Claude Code's managed settings, so an organization can put its gateway there once.

`--tools pi` loads exactly read, write, edit and bash (the benchmark baseline), `all` loads every tool, and `search` starts with `tool_search` and `tool_call` alone (rules 10 and 11).  `disabled_tools = ["bash"]` leaves tools out of the node by name, so an experiment can take one away, such as the shell from a node whose adapters should be the only way in.

Every way the harness differs from Pi is a key, so one build can run as Pi does and then add back one difference at a time.  Left out, each one keeps the harness as it is.  Here they are set the way Pi works:

```toml
system_prompt_file = "~/dev/ot-bench/pi-profile/system.txt"  # or system_prompt; {cwd} and {date} get filled in
tool_text_file = "~/dev/ot-bench/pi-profile/tools.json"      # {"bash": {"description": "...", "input_schema": {...}}}
tool_order = ["read", "bash", "edit", "write"]
error_prefix = false        # "error: " in front of a failed tool's output
reasoning = "keep"          # thinking goes back with each assistant turn; "turn" only since the turn began, "drop" never
on_length = "end"           # a reply that is all thinking, cut off, ends the turn; "nudge" tells it to act, once a turn

[guards]                    # 0 turns a count off
repeats = false             # flag a call that comes back exactly as before
streak_note = 0             # one tool's failures in a row before "stop and look again"
stuck_after = 0             # repeats before the turn ends "stuck"
stuck_after_fail = 0        # the same for a call that failed the same way, nothing changed between
streak_stuck = 0            # one tool's failures in a row before the turn ends "stuck"
streak_idle_stuck = 0       # the same, sooner, when no file changed since the first (any command counts as a change)
exit_code_streak = true     # a command that ran and exited nonzero counts as a failure in a streak

[builtins]
edit = "strict"             # "lenient" guesses at malformed calls, ignores stray spaces and shows near misses
bash_output = "tail"        # Pi's last 2000 lines or 50KB, or "head_tail" for the first 60 and last 40
edit_applied = false        # an edit already in the file (newText of two or more whole lines) succeeds, saying where
edit_aliases = false        # lenient edit mixes key names freely and adds input_file, file_path, search, output_text and the like
edit_context = false        # edit errors show the file with line numbers, or the lines around each match
edit_whole = false          # lenient edit with one newText and no oldText replaces the whole file, inferring a missing path when one file fits
text = "pi"                 # read, write, edit (strict) and bash answer in Pi's exact bytes, as do calls with bad JSON or no such tool
```

Left out, OT sends thinking back within a turn (`reasoning = "turn"`, about what Gemma 4's chat template renders unless llama.cpp asks it to preserve thinking, which it does by default).  That keeps old turns' thinking out of the context, and costs a prompt cache miss at each new turn, back to the start of the last one.  It also nudges once when a reply is all thinking, ends a turn on the second identical failure with nothing changed between (`stuck_after_fail = 2`) or on four failures in a row with nothing changed (`streak_idle_stuck = 4`), and has the three edit switches on.  Its tools answer in its own words (`text = "thumbs"`).  A streak counts model steps, not calls: four lookups sent at once with the same wrong option are one mistake the model hasn't seen yet, so they count once, and any of them that worked resets it.  A turn a guard ends says which in its reason (`stuck: streak_idle_stuck`), and each `tool.returned` says whether the call changed files or ran a command.

Three more switches end a turn sooner or keep its best work.  They're off unless a profile turns them on, since each trades the model's own judgement for a bench's:

```toml
end_after_write = false     # a successful write ends the turn, with no closing reply
[guards]
retry_fail_stop = 0         # in a turn after the session's first, this many failed file-changing calls in a row end it
[verify]                    # the harness runs the tests itself after each file change; off while command is unset
command = "pytest -q"       # or `thumbs run --verify CMD`; run with bash in the session's cwd
score = "counts"            # passed over passed plus failed, from pytest's last summary line or cargo's `test result:` lines; "exit" is 1 on exit 0, else 0
timeout_secs = 120
stop_after_no_gain = 0      # once anything passes, this many changes in a row that don't beat the best end the turn
restore_best = false        # a turn that ends below its best score puts back the files it had then
```

Exit 0 from the verify command ends the turn, and a timeout scores 0.  A cancel or an urgent message stops a verify run, as it would a model call, and a stopped run scores nothing, so the turn's end scores the files again before it decides on a restore.  A cancelled turn is never restored, since a cancel means stop touching things.  The model never sees a verify run: each is a `verify.ran` event, and a restore is `files.restored`.  Their turns end `done: end_after_write`, `stuck: retry_fail_stop`, `done: verify passed` or `done: stop_after_no_gain`.  `bench/run_polyglot.py run --ot-verify` has thumbs call back into the bench (`run_polyglot.py verify`), which scores the work the way the bench will: with the exercise's own tests in place of whatever the model did to its copies, and cargo's `--no-fail-fast` for partial credit.

Pi's prompt and tool text aren't ours to commit, so `python3 bench/pi_profile.py` pulls them out of a Pi session into `~/dev/ot-bench/pi-profile/`, and `bench/run_polyglot.py run --agent ot --thumbs-config FILE` runs one ablation into `runs/ot-<file name>-<timestamp>`.

### Subagents

`agent_spawn {name, task, tools, budget}` starts a subagent (rule 13): a session on the same node that works on its task and sends each reply to its parent's inbox.  `agent_list` shows the ones running, `agent_send` talks to one, and `agent_stop` stops one of your own children and closes it, mid-call if need be.  A stopped child sends nothing more.

`budget = {turns, steps, tokens, minutes}` caps what a session spends over its life; any part left out is unlimited.  Steps (model calls) and tokens are checked before each model call, and a timer cuts off a call in flight when time runs out.  Running out ends the turn with `budget: <part>`, which the parent reads like any other ending, and closes the session.  `turns = 1` is a child that replies once and is gone.  A closed session emits `session.closed` with why, leaves the node and takes its children with it.  Its trace stays.  Budgets are session config, so a profile can set one for every session.

### Tool chests

`[tools] chests = "source"` groups the node's tools into chests, one per MCP server or adapter (E3), and `"domain"` one per domain, falling back to the source (E4).  Each chest is a text tool, `chest_<name>` taking `{text, respond_with}`, whose description lists what's in it.  Sessions start with the chests and the search builtins.  Calling one asks a tier-two agent that starts with that chest's tools: a session under the caller with the prompt in `thumbs_tools::chest::TIER_TWO`, which does the job, replies, and closes.  Its reply is the call's result, never mail in the caller's inbox (`Host::ask_agent`), and its trace sits beside the caller's, so a run's tokens are the sum of every session's `turn.ended`.

### Code mode

`code_run` runs a Lua script that calls tools (E6): `tools.call(name, args)`, or `tools.<name>{...}`, calls any registered tool, loaded or not, as a child of the run, and returns its result decoded from JSON when it is JSON.  A failed call raises an error that `pcall` catches, and `parallel{f, g}` makes calls at once.  So a job that takes five tools takes one turn, and only what the script returns goes back to the model.  `code_save` keeps a script that worked as a tool (`ToolSource::Code`), found and called like any other, and writes it to `~/.thumbs/scripts/<name>.lua` with its spec on the first line, so the next node has it too.  A script can't start another `code_run`, and a run gets five minutes and 200 calls.  For the experiment, a profile starts with the search builtins and code mode:

```toml
[profiles.code.tools]
start = ["code_run", "code_save"]
```

### Adapters

An adapter is a directory: `adapter.lua` returns its manifest, and `tools/<name>.lua` holds each saved tool.  The node loads every adapter under `~/.thumbs/adapters/` and under each path in `adapters = ["..."]` in the config; one that won't load is reported and skipped.  `adapters/demo` is a synthetic one:

```lua
return {
  name = "demo",
  hosts = {"api.example.com"},                -- the only hosts its scripts can reach
  base_url = "https://api.example.com",
  operations = {                              -- one tool each: demo_events {team, from, to}
    events = {path = "/teams/{team}/events", query = {"from", "to"}, description = "..."},
  },
  tools = {next_events = {description = "...", input = {type = "object"}}},  -- tools/next_events.lua
}
```

A manifest can say how to log in, and the harness does it for every script (rule 28):

```lua
auth = {
  login = {url = "https://app.example.com/api/login",        -- POST unless method says otherwise
           headers = {["Content-Type"] = "application/json"},
           body = '{"email": "{{cred:email}}", "password": "{{cred:password}}"}'},
  token = {json = "auth.access_token"},   -- or {cookie = "sid"}, or {header = "X-Token"}
  send = {header = "Authorization", prefix = "Bearer "},     -- the default for a token that isn't a cookie
  renew = {401},                          -- statuses that mean log in again; the default
}
```

The placeholders are filled from the vault, escaped for the body's type, and only in the login: a script that writes `{{cred:password}}` sends exactly that.  The harness logs in when it has no token, adds it to each request to the adapter's hosts, and on a `renew` status logs in once more and retries, so the script never sees a 401.  Parallel branches that all fail log in once between them.  The token is kept in the vault, and every vault value for the adapter is redacted from what a script, a trace or a fixture sees.  A login is an `auth` step in the trace, with its status and no body.

A script's writes are confirmed before they're sent.  Any request but a GET is a write, except a GraphQL query, and a GraphQL mutation is one however it's sent.  A manifest's `reads = {"POST /search/*"}` names other requests that only read, in `only`'s form; a GraphQL query the server holds by hash says nothing of itself, so it's a write unless `reads` covers its path.  The node asks every client with a `confirm.asked` event, which carries the connection and the request as `METHOD host/path`.  The first `confirm {ask, allow}` decides, and `confirm.settled` takes the prompt down: a sheet in the Mac app, Ctrl-Y and Ctrl-N in the TUI, two buttons in the web UI.  A write nobody allows is never sent: `http.send` raises an error the script can catch, and the trace keeps a `denied` step.  With no client attached there is nobody to ask, so a write is refused, and a run cancelled while it asks takes its prompt with it.  The time a person takes to answer isn't charged to the run's wall budget.  A sign-in is the harness's own request, not a script's write.  The node's config can settle it for every script:

```toml
[extensions]
writes = "ask"      # the default; "allow" sends writes unasked, as a headless run needs, and "deny" refuses them all
```

Operations and saved tools are registry tools named `<adapter>_<name>`, with the manifest's hosts as their domains, so `tool_search` finds them like any other.  `run {connection, source, args}` runs a script the model writes against any loaded adapter, and `tools.put` with the source `{"type": "script", "adapter": "demo", "source": "..."}` saves one as a tool.  Each request, store write and log line is a `script.step` event under the call, with bodies in blobs, and the last step says what the run used.  `thumbs tools` lists them all.

### Connectors that ship with thumbs

Four are in the binary, from `adapters/` (rule 34).  What's saved under the same name, by `tool_save` or by mapping the whole GitHub API with `adapter_map`, adds operations and tools, and can't change their hosts or sign-in.

- **`github`** has two paths.  Signed out, always: `github_find_repos`, `github_find_files`, `github_find_in_files` and `github_read_file`, which are what a researcher gets.  They're marked `public = true` in the manifest, so they never carry a token.  As the user, after `sign_in`: `github_search_code` and `github_get`.  A researcher for another site can't sign in to GitHub or use a token already in the vault.
- **`anthropic`** and **`openai`** check a model's key, and answer what the API has cost: `anthropic_spend` and `openai_spend {days}` or `{since}` give the total, each key's share, and the key thumbs uses by model.  Only an admin key can read spend, so `sign_in` asks for one, tries it, and keeps it only if it works.  It's apart from the key that answers, which no script can use.  A manifest's `only` lists the requests its scripts can make, here a few GETs.  Anthropic gives admin keys to organizations, not individual accounts, and a ChatGPT plan has no spend to show.
- **`web`** reads public pages for the harness's own tools: `fetch`, `site_scan` and `adapter_map`.  It reaches any host, so it only GETs, has no sign-in, and isn't one a script can run on.

### Connecting a site with a published API

A site that publishes an OpenAPI description needs no capture.  `adapter_map {name, spec_url}` reads the description and writes `~/.thumbs/adapters/<name>/adapter.lua` with one operation per method and path, every one a registry tool: GitHub's is 1,288 tools, a 356 KB manifest Lantern loads in about 10 ms.  Mapping again keeps the tools saved on top.  `adapter_ops {adapter, query}` searches a connection's operations, `adapter_test {adapter, source, live}` runs a script against them, where `ops.pulls_list{owner = "lloyd", repo = "lantern"}` calls an operation, and `tool_save {adapter, name, description, input, source}` keeps a script as `<adapter>_<name>`, the tier a model writes on top of the operations, in the same Lua.  Operations that need no account, such as public data, work before anyone signs in.

`adapter_map` takes the site's domain (`{name: "stripe", site: "stripe.com"}`) or the description's URL.  Given a domain, the harness looks in the public API directory at api.apis.guru, then at `openapi.json`, `swagger.json` and the like on the site and on `api.<site>`.  Swagger 2.0 descriptions map too.  A site that publishes none gets an answer that says so and points at `adapter_research` (below).

`sign_in {connection}` signs in with the device flow: the harness asks the site for a code, every client shows it as a `sign_in` step, the user approves it in their own browser, and the token goes to the vault and is sent on each request to the connection's hosts, never shown to a script, a trace or the model (rule 28).  How a host signs in is node config, since the OAuth app is the user's, not the tree's:

```toml
[sign_in."api.github.com".device]
code_url = "https://github.com/login/device/code"
token_url = "https://github.com/login/oauth/access_token"
client_id = "Ov23li..."          # a GitHub OAuth app with device flow enabled
scope = "repo read:org"
```

With no OAuth app, a token you already have works too: give the host a sign-in that only says how to send it, and put the token in the vault yourself.  On macOS the app asks for it when a tool signs in; elsewhere it goes in `~/.thumbs/vault.json`.  The harness sends it on each request and never runs the device flow:

```toml
[sign_in."api.github.com".send]
header = "Authorization"
prefix = "Bearer "
```

Or let `sign_in` ask for it: give the host the page where a token is made, and `sign_in` opens that page and asks for the token in the client's sheet, the same way `credential_ask` does, then keeps it in the vault:

```toml
[sign_in."api.github.com"]
page = "https://github.com/settings/personal-access-tokens/new"
```

Each step a client should show as it happens is a `status` step: "Building a connector for github", "Mapping 1288 operations from api.github.com", "Signed in to github", "Saved github_open_pulls".  The Mac app shows them as lines of their own, the code in a card, and a run of tool registrations, replacements or requests as one line.  It has three places in a dark sidebar.  Ask is the chat, where a turn that is making a tool gets the build panel: a stage track (Find, Connect, Sign in, Check, Save), the newest real lines, and counts of operations mapped, requests and seconds.  Tools lists every tool by connection, saved ones first, and shows the picked one's inputs, hosts, runs this session and source, which a client gets with `tool_source {name}` (the answer is `{name, language, source}`: Lua for a script, `sh` for a command, none for a tool built into the node).  Sessions shows each session's roll-up (wall, model and tool time, calls, requests, tokens, cache) and a waterfall of a turn: model calls, tool calls and the requests under them, and researchers from spawn to report, all from the events the session already records.  `demo/connect.txt` is the prompt for a session that does all of this on its own; start it with a start list, so a thousand tools stay out of the prompt and are reached with `tool_search`:

```toml
[profiles.connect]
system_prompt_file = "~/dev/OpposableThumbs/demo/connect.txt"
[profiles.connect.tools]
start = ["adapter_map", "adapter_ops", "adapter_test", "tool_save", "sign_in", "adapter_research"]
```

### Connecting a command-line program

A program that already reaches a service, signed in on its own, can be an adapter too.  An operation names a `command`, the program and the words that start it, and the `options` it takes, each with a JSON schema type, a description and whether it's required:

```lua
operations = {
  log = {command = {"git", "log", "--format=%h %s"}, description = "Recent commits",
         options = {max_count = {type = "integer"}, author = {type = "string"}}},
},
```

The options are the tool's input schema, and the harness builds the argv: one `--flag=value` per option given (a bare `--flag` for true, `flag` in the option when it isn't `--name` with `_` as `-`, `repeated = true` to repeat the flag per element instead of comma-joining), followed by `positional = N` options in order and then `--` with any `rest_prefix` words and `rest = true` trailing args, so a value never becomes a flag or a word of its own.  An option with `stdin = true` pipes its text to the program's stdin instead.  An option the manifest doesn't name, or a required one left out, is refused before anything runs.  A command marked `write = true` is confirmed before it runs under the same `[extensions] writes` policy as an HTTP write (rule 28), and `timeout_s` on an adapter, operation or saved tool raises its wall-time budget past the 30 s default when a command waits or copies files.  `ops.log{max_count = 5}` runs `git log --format=%h %s --max-count=5` and returns `{code, body}`, the body decoded when it's JSON, with `stderr` too when there is any, since a program that worked may still say there's more or that it ignored an option.  A script can call `cli.run(name, options)` with an operation's name, and nothing else runs: there is no way to hand the harness an argv.  Since a manifest is code an agent may have written, a program runs only when the node's config names it (rule 28):

```toml
programs = ["git", "/opt/tools/bin/club"]   # a path allows its file name too, whatever the PATH
```

Each run is a `cli` step under the call, with its output in a blob, and counts against the run's requests.  A CLI that describes its own commands can be mapped by a generator outside the tree into one adapter per command group and one operation per command, and `tool_save` keeps tools written on top of them beside the adapter they came from, wherever it was loaded.  A node with tens of thousands of operations loads them a few adapters at a time, builds each operation's spec only when the registry asks for it, and shares specs between the registry and every search.

### Researching a site

A site with no API description gets a researcher.  `adapter_research {site, name, goal}` starts a subagent on a model that can search and read the web (Anthropic's server-side `web_search` and `web_fetch`, which an Anthropic model gets from `server_tools`).  It looks for a description on the site or on GitHub and hands it to `adapter_map`, else writes a manifest from the docs, else from an open source client that already calls the site's private API, and as a last resort says what to capture with the extension.  It tests its tools live, then reports to the inbox of the session that started it.  Its `note` lines, statuses and requests show in that session too, so a client watching one session sees the research go by.

Besides the model's own search, it has the `github` connector's signed-out tools, since public GitHub is where unofficial clients of a private API turn up, and `fetch`, which reads any public https page or file, with no cookies or tokens, HTML as text, where the model's web fetch only opens URLs already in the conversation.

It never asks for a secret in words.  `credential_ask {connection, name, why, url}` asks for it outside the chat, with a link to the page where the user makes it, then puts the answer in the vault under `token` or `cred:<field>`; the model learns only whether it was saved.  The node asks the client watching the session, or the nearest session above it that someone watches, with a `secret.asked` event (no value in it), and the client answers with a `secret` message the node hands to the waiting tool and never records; the value's type prints as stars.  The Mac app shows it as a sheet.  With no client attached, a native dialog asks on macOS; elsewhere the answer says how to store it in `~/.thumbs/vault.json`.

The researcher's model is merged over the session's, so it keeps the key and endpoint:

```toml
[profiles.connect.research.model]
model = "claude-opus-5-5"
effort = "high"
server_tools = ["web_search", "web_fetch"]
```

A paused server-tool turn (`pause_turn`) is sent back and resumed inside the client, so the loop sees one finished turn, and search results and citations go back to the model verbatim.

### Teaching it a site

`extension/` is a Chrome extension that shows a node a site's API.  Load it unpacked (`chrome://extensions`, developer mode, "Load unpacked"), open the site, and press Start in its popup with a capture name and the node's address (`http://127.0.0.1:7878` by default).  Then sign in fresh and use the site as usual.  It attaches Chrome's debugger to that tab alone, so Chrome shows a bar saying so, and closing the bar ends the capture.

It sends each fetch, XHR and form post, with its response, to the node's `/capture` as a `capture.put`.  The node takes these only over loopback and only from an extension's origin, so a page in another tab can't feed it.  It takes every secret out before it stores anything (rule 28): a login's email and password become `{{cred:email}}` and `{{cred:password}}`, and auth headers, cookies, tokens in bodies and queries, and anything shaped like a JWT become `{{secret:NAME}}`, named for where the value first appeared.  The values go to the vault (Credentials, above), under the capture's name.  Browser boilerplate headers are dropped too.  What's left goes to `~/.thumbs/captures/<name>.jsonl`, one exchange a line.  Captures of real accounts stay out of the tree (rule 19).

Then ask for tools: `adapter_learn {capture, goal}` starts a builder subagent (rule 13) and returns at once.  The builder reads the capture with `capture_read`, writes `adapter.lua` and its tools with `adapter_write`, and tests them with `adapter_test`, first on fixtures made from the capture with no network, then live, until the goal's tool gives the right answer.  It reports to your inbox, and closes after three turns, 120 model calls, 4 million tokens or 30 minutes, whichever comes first.  Learned adapters go to `~/.thumbs/adapters/<capture>/` with their fixtures, outside the tree (rule 19), and their tools are registered as they're written.  A session that opened before them reaches them through `tool_search` and `tool_call` (rule 11), so a session that will learn tools should start in search mode or with a start list, which keeps both.  An `adapter_write` that doesn't load leaves the last one that did.

`thumbs node --test-site` also serves a made-up club schedule site at `/site/`, with a JSON login (the account and password are printed, since they're test data), a bearer token and a session cookie, team events by date, and `POST /site/api/expire` to make every token stale.  A manifest reaches it as `127.0.0.1:PORT`: plain http is allowed only to a loopback host and port the manifest names.  `crates/thumbs/tests/learn.rs` runs the whole flow against it.  A second app at `/site/hub/` is built like many real ones: a webpack bundle with an OAuth client config, the schedule's calls only in a chunk loaded on demand, and an identity provider's sign-in of four requests (password check, authorize redirect with PKCE, token, exchange), for the researcher to find from the app's own code.  

### Traces

Every session writes `~/.thumbs/traces/<session>.jsonl`, with payloads in `blobs/`.  `thumbs trace ls | show | why | calls | stats | search | html` reads them, and a running node serves the pages at `/traces`.  The page for a session has a timeline of every model and tool call, each turn's cost, prompt cache use per call, the tool sequence, the conversation and the causal tree.  The agent reads its own traces with `trace_list`, `trace_search`, `trace_show`, `trace_why` and `trace_stats`.

### Tool search

The `lexical` searcher ranks a tool by BM25 over its name, description and domains, against what a search says it's looking for, its goal and its domains, and returns the best 6.  A tool can also carry `keywords`, the words a person might use to ask for it (an operation's `keywords` in a manifest): they go in a second index whose ranking is fused with the first by reciprocal rank, so they help a search find the tool without watering down its description, and the model never sees them.  Each index also ranks `looking_for` alone, and all the lists are fused, so what the tool should do counts for more than the goal and domains around it, whose words would otherwise outvote it.  Tools with the same description are one tool under several names (a program keeps its old commands working), so a search shows the first that ranks and spends none of its 6 on the rest.  A search whose `looking_for` names a tool, every word of its name but the first (`pulls list` for `github_pulls_list`), gets it first, since agents name the commands they know, and one whose name is written out word for word goes ahead of one whose words are only scattered through the request.  `tool_search` asks the model to name the tool or command when it knows it, so naming has something to work with, and asks for one kind of tool at a time: a task that needs two different lookups makes two searches, in one turn if it likes, since one search that names both finds tools for whichever words win.  When a node's tools come from at most 100 systems (an adapter or an MCP server each), `tool_search`'s description names them, each with the first sentence of what it says it holds (an MCP server's instructions, an adapter's description), so a model can tell the system it means from lookalikes, and a search whose `domains` name one of them shows only that system's tools, narrowed before the named tools go first so that lookalikes elsewhere can't take their places.  It keeps one inverted index per ranking while the registry stays the same, so a search over tens of thousands of tools touches only the tools that share a word with it.  `[tools] schemas = 3` sends the input schema with only the first three of a search's tools, the rest as name and description; searching one's exact name brings its schema.  Schemas are most of what a search costs, so on a big node that cuts a search's text about in half.  A tool whose spec is cheap to make again (an adapter's operation) is kept slim in the registry, with no schema until a session needs it.

`thumbs search` is the bench for searchers, as `replay` is for edit tools: it reads `tool_search` requests on stdin, one JSON object a line, and prints how each `--variant` ranks the node's tools for each.  No model is called, so a design is scored over hundreds of requests in seconds.  `--extra FILE` adds search-only text to tools, and `--k1` and `--b` set BM25's two knobs (the searcher's own by default); `core` is exactly what the searcher does.

```sh
thumbs search --variant list
thumbs --config big.toml search --variant core --variant looking_for --k1 1.2 --b 0.75 < requests.jsonl > ranked.jsonl
```

The searcher's settings came from that bench on a private set of 31,161 tools and 157 real searches, each labeled by hand with the tools that answer its task: k1 2 and b 1 put a right tool in the top 8 for 76% of them, against 73% at BM25's usual 1.2 and 0.75.  Two ideas that looked good on requests a model wrote from the tools' own descriptions lost on real ones, so they aren't in: adding the input schema's property names (54%) and matching adjacent words joined (59%).  On a later set of 415 real searches, keywords a model wrote for each tool from its description took a right tool in the top 3 from 59% to 70% and in the top 8 from 75% to 81%; sessions on the same node passed as many tasks with fewer model calls and tokens.  Showing a tool once under its several names moved a right tool into the top 5 for 77% of them, against 76%.  Six results instead of eight held a right tool 80% of the time against 81%, and sessions on all three model sizes passed as many tasks with 3-6% fewer tokens in; five made the smallest model search again.  On 3,292 real searches, putting a named tool first took a right tool in the top 3 from 72% to 75%, where a separate ranking over names alone took it down to 69%.  Of the tools a search names, putting the ones written out word for word ahead of the ones whose words are only scattered took the top 3 from 67% to 74% and the top 8 from 82% to 89% on 725 searches from six tasks nothing had been tuned on ("groups I am a member of" names `member list` too, which had pushed `group list` out of the first three), and changed nothing on the 3,292.  Fusing in a ranking of `looking_for` alone took a right tool in the top 3 from 75% to 78% and in the top 8 from 86% to 89% (from 69% to 72% in the top 3 for a node with no keywords).  On 725 searches from six tasks added after it was chosen, it was even at the depths a search shows (top 5 80%, top 8 82%) and lost 3 points in the top 3, and sessions on all three model sizes passed as many tasks or more.  Asking in `tool_search`'s description for the tool's name when the model knows it took the searches that name a command from 12% to 18% for the smallest model and 36% for the middle one, and the smallest model's sessions passed as many tasks writing 8% fewer tokens.  On a public benchmark of 31,232 tools in 60 systems, most of them lookalikes holding part of the records with their own ids, naming the systems took the smallest model from 47 to 54 right of 60 (two tries at 30 tasks) and the largest from 55 to 57, and changed nothing at 286 tools in 6 systems (57 and 58, 59 and 60).  The smallest model had been mixing tools from lookalikes whose ids don't match and giving up.  Letting `domains` pick a named system took the smallest model on to 57 of 60 there, with 48k tokens a task against 53k, and 59 at 286 tools.  Adding what each system holds took it to 59 of 60 in 9.2s and 40k tokens a task, and the largest to 60 of 60 in 13.0s and 29k (Codex, on its own model: 60 of 60 in 14.5s and 96k).  Narrowing to that system before the named tools go first, rather than after, took the middle model from 57 to 59 of 60 at 31,232 tools, in 9.8s and 27k tokens a task against 12.2s and 36k: three lookalikes' `list_tickets` had taken the named places, the narrowing then dropped them, and the system's own `search_tickets` fell to 12th.  The smallest model held 59 of 60 in 8.3s and 31k tokens against 9.2s and 40k, and at 286 tools the two got 60 and 59 of 60.  Counting a word the request says twice as two, as BM25 was first written, rather than one, took a right tool in the top 3 from 78% to 80% and the top 8 from 89% to 91% on the 3,292, and the top 3 from 74% to 78% on the 725.  Sessions on all three model sizes passed as many tasks in the same time and tokens, and all three got 60 of 60 at 31,232 tools.  Two more ideas lost on the 3,292: folding plurals (top 8 down to 73%) and leaving the old names out of the corpus instead (top 1 down from 50% to 45%: the old names are words people search with).

`thumbs -p --session-id NAME TEXT` opens that session if it isn't open, so a script can keep one node running and send each job to a fresh session.  `thumbs login` and `thumbs logout` open the session on `/login` and `/logout`.

### Replay

`thumbs replay` is the tool design bench: it goes back to the model calls in recorded traces that changed a file, rebuilds the files as they were (the starting files plus every earlier successful write and edit), asks the model again with another prompt and tool set, and scores the call it makes.  That's one model call per sample instead of a whole task.  A design is a config file, so the one that wins goes straight into a full run with `--thumbs-config`.  `[builtins] edit` picks the edit tool: `lines` (`edit_lines` replaces a numbered line range, and `read` numbers lines), `anchor` (`edit_anchor` names lines by number and a two-letter hash of their text, which `read` shows, and refuses a stale one) or `patch` (`apply_patch` takes a unified diff and matches its context loosely).

```sh
thumbs --trace-dir RUN/ot-traces replay points --first-change-only
thumbs --trace-dir RUN/ot-traces replay run --stub-root ~/dev/ot-bench/polyglot-benchmark \
  --design a.toml --design b.toml --samples 4 --first-change-only --out OUT
python3 bench/replay_score.py OUT          # runs each exercise's tests on what every call left
```

The history before a point stays as recorded, earlier tool calls included, so a design meets calls to tools it doesn't have.  `--first-change-only` keeps the points with no earlier file-changing call, and earlier `read` results are shown the way the design's own `read` shows them.  A point after a shell command that might have changed files is flagged `impure`, since the rebuild only knows about writes and edits.

### Where it stands against Pi

gemma-4-e4b (Q4_K_M) on llama-server, the 25-task Aider Polyglot subset in `bench/polyglot_subset.txt`, two attempts per task, two runs of each harness side by side at 3 tasks each, default sampling.  thumbs runs with `bench/polyglot.toml`: its defaults plus the two stop rules that are off by default (`end_after_write`, `guards.retry_fail_stop = 2`) and `max_tokens = 8192`.  Pi 1.8.0 runs with its own.

| | Pi | thumbs |
|---|---|---|
| mean share of tests passed | 0.149 | **0.240** |
| total output tokens | 375k | **356k** |
| total tokens | 2.68M | **1.64M** |
| median requests per task | 6.5 | **5.5** |
| total wall time | 12,448 s | **11,708 s** |
| median CPU seconds per task | 11.6 | **0.21** |
| peak RSS | 229 MB | **120 MB** |

thumbs comes out ahead on all seven in this race.  The share of tests passed (paired 90% interval +0.003 to +0.180) and total tokens (-39%) are clear.  Output tokens, requests and wall time are ahead too, but their intervals include zero, and the race hasn't been repeated yet.  Peak RSS counts the agent's child processes; thumbs itself sits near 9 MB per run.  Neither harness fully solves a task on this model.

```sh
llama-server -m gemma-4-e4b-it-q4_k_m.gguf --jinja --special -c 262144 -np 8 --port 8080 --alias gemma-4-e4b
python3 bench/run_polyglot.py run --agent pi --pi-bin <pi> --subset bench/polyglot_subset.txt --repeat 2 --jobs 3
python3 bench/run_polyglot.py run --agent ot --thumbs-bin target/release/thumbs --thumbs-config bench/polyglot.toml \
  --subset bench/polyglot_subset.txt --repeat 2 --jobs 3
python3 bench/run_polyglot.py compare <pi run dir> <thumbs run dir>
```

### Driving it from Python

`bench/python/opposablethumbs` runs `thumbs node --stdio` and speaks the protocol, for benchmark adapters (rule 1).  With `PYTHONPATH=bench/python`:

```python
import opposablethumbs
turn = opposablethumbs.run("make the tests pass", cwd="/tmp/task")
print(turn.text, turn.tokens_in, turn.cached)
```

### The gate

`cargo xtask check` runs format (Rust, and Lua in Lantern's layout, which `cargo xtask lua` applies), clippy, every test and the tree rules, and `.claude/settings.json` runs it before commits and pushes.
