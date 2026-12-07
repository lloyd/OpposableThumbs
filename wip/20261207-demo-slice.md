# The demo slice: ask, build a connector, sign in, answer

## TL;DR

**Goal:** one session where thumbs lacks a tool, builds a connector to the named service, has the user sign in, and answers.

**Context:** this is the demonstration the project is for. Search, subagents and the UIs exist. Two tiers, the builder, scripts and sign-in do not.

**In:**
- Two-tier search (E3), scored on Toolapalooza.
- A builder (E5) that writes a Lua adapter, on the thinnest cut of the Lua tools SOW.
- Sign-in and progress events, in the protocol and the web UI.

**Out:**
- Polls, fixtures, the Mac app, code mode (E6), tool chests (E4).

## Decisions

- Experiments stay config (rule 16): `searcher = "tiers"` and `searcher = "builder"`, on one branch.
- The builder is a subagent with read-only web access and one tool that registers an adapter. It writes Lua, never bash, so rule 28 holds: the script names its hosts and never sees the password.
- Sign-in is an event any client can answer (rule 4). The reply goes to the credential store and never into the trace.
- Stock Lua behind the engine seam until Lantern lands, as the Lua tools SOW already says.
- The two-tier groups come from one model pass over the registry, asked for about 25 groups as different from each other as it can make them.
- The real service needs Lloyd's own account and terms that allow this, so the first run is against a stand-in service in the tree's tests.

## Plan

1. `tiers` searcher: about 25 groups, each a text tool backed by a tier-two agent. Score it against `lexical` on Toolapalooza tier S.
2. `thumbs-script` and `thumbs-connect`, cut to one host function and one auth scheme.
3. `builder` searcher and the adapter-registering tool.
4. Sign-in and progress events, drawn in the web UI and the TUI.
5. The whole demo against the stand-in, then against the real service.

## Done when

- The demo runs start to finish against the stand-in in a test with a scripted model.
- A test finds the password in no trace line, blob or script value.
- `tiers` has a Toolapalooza score beside `lexical`, with the commands (rule 24).
- `cargo xtask check` passes.
