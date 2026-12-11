# One `thumbs` binary that feels like Claude Code, with a node that starts and stops itself

- owner: Lloyd
- amendment: yes, rule 3 - Lloyd approved it on 2026-12-11

## TL;DR

**Goal:** type `thumbs` and get a clean terminal agent that looks and works like Claude Code, on Anthropic or GPT models, with `thumbs -p "..."` for one-off jobs.  Nobody starts or stops a node by hand: every client starts it when it isn't running, and it exits when nothing has used it for 10 minutes.

**Context:** the node and the clients exist, but you have to run them yourself.  The Mac app starts a node and leaves it running forever (`crates/thumbs-mac/src/launch.rs`), the TUI only connects, and the TUI is its own binary with its own keys.  Reaching the AI gateway takes four hand-written lines per profile.

**In:**
- A node that every client starts on demand, over a per-user Unix socket, and that exits after 10 idle minutes
- One binary: `thumbs` is the TUI, the one-off runner, the node and the existing tools
- A TUI that copies Claude Code's look, keys and slash commands, minimal for now
- `thumbs -p` one-off runs through the node, with stdin, output formats and exit codes
- Anthropic and GPT (chat completions and the Responses API) from the config, several providers at once, `/model` and `/login`
- The settings Claude Code reads for its model (base URL, key, headers, proxy), plus a managed config layer, so a private preset makes the gateway one file

**Out:**
- Permission prompts and approval modes.  Thumbs doesn't ask before tools run today, and this SOW doesn't change that
- `@` file mentions, `!` shell mode, `#` memory, rewind, themes, vim mode, custom slash commands
- The gateway preset itself: it names private hosts, so it lives in the private kit, outside the tree (rule 19)
- The Mac app's look.  It only changes how it finds and stops the node

## Decisions

- **Follow Claude Code, then Codex, then invent.**  The flags, the keys, the slash commands and the screen copy Claude Code.  Where Claude has nothing (several providers, a `login` subcommand, `exec`), take Codex's.  Where the two collide, Claude wins.  We invent only what neither has: a node shared by several clients.
- **One binary, picked by argv.**  `thumbs` with no subcommand is the TUI, and `thumbs node` is the node.  A client starts the node by running its own executable again (`current_exe() node --auto`), detached in its own session, never by forking, since a fork under a tokio runtime isn't safe.  The Mac app stays a separate GUI binary and starts the `thumbs` it bundles.
- **Rule 3 makes room for `thumbs-client`.**  How a client finds, starts and reaches the node is one small crate that the TUI, the binary and the Mac app share, instead of three copies of `launch.rs`.  A UI depends on `thumbs-proto` and `thumbs-client` and nothing else from the engine.
- **A per-user Unix socket, like tmux.**  The node listens on `~/.thumbs/node.sock`, and clients use it.  TCP on 127.0.0.1:7878 stays for the web UI and the browser extension, and failing to bind it is a warning, so two users on one devserver each get a node.
- **One node, decided by a lock.**  The node holds `~/.thumbs/node.lock` for its whole life and only then binds the socket, removing a stale one.  A client that can't connect starts a node and retries for 5 s.  When two clients start nodes at once, the one that doesn't get the lock exits, and both clients reach the winner.
- **A node it started exits after 10 idle minutes.**  Idle means no client attached, no turn running, no job, no subagent and no secret waiting for an answer.  `idle_exit` in the config changes it, and `0` means never.  A node started by hand with `thumbs node` doesn't idle out unless asked, so a bench or a debug session keeps it.  Sessions are in their traces, so the next client gets them back.
- **A rebuilt binary replaces its own node, nobody else's.**  `node.json` says which binary and build the node is.  A client started from that same path, now rebuilt, stops the node when no turn is running and starts its own, so a rebuild takes effect without anyone stopping anything.  A client from another binary uses whatever node answers, as long as `Welcome`'s protocol version matches, so a dev-tree CLI and the installed app never take turns replacing each other's node.
- **One-off runs go through the node, always.**  `thumbs -p` opens a session on the shared node, so it shares warm tools and MCP servers and shows up in `/resume` and the app.  `thumbs run` stays the embedded, in-process run that benches drive (rule 5).
- **A session runs in the client's directory and environment.**  `Open` gains the client's env next to `cwd`, and the session's tools run with both.  Otherwise a node the Mac app started would run `bash` with the app's PATH.  The env never goes in a trace (rule 28).
- **Open resumes from the trace.**  `Open` for a session that isn't loaded resumes it from its trace, as `thumbs run --session` already does, so `-c` and `-r` work after the node has idled out.
- **Providers copy Codex's config.**  Claude has one provider, so several at once copy Codex: `[model_providers.NAME]` holds `kind`, `base_url`, `proxy`, `headers` and the key settings, and `model_provider` and `model` pick one.  `[model]` keeps working as it is, so existing configs and bench profiles don't change.  `kind = "responses"` reaches OpenAI's Responses API from the config.
- **Model settings copy Claude Code's.**  `ANTHROPIC_BASE_URL`, `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_CUSTOM_HEADERS`, `OPENAI_BASE_URL` and `OPENAI_API_KEY` fill in a provider when the config doesn't.  `opus`, `sonnet` and `haiku` are aliases, with `ANTHROPIC_DEFAULT_*_MODEL` overriding them, as in Claude.  A provider with a `proxy` that does the auth needs no key.
- **Managed config, as Claude reads it.**  `/Library/Application Support/thumbs/managed.toml` (or `/etc/thumbs/managed.toml`) sits above everything else, like Claude's `managed-settings.json`.  The private kit's gateway preset goes in the user's config by default, so setting it up needs no sudo.
- **The TUI draws inline, in the terminal's own scrollback.**  Claude Code and Codex both do: finished messages print above, and only the prompt, the status and pickers redraw at the bottom.  So scrolling, search and copy are the terminal's, and PgUp/PgDn and the alternate screen go.
- **The working line shows real numbers only (rule 30).**  Claude's line shape stays: `✻ Working… (12s · ↓ 1.2k tokens · esc to interrupt)`.  Its made-up verbs go, and the glyph doesn't animate.  Time and tokens come from events.

