# Budget, stop and close subagents

## TL;DR

**Goal:** A parent can cap what a subagent spends, stop it, and know it's gone when it's done.

**Context:** Rule 13 makes subagents sessions, and `agent_spawn` works, but a child runs with no ceiling and lives as long as the node.  The builder from `20261206-learn-adapter` is the first child that runs unattended.

**In:**
- A budget per session: turns, steps, tokens, minutes
- `agent_stop`, for a parent's own children
- Closing a session, and its children with it

**Out:**
- Budgets for the main session
- Showing spend in `agent_list`

## Decisions

- **The budget is session config,** `budget = {turns, steps, tokens, minutes}`, each optional and counted over the session's life.  `agent_spawn` takes it, and `adapter_learn` gives the builder one.
- **Steps and tokens are checked before each model call, time by a timer** that cancels the turn in flight.  A turn that runs out ends with the reason `budget: <what>`, which reaches the parent like any other ending.
- **Finished means out of turns.**  A session that has used its budget closes once the parent has its last reply.
- **Closing** ends the session's turn, emits `session.closed` with why, removes it from the node, and closes its children.  Its trace stays.
- **Only a parent stops a child,** with `agent_stop {name}`.  A stopped child posts nothing more.

## Done when

- A child out of steps, tokens or time ends its turn with that reason, and the parent reads it.
- A child with `turns = 1` replies once and is gone from `agent_list`.
- `agent_stop` ends a child mid-tool call and refuses a session that isn't the caller's child.
- Closing a parent closes its children.
- The tests run `agent_spawn` itself, not a stand-in.

## Plan

1. Budget, close and `agent_stop`, with tests on the scripted model.
2. The builder's budget, the README.
