// Records one tab's API traffic through chrome.debugger and sends each
// exchange to a thumbs node on loopback as a capture.put.  It keeps and
// cleans nothing: the node takes the secrets out before anything is stored.
//
// Usually thumbs starts it: when the node needs to learn a site it opens
// http://127.0.0.1:PORT/teach?c=NAME in Chrome.  This sees that tab, takes
// the lesson from the node, records the tab, sends it to the site and puts
// a card in the page with what to click.  The card's Done tells the node.

const PROTOCOL = "1.3";
// Fetch and XHR are the API.  A document counts when it's a form being sent,
// or a page of the site a lesson is about.
const KEEP = new Set(["XHR", "Fetch"]);
// What pages send to people who count visitors: never the site's API.
const NOISE = /(^|\.)(posthog\.com|google-analytics\.com|analytics\.google\.com|googletagmanager\.com|doubleclick\.net|segment\.(io|com)|sentry\.io|mixpanel\.com|amplitude\.com|hotjar\.(com|io)|fullstory\.com|facebook\.com|clarity\.ms|bing\.com|tiktok\.com|datadoghq\.com|intercom\.io|cookieyes\.com)$/;
const TEACH = /^http:\/\/(127\.0\.0\.1|localhost)(:\d+)?\/teach\?c=([A-Za-z0-9_]+)/;
const COPPER = "#F28B54";

let state = null; // {tabId, capture, node, sent, failed, last, lesson}
const drafts = new Map(); // requestId -> exchange so far
const extra = new Map(); // requestId -> {request, response} headers from ExtraInfo
const named = new Set(); // scripts already told to the node
const taking = new Set(); // tabs whose lesson is being fetched

async function current() {
  if (state === null) {
    state = (await chrome.storage.session.get("state")).state || null;
  }
  return state;
}

async function save() {
  await chrome.storage.session.set({state});
}

function sameSite(a, b) {
  const base = (h) => h.split(".").slice(-2).join(".");
  return base(a) === base(b);
}

function pairs(headers) {
  const out = [];
  for (const [k, v] of Object.entries(headers || {})) {
    for (const line of String(v).split("\n")) out.push([k, line]);
  }
  return out;
}

function send(tabId, method, params) {
  return chrome.debugger.sendCommand({tabId}, method, params).catch(() => null);
}

// Runs `call` on the card in the recorded page, if the card is there.
function card(tabId, call) {
  return send(tabId, "Runtime.evaluate", {expression: `window.__thumbs && window.__thumbs.${call}`});
}

async function badge(s) {
  if (!s) return;
  const text = s.sent > 999 ? "999+" : String(s.sent);
  await chrome.action.setBadgeBackgroundColor({color: COPPER, tabId: s.tabId}).catch(() => {});
  await chrome.action.setBadgeText({text, tabId: s.tabId}).catch(() => {});
}

async function post(exchange, quiet) {
  const s = await current();
  if (!s) return;
  try {
    const r = await fetch(`${s.node}/capture`, {
      method: "POST",
      headers: {"Content-Type": "application/json"},
      body: JSON.stringify({type: "capture.put", capture: s.capture, exchange}),
    });
    if (quiet) return;
    s.last = await r.text();
    if (r.ok) s.sent += 1; else s.failed += 1;
  } catch (e) {
    if (quiet) return;
    s.failed += 1;
    s.last = `can't reach thumbs at ${s.node}: ${e}`;
  }
  await save();
  await badge(s);
  if (s.lesson) await card(s.tabId, `count(${s.sent})`);
}

function finish(id, response, body) {
  const d = drafts.get(id);
  drafts.delete(id);
  const x = extra.get(id) || {};
  extra.delete(id);
  if (!d) return;
  // ExtraInfo has what went on the wire, cookies included: the signed-in
  // session the node keeps in the keychain for the tool it builds.
  d.request_headers = pairs(x.request || d.headers);
  d.status = response ? response.status : 0;
  d.response_headers = pairs(x.response || (response && response.headers));
  d.mime = (response && response.mimeType) || "";
  d.response_body = body;
  delete d.headers;
  post(d);
}

