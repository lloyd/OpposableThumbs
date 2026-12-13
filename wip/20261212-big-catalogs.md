# Big catalogs start with search

## TL;DR

**Goal:** A session whose tool list is too big to send every call starts with `tool_search` alone, and the default comes from a measurement.

**Context:** On the horizon set OT sent about 70.7k prompt tokens a call and 720k a task.  Claude Code, which searches for MCP tools, sent 10.1k and 281k, with as many calls.  Rule 10 already has `tools.start = "search"`.

**In:**
- `all` against `search` on the horizon set
- A size past which sessions start with search

**Out:**
- New searchers
- `loading = "list"`

## Decisions

- **Measure first.**  Run the horizon set with `tools.start = "all"` and `"search"`, each with `searcher = "lexical"`, and record success, tokens a task, seconds a task and searches a task here.  Same binary, tasks and model (rule 16).
- **The switch is by size, not count.**  `tools.search_past` is a number of characters of tool specs.  Past it a session opens with `tool_search` and `tool_call`, and found tools arrive inline, so the prefix still never moves (rule 11).
- **Found tools last the session in this mode.**  `scope = "session"`, so a task that pages through one tool forty times searches for it once.
- **The default follows the numbers.**  If search loses success, the key ships unset and this SOW says so.

## Done when

- The two horizon runs are recorded here, with the command: from Toolapalooza, `python3 -m tpz run` as in `20261212-stuck-answers`, with a config per mode, then `python3 -m tpz score` and `python3 -m tpz compare` on the two runs.
- A test: a node whose specs pass `search_past` opens sessions with only the search tools, and one under it opens with all of them.

## Plan

1. The two runs, their numbers here.
2. `search_past`, with its test and the default the runs chose.
