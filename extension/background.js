// Records one tab's API traffic through chrome.debugger and sends each
// exchange to a thumbs node on loopback as a capture.put.  It keeps and
// cleans nothing: the node takes the secrets out before anything is stored.

const PROTOCOL = "1.3";
// Fetch and XHR are the API; a document request counts only when it isn't
// a GET, which is how a form login looks.
const KEEP = new Set(["XHR", "Fetch"]);

let state = null; // {tabId, capture, node, sent, failed, last}
const drafts = new Map(); // requestId -> exchange so far
const extra = new Map(); // requestId -> {request, response} headers from ExtraInfo

async function current() {
  if (state === null) {
    state = (await chrome.storage.session.get("state")).state || null;
  }
  return state;
}

async function save() {
  await chrome.storage.session.set({state});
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

async function post(exchange) {
  const s = await current();
  if (!s) return;
  try {
    const r = await fetch(`${s.node}/capture`, {
      method: "POST",
      headers: {"Content-Type": "application/json"},
      body: JSON.stringify({type: "capture.put", capture: s.capture, exchange}),
    });
    s.last = await r.text();
    if (r.ok) s.sent += 1; else s.failed += 1;
  } catch (e) {
    s.failed += 1;
    s.last = `can't reach the node at ${s.node}: ${e}`;
  }
  await save();
}

function finish(id, response, body) {
  const d = drafts.get(id);
  drafts.delete(id);
  const x = extra.get(id) || {};
  extra.delete(id);
  if (!d) return;
  // ExtraInfo has what went on the wire, cookies included.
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
      const keep = KEEP.has(p.type) || (p.type === "Document" && r.method !== "GET");
      if (!keep || !/^https?:/.test(r.url)) return;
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
  }
});

// Chrome's "cancel" on the debugging bar, or the tab closing, ends a capture.
chrome.debugger.onDetach.addListener(async (source) => {
  const s = await current();
  if (s && source.tabId === s.tabId) {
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
  state = {tabId, capture, node: node.replace(/\/+$/, ""), sent: 0, failed: 0, last: ""};
  await save();
}

async function stop() {
  const s = await current();
  if (s) await chrome.debugger.detach({tabId: s.tabId}).catch(() => {});
  state = null;
  drafts.clear();
  extra.clear();
  await save();
}

chrome.runtime.onMessage.addListener((msg, _sender, reply) => {
  const done = (p) => p.then(() => current()).then(
    (s) => reply({ok: true, state: s}),
    (e) => reply({ok: false, error: String(e)}),
  );
  if (msg.cmd === "start") done(start(msg.tabId, msg.capture, msg.node));
  else if (msg.cmd === "stop") done(stop());
  else done(Promise.resolve());
  return true;
});