chrome.debugger.onEvent.addListener(async (source, method, p) => {
  const s = await current();
  if (!s || source.tabId !== s.tabId) return;
  switch (method) {
    case "Network.requestWillBeSent": {
      // A redirect ends the hop before it, with no body.
      if (p.redirectResponse && drafts.has(p.requestId)) {
        finish(p.requestId, p.redirectResponse, null);
      }
      const r = p.request;
      if (!/^https?:/.test(r.url)) return;
      const host = new URL(r.url).hostname;
      // Many sites have no API: their pages are the answer.
      const page = p.type === "Document" &&
        (r.method !== "GET" || (s.lesson && sameSite(host, new URL(s.lesson.url).hostname)));
      if (NOISE.test(host)) return;
      // A script is only named: the node reads it itself, signed out, to find
      // the calls nobody clicked on.
      if (p.type === "Script" && r.method === "GET" && !named.has(r.url)) {
        named.add(r.url);
        post({method: "GET", url: r.url, status: 200, mime: "text/javascript"}, true);
      }
      if (!(KEEP.has(p.type) || page)) return;
      // The node's own routes aren't the site's (its test site is).
      if (r.url.startsWith(`${s.node}/teach`) || r.url.startsWith(`${s.node}/capture`)) return;
      const d = {method: r.method, url: r.url, headers: r.headers, request_body: r.postData || null};
      drafts.set(p.requestId, d);
      if (r.hasPostData && !r.postData) {
        const got = await send(s.tabId, "Network.getRequestPostData", {requestId: p.requestId});
        if (got) d.request_body = got.postData;
      }
      return;
    }
    case "Network.requestWillBeSentExtraInfo":
      extra.set(p.requestId, {...extra.get(p.requestId), request: p.headers});
      return;
    case "Network.responseReceivedExtraInfo":
      extra.set(p.requestId, {...extra.get(p.requestId), response: p.headers});
      return;
    case "Network.responseReceived": {
      const d = drafts.get(p.requestId);
      if (d) d.response = p.response;
      return;
    }
    case "Network.loadingFinished": {
      const d = drafts.get(p.requestId);
      if (!d) return;
      const got = await send(s.tabId, "Network.getResponseBody", {requestId: p.requestId});
      const body = got && !got.base64Encoded ? got.body : null;
      const response = d.response;
      delete d.response;
      finish(p.requestId, response, body);
      return;
    }
    case "Network.loadingFailed":
      drafts.delete(p.requestId);
      extra.delete(p.requestId);
      return;
    // A new page has a new card: give it the count so far.
    case "Page.domContentEventFired":
    case "Page.loadEventFired":
      if (s.lesson) await card(s.tabId, `count(${s.sent})`);
      return;
    case "Runtime.bindingCalled":
      if (p.name === "thumbsDone" && s.lesson) await done();
      return;
  }
});

// Chrome's "cancel" on the debugging bar, or the tab closing, ends a
// capture.  A lesson that recorded something counts as done.
chrome.debugger.onDetach.addListener(async (source) => {
  const s = await current();
  if (s && source.tabId === s.tabId) {
    if (s.lesson && s.sent > 0) await tell(s, "done").catch(() => {});
    state = null;
    await save();
  }
});

async function start(tabId, capture, node) {
  await stop();
  await chrome.debugger.attach({tabId}, PROTOCOL);
  await chrome.debugger.sendCommand({tabId}, "Network.enable", {
    maxPostDataSize: 65536,
  });
  state = {tabId, capture, node: node.replace(/\/+$/, ""), sent: 0, failed: 0, last: "", lesson: null};
  await save();
  await badge(state);
}

async function stop() {
  const s = await current();
  if (s) {
    await chrome.debugger.detach({tabId: s.tabId}).catch(() => {});
    await chrome.action.setBadgeText({text: "", tabId: s.tabId}).catch(() => {});
  }
  state = null;
  drafts.clear();
  named.clear();
  extra.clear();
  await save();
}

