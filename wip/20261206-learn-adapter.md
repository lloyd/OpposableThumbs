# Teach Claude a site's API from a browser session

## TL;DR

**Goal:** After you use a site once in Chrome with the teaching extension, the agent builds a working adapter for it, without ever seeing a secret.

**Context:** The demo learns Teamworks' private API from one session and answers schedule questions.  It builds on `20261205-lua-tools`.

**In:**
- A Chrome extension that sends a tab's API traffic to the node
- Secrets moved to the keychain, and login recipes in manifests
- A builder that turns a capture into a tested adapter

**Out:**
- An embedded browser
- Writes, sharing adapters, publishing the extension

## Decisions

- **Amends rule 1:** JavaScript, HTML and the extension manifest may live in `extension/` and nowhere else, and the gate checks it.
- **The extension is dumb.**  It attaches `chrome.debugger` to the tab you pick, keeps fetch and XHR exchanges, and sends each one to the node on 127.0.0.1 as a `capture.put` message.  It stores and redacts nothing; the harness does both (rule 28).
- **The node takes captures only over loopback.**
- **Secrets leave the capture before anything keeps it.**  Password fields in login bodies, `Authorization`, `Cookie`, `Set-Cookie`, and tokens in login responses go to the keychain, keyed by (adapter, name), one account per adapter for now, and the capture keeps placeholders.  The model, traces and fixtures only ever see the placeholder version.
- **Auth is a recipe the harness runs.**  The manifest says how to log in (method, url, body using `{{cred:email}}` and `{{cred:password}}`), where the token comes from (a JSON path or a cookie), how to send it (a header or a cookie), and when to log in again (on a 401).  Placeholders appear only in the manifest, never in a script's requests.
- **The builder is a subagent (rule 13).**  `adapter_learn {capture, goal}` gives it the cleaned capture, the host functions and the goal.  It writes `adapter.lua`, the tools and fixtures made from the capture, then runs the tools on `FakeNet` until they pass or the budget ends, then once live.
- **Learned adapters live in `~/.thumbs/adapters/`,** outside the tree, since they come from a real account (rule 19).  The ones in `adapters/` are synthetic.
- **The demo tool for Teamworks is `next_events {days}`.**

## Done when

- Against a test site the node serves itself on loopback, with a login and a JSON API, a captured session and the goal "what's on this week" give a working adapter and the right answer, with no other network.
- No password, cookie or token appears in what the model saw, the adapter's files, traces or fixtures.  A test greps all of them for the test site's secrets.
- An expired token is renewed by the recipe, and the script never notices.
- On Lloyd's Mac, the same flow on Teamworks answers "when is the next game?".
- The gate passes with `extension/` in the tree and fails on JavaScript anywhere else.

## Plan

1. The rule 1 amendment and gate, the extension, and `capture.put`.
2. Secret extraction, the keychain, and login recipes in `Connect`.
3. The local test site and the builder tool.
4. The Teamworks run on Lloyd's Mac.