## What the TUI copies

- **Screen.**  A small welcome box (wordmark, model, cwd, `/help for help`).  User turns as `> text`.  Assistant text and tool calls start with `⏺`, a tool call shows as `Name(args)` with `⎿` and the first lines of its result, `… +N lines (ctrl+o to expand)`.  A rounded input box with `>`.  A hint line under it: `? for shortcuts` on the left, the model on the right.
- **Keys.**  Enter sends, and while a turn runs it queues the message in the inbox (rule 12).  Esc interrupts.  Ctrl+C clears the input, and twice exits.  Ctrl+D on an empty prompt exits.  Ctrl+O shows tool output in full.  Up and Down walk history.  Shift+Enter, Ctrl+J and `\` then Enter add a newline.  Ctrl+U deletes to the start of the line, as in Claude, so the urgent steer key goes: Esc and then typing does that job.
- **Slash commands,** with Claude's filtered popup as you type: `/help`, `/clear` (a new session), `/resume`, `/model`, `/login`, `/logout`, `/status`, `/cost`, `/mcp`, `/exit`.  Others come when thumbs has the feature behind them.
- **Secrets.**  A `secret.asked` event becomes an inline masked prompt that says the model never sees the value (rule 32).

## What the command line copies

| Command | From | Does |
|---|---|---|
| `thumbs` | both | TUI, starting the node if needed |
| `thumbs "fix the test"` | both | TUI with a first prompt |
| `thumbs -p "..."`, `thumbs exec "..."` | Claude, Codex | One-off: answer on stdout, exit code says if it worked, piped stdin goes before the prompt |
| `--output-format text\|json\|stream-json` | Claude | `json` uses Claude's result fields where thumbs has the data, `stream-json` is thumbs's own events, one a line |
| `-c/--continue`, `-r/--resume [id]`, `--session-id NAME` | Claude | Pick up a session |
| `--model`, `--profile` | Claude, Codex | Alias, full name or profile |
| `thumbs login [provider]`, `thumbs logout` | Codex | The same accounts the Mac app's Connect a model writes |
| `thumbs mcp ...` | both | As today |
| `thumbs node`, `thumbs node status`, `thumbs node stop` | buck2, tmux | The node, and managing it |

`thumbs run`, `trace`, `tools`, `replay` and `search` stay.  `thumbs attach` and the `thumbs-tui` binary go once `-p` and the TUI cover them.

## Steps

1. **Node lifecycle.**  `thumbs-client` with find, start and connect over the socket.  The node gets the lock, the socket, `--auto`, idle exit, exit on rebuild, `node.json`, and `thumbs node status|stop`.  The TUI and the Mac app move to `thumbs-client`.  (Built: `crates/thumbs/tests/node_life.rs`.)
2. **One binary.**  `thumbs-tui` becomes a library that `thumbs` runs with no subcommand.
3. **A TUI like Claude's.**  Inline drawing, the screen, keys and slash commands above.
4. **One-off runs.**  `-p` and `exec`, stdin, output formats, exit codes, `-c`, `-r` and `--session-id`, and `Open` resuming from the trace.
5. **Providers.**  `kind = "responses"`, `[model_providers]`, Claude's settings and aliases, managed config, keyless proxies, `/model`, `/login` and `thumbs login`.  The gateway preset in the private kit.
6. **Environment over `Open`.**  The assistant prompt moves into the session's config too, sent with `Open`, since today whichever client starts the node picks it for everyone (`--assistant`).

## Done when

- With no node running, `thumbs`, `thumbs -p "hi"` and the Mac app each start one, and two clients started in the same instant end up on one node (`crates/thumbs-client/tests`).
- A node a client started exits 10 minutes after its last client leaves and its last turn ends, and `thumbs -c` then picks the session back up on a fresh node.
- `echo hi | thumbs -p "what did I say?" --output-format json` prints one JSON result and exits 0, against a fake model and a real one.
- `thumbs` side by side with `claude` in the same terminal: same layout, same keys for the same things, same slash commands for the ones in this SOW.
- With the private preset in place, `thumbs -p "hi" --model opus` and `--model gpt-6.1-sol` both answer through the gateway, from a shell with no proxy variables set.