// Posts to the node's /teach/<what> for the lesson under way.
async function tell(s, what) {
  const r = await fetch(`${s.node}/teach/${what}`, {
    method: "POST",
    headers: {"Content-Type": "application/json"},
    body: JSON.stringify({capture: s.capture}),
  });
  const text = await r.text();
  if (!r.ok) throw new Error(text.trim() || `thumbs said ${r.status}`);
  return text;
}

// The lesson thumbs opened `tabId` for: take it, record the tab, put the
// card in every page it loads, and go to the site.
async function begin(tabId, node, capture) {
  const s0 = {node, capture};
  const lesson = JSON.parse(await tell(s0, "lesson"));
  await start(tabId, lesson.capture, node);
  state.lesson = lesson;
  await save();
  await send(tabId, "Page.enable", {});
  await send(tabId, "Runtime.enable", {});
  await send(tabId, "Runtime.addBinding", {name: "thumbsDone"});
  await send(tabId, "Page.addScriptToEvaluateOnNewDocument", {
    source: `(${cardScript.toString()})(${JSON.stringify(lesson)}, ${JSON.stringify(await inlineMark())});`,
  });
  await chrome.tabs.update(tabId, {url: lesson.url});
}

// The user clicked Done on the card, or in the popup.
async function done() {
  const s = await current();
  if (!s || !s.lesson) return;
  let line;
  try {
    await tell(s, "done");
    line = "Building your tool now. Head back to thumbs to watch.";
  } catch (e) {
    line = `thumbs didn't hear Done: ${e.message}`;
  }
  await card(s.tabId, `finished(${JSON.stringify(line)})`);
  // Give the page a moment to say so, then stop recording.
  setTimeout(() => stop(), 2500);
}

chrome.tabs.onUpdated.addListener((tabId, info, tab) => {
  const url = info.url || (info.status === "loading" ? tab.url : null);
  const m = url && url.match(TEACH);
  if (!m || taking.has(tabId)) return;
  taking.add(tabId);
  current().then((s) => {
    // Chrome reports the same load more than once; one lesson per tab.
    if (s && s.tabId === tabId && s.lesson && s.lesson.capture === m[3]) {
      taking.delete(tabId);
      return;
    }
    learn(tabId, url, m[3]);
  });
});

function learn(tabId, url, capture) {
  chrome.storage.session.remove("error");
  begin(tabId, new URL(url).origin, capture)
    .catch(async (e) => {
      await chrome.storage.session.set({error: String(e.message || e)});
    })
    .finally(() => taking.delete(tabId));
}

chrome.runtime.onMessage.addListener((msg, _sender, reply) => {
  const out = (p) => p.then(() => current()).then(
    async (s) => reply({ok: true, state: s, error: (await chrome.storage.session.get("error")).error}),
    (e) => reply({ok: false, error: String(e)}),
  );
  if (msg.cmd === "start") out(start(msg.tabId, msg.capture, msg.node));
  else if (msg.cmd === "stop") out(stop());
  else if (msg.cmd === "done") out(done());
  else out(Promise.resolve());
  return true;
});

