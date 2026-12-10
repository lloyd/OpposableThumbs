# Adapters over command-line programs, at tens of thousands of tools

- owner: Lloyd
- amendment: yes, rule 28 (and rule 29's list of steps) - Lloyd approved it on 2026-12-09

## TL;DR

**Goal:** a CLI that describes its own commands becomes Lua adapters, one operation per command, so thumbs can search, script and save tools over every command it has, and we can race it against other harnesses on the same tasks.

**Context:** adapters could only make HTTP calls.  Plenty of services are reached through a CLI that already holds the user's sign-in, and a big one has tens of thousands of commands, which is E2's scale with real tools behind it.

**In:**
- `command` operations and the `cli.run` host function, behind the manifest and the node's `programs`
- Specs built on demand and shared, so a node with tens of thousands of operations stays light enough to start per run
- `disabled_tools`, so a node can leave the shell out and the adapters are the only way in

**Out:**
- The generator for any particular CLI and its tasks: they name private systems, so they live outside the tree (rule 19)
- Reloading a changed adapter into a running node; a regenerated set is picked up by the next node
- A better searcher; this SOW gives E2 the corpus to grade one on

## Decisions

- **A manifest can't run a program by itself.**  Agents write manifests (`adapter_map`, `adapter_write`), so a program runs only when the node's config names it in `programs`.  A path there allows its file name, so a manifest says `git` and the node runs the path the user picked.
- **Scripts name a command; the harness builds the argv.**  `cli.run(name, options)` takes one of the manifest's operations and option values.  Each option becomes one `--flag=value` element, so a value can't become a flag or a word, and an option the manifest doesn't name is refused before anything runs.  There is no way to hand the harness an argv.
- **Running a program is the second method on `Net`.**  The world outside a script was already one trait, so loading, mapping and learning pass it along unchanged, and `Net`'s default runs nothing.
- **A run looks like an operation call.**  `{code, body}`, the body decoded when it's JSON, plus `stderr` whenever the program wrote any (see the search SOW for why).  Each run is a `cli` step with its output in a blob, redacted like any response, and counts against the run's requests.
- **Operation specs are built when asked for.**  The registry keeps one copy and every search shares it through an `Arc`, instead of each tool keeping its own and each search cloning all of them.
- **Saved tools go beside their adapter,** wherever it was loaded from, not into the first adapters directory.
- **`run` names a few connections and counts the rest,** so thousands of adapters don't land in every prompt.
- **A lone domain is a list of one.**  Models send `domains: "x.com"`, and refusing it cost a model call.

## Done when

- A synthetic CLI adapter's operations build the right argv, refuse unknown and missing options, run only allowed programs, redact secrets and trace each run (`crates/thumbs-script/tests/cli.rs`).
- A node with a generated set of tens of thousands of operations starts per run in about a second, finds the right operation through `tool_search`, and a saved tool on top survives a restart.
- The same task set runs on thumbs with the adapters, thumbs with bash and the CLI, and the other harnesses, with pass rate, wall time, tokens, calls and peak RSS for each.
