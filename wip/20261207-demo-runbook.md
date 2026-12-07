# Recording the connect demo

One take, about three minutes: ask a question about a site nothing is connected to, watch the harness build a Lua tool for it, then look at the tool and the time it took.

## Before

- `cargo build --release -p thumbs -p thumbs-mac && target/release/thumbs-mac-bundle`
- `~/.thumbs/config.toml` has the `connect` profile with `demo/connect.txt`, the start list (`adapter_map`, `adapter_ops`, `adapter_test`, `tool_save`, `sign_in`, `adapter_research`) and a `[sign_in."api.github.com"] page` for the token page.
- Remove last take's saved tools so the build happens on camera: `mv ~/.thumbs/adapters/github ~/.thumbs/adapters-old-github` (or the site you use).
- `target/release/thumbs node --profile connect`, then `open target/OpposableThumbs.app` (it uses the running node).  The sidebar's dot is sage and the model shows under it.
- Window about 1440 by 900, Ask selected.

## Take

1. Ask: "what did lloyd do on github this week?"
2. The build panel takes the top: Find, Connect (1288 operations mapped), Sign in, Check, Save.  The ticker shows the live requests and the counters run.  Say nothing over it for a beat, it is the moment.
3. The answer lands in a sentence or two.  The tool card offers Inspect and Run again.
4. Click Tools.  The new tool is first with a copper dot.  Show TAKES, REACHES, RUNS and scroll the Lua source.
5. Click Sessions.  Tiles: wall, model, tool time, requests.  Pick the turn: the waterfall shows the model calls, the build and every request under it.  Hover a bar for its time.
6. Back to Ask: "and for octocat?"  It finds the saved tool with tool_search and answers in one call.  No build panel this time, which is the point.

## If it goes wrong

- A sign-in sheet asks for a token: paste a fine-grained token from the page it opened.  It goes to the keychain, never to the model.
- No API description for a site: the researcher runs; its band shows on the waterfall.
- The model writes Lua that fails: adapter_test shows it, and it fixes it on camera.  Keep the take.
