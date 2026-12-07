# The demo slice: a 60-second video of ask, build, sign in, answer

## TL;DR

**Goal:** film one session where thumbs lacks a tool, builds a Lua connector to the named site, has the user sign in, and answers.

**Context:** the video is a hook, not the proof. The builder, scripts and sign-in do not exist yet.

**In:**
- A builder (E5) that maps a documented API into granular Lua tools, then scripts one high-level tool on top.
- The thinnest cut of the Lua tools SOW, on Lantern.
- Sign-in and progress events, in the protocol and the client being filmed.

**Out:**
- Two tiers, chests, code mode, polls, undocumented sites.

## Decisions

- The site is GitHub: a published OpenAPI description (1,288 operations) and OAuth's device flow. Teamworks, learned through the extension, is the stretch after the video.
- Lexical search is enough here. The model maps a site with `adapter_map` when search comes back empty; a builder searcher can come later (rule 16).
- Two layers, as the product would have: granular tools mapped from the API by rule, and a script over them (show me games) that calls several at once with no model in between. The script is saved as a tool, so the second question finds it.
- Scripts run on Lantern and nothing else, behind the engine seam. That the interpreter is ours is part of what the video shows. Its host API already has natives, limits and host yields, which is what `http.send` needs.
- The builder writes Lua, never bash, so rule 28 holds: a script names its hosts and never sees the password.
- Sign-in is the device flow, run by the harness in `sign_in`: every client sees the code as a `sign_in` step, the user approves it on the site in their own browser, and the token goes to the vault and never into the trace. How a host signs in is `[sign_in."<host>"]` in the node's config, so the client id is Lloyd's, not the tree's.
- A script calls the mapped operations by name, `ops.pulls_list{...}`, and only the operations it names are built into it, so an adapter with a thousand costs nothing extra.
- A problem found in Lantern or in a benchmark on the way is fixed there, under that repo's own rules and with its own SOW where it asks for one, and pushed.
- A stand-in site in the tree's tests comes first, so the loop can be rehearsed with a scripted model.
- Getting better with use is the second phase and is not needed for the video. It gets its own SOW: thumbs works a Toolapalooza stream, reads its own traces, saves scripts as tools, and works a second stream of tasks it has not seen. The gain has to show on those, or it is memory.

## Plan

1. `thumbs-script` on Lantern and `thumbs-connect`, cut to `http.send`, a manifest and one auth scheme.
2. The mapper: an API description in, granular Lua tools out.
3. The `builder` searcher and the tool that saves a script as a tool.
4. Sign-in and progress events, drawn in the web UI and the Mac app.
5. The loop against the stand-in, then the chosen site on a Mac, then the video.

## Done when

- The loop runs start to finish against the stand-in in a test with a scripted model, and the second question calls the saved tool without building again.
- A test finds the password in no trace line, blob or script value.
- `cargo xtask check` passes.
- Lloyd has filmed it on a real site.
