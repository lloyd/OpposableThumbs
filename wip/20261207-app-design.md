# The app, redesigned around making a tool

## TL;DR

**Goal:** the Mac app shows thumbs making a tool the way the design guide does: answer first, the tool kept, every status a real event.

**Context:** rules 30 to 33 hold the design. The app today is a chat with status lines in a blue palette. The key moments are drawn on a design canvas.

**In:**
- The bone palette, type and radii (done), then Workshop.
- Tool cards for the five states, the research view, the credential sheet, the partial result.
- A Tools destination.

**Out:**
- The logo artwork, the web UI, the TUI.

## Decisions

- The key moments are the canvas's six screens, at https://claude.ai/artifact/MDdWnij3UzCigeBSU6vzoG: ask, making a tool, the harness asks for a key, checking with Inspect open, answer ready, partial result.
- Stages come from events, not a script. Finding tools is `tool_search`; making one is `adapter_map`, `adapter_research` or `adapter_learn`; checking is `adapter_test` live; ready is a saved tool; the answer is the last assistant message. A stage with no event is skipped.
- A tool card is built from its `ToolSpec` and the events under it: source from the adapter, name, description, state. Inspect shows the input schema, hosts, operations, requests and Lua source.
- `credential_ask` asks the watching client first: a `secret.asked` event the app answers with a `secret` message, so the value goes to the node and never to the session. The dialog stays for a node with no client.
- The researcher's notes are the research view's lines. They already reach the parent session.
- Workshop follows the system appearance.

## Plan

1. Palette, type, radii and the send pill. Done.
2. Status lines become the stage headline plus tool cards. Done: saved tools are cards, and `Chat::stage` names the stage from the turn's tool calls.
3. The credential sheet, with its protocol message. Done.
4. Answer-first layout with Run again and Inspect. Both are on the tool card; Inspect shows the spec (description, inputs, hosts, version), not yet the Lua source, which the protocol doesn't carry.
5. The Tools destination and Workshop. Done: Tools (with source), Sessions (waterfall and roll-ups) and the build panel, per the canvas's screens 7 to 11.

## Done when

- `a_researcher_builds_a_signed_in_tool_for_a_site_and_the_main_session_uses_it` runs the loop through the binary against the club stand-in, with a client answering the login. Done.
- A recorded run of the Teamworks or GitHub demo shows each canvas moment from real events, and a test drives `state.rs` through all five tool states from a canned event stream.
- A test shows a credential typed in the sheet in no event, trace line or model message.
- `cargo xtask check` passes.