// The card thumbs puts in the page while it records.  Serialized into the
// page, so it uses nothing from here; it talks back through the
// `thumbsDone` binding and hears counts through window.__thumbs.
function cardScript(lesson, mark) {
  if (window.top !== window || window.__thumbs) return;
  let seen = 0;
  let host;
  let root;
  const api = {
    count(n) {
      seen = n;
      const el = root && root.getElementById("seen");
      if (el) el.textContent = n === 1 ? "1 request" : `${n} requests`;
      const mini = root && root.getElementById("mini-n");
      if (mini) mini.textContent = String(n);
    },
    finished(line) {
      if (!root) return;
      root.getElementById("body").innerHTML = "";
      const p = document.createElement("p");
      p.className = "finished";
      p.textContent = line;
      root.getElementById("body").appendChild(p);
    },
  };
  window.__thumbs = api;
  const css = `
    :host{all:initial}
    .card{position:fixed;right:20px;bottom:20px;width:320px;box-sizing:border-box;background:#171D1A;color:#F4F1E9;
      border-radius:14px;padding:16px 18px 18px;box-shadow:0 18px 40px -12px rgba(23,29,26,.55),0 0 0 1px rgba(244,241,233,.06);
      font:13px/19px -apple-system,BlinkMacSystemFont,"SF Pro Text",system-ui,sans-serif;z-index:2147483647}
    .head{display:flex;align-items:center;gap:10px;margin-bottom:12px}
    .word{font:600 20px/28px Fraunces,"New York",Georgia,serif;letter-spacing:-.01em}
    .min{margin-left:auto;background:none;border:0;color:#A8B2A8;cursor:pointer;padding:4px;display:flex}
    .min:hover{color:#F4F1E9}
    .mark{flex:none;width:28px;height:28px;display:block}.mini .mark{width:22px;height:22px}
    .i{flex:none;fill:none;stroke:currentColor;stroke-width:1.8;stroke-linecap:round;stroke-linejoin:round}
    .n b{font-weight:400}.n .i{display:none;stroke-width:3}li.ok .n .i{display:block}li.ok .n b{display:none}
    .kicker{font-size:11px;letter-spacing:.08em;text-transform:uppercase;color:#F28B54;margin-bottom:4px}
    .goal{color:#A8B2A8;font-size:12px;line-height:17px;margin-bottom:12px}
    ol{list-style:none;margin:0 0 14px;padding:0;display:flex;flex-direction:column;gap:6px}
    li{display:flex;gap:10px;align-items:flex-start;cursor:pointer}
    .n{flex:none;width:20px;height:20px;border-radius:99px;border:1px solid #3A473D;color:#C9D0C6;font-size:11px;
      display:flex;align-items:center;justify-content:center;margin-top:-1px}
    li.ok .n{background:#A7C6A0;border-color:#A7C6A0;color:#171D1A}
    li.ok .t{color:#A8B2A8;text-decoration:line-through}
    .rec{display:flex;align-items:center;gap:8px;font-size:12px;color:#C9D0C6;margin-bottom:12px}
    .dot{width:8px;height:8px;border-radius:99px;background:#F28B54;box-shadow:0 0 0 3px rgba(242,139,84,.2);animation:p 1.6s ease-in-out infinite}
    @keyframes p{50%{opacity:.35}}
    .note{display:flex;gap:8px;font-size:11px;line-height:16px;color:#A8B2A8;margin-bottom:14px}
    button.done{display:flex;align-items:center;justify-content:center;gap:8px;width:100%;height:40px;border-radius:99px;border:0;background:#F28B54;color:#202722;font:600 13px -apple-system,system-ui,sans-serif;cursor:pointer}
    button.done:hover{background:#F5A072}
    .finished{margin:0;font-size:13px;color:#F4F1E9}
    .mini{position:fixed;right:20px;bottom:20px;display:none;align-items:center;gap:8px;height:34px;padding:0 14px 0 10px;border-radius:99px;
      background:#171D1A;color:#F4F1E9;font:13px -apple-system,system-ui,sans-serif;box-shadow:0 10px 24px -10px rgba(23,29,26,.6);cursor:pointer;z-index:2147483647}
    .small .card{display:none}.small .mini{display:flex}
  `;
  const icon = (d, w) => `<svg class="i" width="${w}" height="${w}" viewBox="0 0 24 24" aria-hidden="true">${d}</svg>`;
  const tick = icon('<path d="M5 12.5l4.5 4.5L19 7.5"/>', 12);
  const lock = icon('<rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V8a4 4 0 0 1 8 0v3"/>', 14);
  const wrench = icon('<path d="M14.7 6.3a4 4 0 0 0-5 5L4 17l3 3 5.7-5.7a4 4 0 0 0 5-5l-2.4 2.4-2.6-.4-.4-2.6z"/>', 16);
  const less = icon('<path d="M5 12h14"/>', 16);
  const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({"&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;"}[c]));
  const steps = (lesson.steps || []).map((t, i) =>
    `<li><span class="n"><b>${i + 1}</b>${tick}</span><span class="t">${esc(t)}</span></li>`).join("");
  function mount() {
    if (host) return;
    host = document.createElement("thumbs-card");
    root = host.attachShadow({mode: "open"});
    root.innerHTML = `<style>${css}</style>
      <div id="wrap">
        <div class="card" role="dialog" aria-label="thumbs is learning ${esc(lesson.site)}">
          <div class="head">${mark}<span class="word">thumbs</span><button class="min" id="min" title="Make small" aria-label="Make small">${less}</button></div>
          <div id="body">
            <div class="kicker">Learning ${esc(lesson.site)}</div>
            <div class="goal">${esc(lesson.goal)}</div>
            <ol>${steps}</ol>
            <div class="rec"><span class="dot"></span><span>Recording</span><span>·</span><span id="seen">0 requests</span></div>
            <div class="note">${lock}<span>You stay signed in as you. Your session goes to your keychain, never to the model.</span></div>
            <button class="done" id="done">${wrench}Done, build my tool</button>
          </div>
        </div>
        <div class="mini" id="mini">${mark}<span>thumbs</span><span id="mini-n">0</span></div>
      </div>`;
    root.querySelectorAll("li").forEach((li) => li.addEventListener("click", () => li.classList.toggle("ok")));
    const wrap = root.getElementById("wrap");
    root.getElementById("min").addEventListener("click", () => wrap.classList.add("small"));
    root.getElementById("mini").addEventListener("click", () => wrap.classList.remove("small"));
    root.getElementById("done").addEventListener("click", () => {
      if (typeof window.thumbsDone === "function") window.thumbsDone("done");
    });
    document.documentElement.appendChild(host);
    api.count(seen);
  }
  if (document.documentElement && document.body) mount();
  else document.addEventListener("DOMContentLoaded", mount);
}

