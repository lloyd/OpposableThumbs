# Recording the connect demo

One take, about three minutes: ask a question about a site nothing is connected to, watch the harness build a Lua tool for it, then look at the tool and the time it took.

## Before

- `cargo build --release -p thumbs -p thumbs-mac && target/release/thumbs-mac-bundle`
- `~/.thumbs/config.toml` has the `connect` profile with `demo/connect.txt`, the start list (`adapter_map`, `adapter_ops`, `adapter_test`, `tool_save`, `sign_in`, `adapter_research`) and a `[sign_in."api.github.com"] page` for the token page.
- Remove last take's saved tools so the build happens on camera: `mv ~/.thumbs/adapters/github ~/.thumbs/adapters-old-github` (or the site you use).
- `open target/OpposableThumbs.app`.  It starts the node itself (the `profile = "connect"` line in the config picks the profile) and replaces a node an older build left running.  The sidebar's dot is sage and the model shows under it.
- Window about 1440 by 900, Ask selected.

## Take

1. Ask: "what did lloyd do on github this week?"
2. The build panel takes the top: Find, Connect (1288 operations mapped), Sign in, Check, Save.  The ticker shows the live requests and the counters run.  Say nothing over it for a beat, it is the moment.
3. The answer lands in a sentence or two.  The tool card offers Inspect and Run again.
4. Click Tools.  The new tool sits under its site (github) with a copper dot.  Show the tiles (calls, median, p95, last run, counted over every session), Inputs, Can reach, and the Lua source.  Run it from the Args bar.
5. Click Sessions.  "Where N seconds went", seven tiles, then pick Turn 1: the waterfall runs from 0 s to the turn's end with the model calls, the build and every request under it.  Hover the GET row: the dark card shows 200 OK, host, size and Copy as curl.
6. Back to Ask: "and for octocat?"  It finds the saved tool with tool_search and answers in one call.  No build panel this time, which is the point.

## Second take: a site with no API, learned in Chrome

The same arc for a site that publishes nothing: thumbs opens Chrome on it, the user signs in and clicks through, and the tool is built on the session the browser already has.  No password is typed into thumbs.

Before:
- Load the extension once: chrome://extensions, Developer mode on, Load unpacked, pick `extension/` in the checkout (version 0.2.0; reload it after a rebuild).  Pin it: its icon is the copper wrench on the dark tile.
- To rehearse on the made-up club site, start the node with `--test-site`: it serves `/site/app` and prints the sign-in to use.
- Remove the last take's adapter for the site, as above.

Take:
1. Ask a question about the site: "when is the next U17 game?"
2. The status reads "Opening <site> in Chrome", and Chrome comes forward on the site with the thumbs card at the bottom right: the goal and three to five steps.
3. Sign in as usual, then follow the steps.  The card counts the requests; the app reads "Recording <site>: N requests".
4. Click "Done, build my tool" on the card.  The card says to head back to thumbs; the app reads "Recorded N requests from <site>, signed in as you" and the builder takes over: Check, Save, then the answer.
5. Ask again: the saved tool answers in one call, as before.

## If it goes wrong

- A sign-in sheet asks for a token: paste a fine-grained token from the page it opened.  It goes to the keychain, never to the model.
- No API description for a site: the researcher runs; its band shows on the waterfall.
- The model writes Lua that fails: adapter_test shows it, and it fixes it on camera.  Keep the take.
- The card never appears and the page from thumbs shows install steps: the extension isn't loaded or is off.  Load it, then reload that page.
- Two secret prompts at once: they come one after the other ("1 of 2"), and a prompt stays up until it's answered, even if the turn ends.
- A live test says "It answered, but empty": the site wants a browser session.  The researcher switches to the Chrome lesson by itself.
- You typed into a researcher's session after it finished: the question goes to main and the view follows.

## Third take: a site with no API and an OAuth sign-in

The researcher reads the web app's own JavaScript and replays its sign-in;
no browser lesson unless the account asks for a second factor.

1. Ask: "what's my next game?" Main starts the researcher.
2. Statuses to expect: "Reading <host>'s web app", "Found N endpoints in
   <host>'s code", "Using your saved <site> email", "Signing in to <id host>",
   "Signed in (N steps)", "It works: N calls to <site>", then the answer.
3. If a status reads "Sign-in failed at step N of M", the trace's auth line
   names the step; a second factor sends the researcher to browser_teach.

Before recording: the account's email and password are in the keychain
(`thumbs:<site>`, `cred:email`, `cred:password`), and
`cargo run -p thumbs-script --example scan -- <app url>` lists the OAuth
client config and the sign-in calls, as a check the scan sees them.