// A lesson tab Chrome opened before this worker was listening.
chrome.tabs.query({}).then((tabs) => {
  for (const t of tabs) {
    const m = t.url && t.url.match(TEACH);
    if (m && !taking.has(t.id)) {
      taking.add(t.id);
      learn(t.id, t.url, m[3]);
    }
  }
});

// The mark at small sizes: a hand on a wrench.  It's cut to its tile, whose
// margin is for a Mac's Dock.
async function smallMark() {
  return (await fetch(chrome.runtime.getURL("icon-small.svg"))).text();
}

async function inlineMark() {
  return (await smallMark())
    .replace(/<title>.*?<\/title>/s, "")
    .replace('viewBox="0 0 1024 1024"', 'class="mark" viewBox="100 100 824 824" aria-hidden="true"');
}

// The toolbar icon, drawn from the SVG: Chrome takes only bitmaps, and the
// tree holds none (rule 19).
function drawIcon(svg, size) {
  const g = new OffscreenCanvas(size, size).getContext("2d");
  g.scale(size / 824, size / 824);
  g.translate(-100, -100);
  g.fillStyle = svg.match(/<rect[^>]*fill="([^"]+)"/)[1];
  g.beginPath();
  g.roundRect(100, 100, 824, 824, 185);
  g.fill();
  for (const [, fill, d] of svg.matchAll(/<path fill="([^"]+)"[^>]* d="([^"]+)"/g)) {
    g.fillStyle = fill;
    g.fill(new Path2D(d), "evenodd");
  }
  return g.getImageData(0, 0, size, size);
}

smallMark().then((svg) => chrome.action.setIcon({
  imageData: Object.fromEntries([16, 32, 48, 128].map((n) => [n, drawIcon(svg, n)])),
}));
