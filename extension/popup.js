const $ = (id) => document.getElementById(id);

const requests = (n) => (n === 1 ? "1 request" : `${n} requests`);

function show(res) {
  const s = res && res.state;
  $("learning").hidden = !(s && s.lesson);
  $("recording").hidden = !(s && !s.lesson);
  $("idle").hidden = !!s;
  $("state").classList.toggle("busy", !!s);
  $("word").textContent = s ? "Recording" : "Ready";
  if (s && s.lesson) {
    $("site").textContent = `Learning ${s.lesson.site}`;
    $("goal").textContent = s.lesson.goal || "";
    $("seen").textContent = requests(s.sent);
  } else if (s) {
    $("seen2").textContent = requests(s.sent);
  }
  const err = (res && !res.ok && res.error) || (res && res.error) || (s && s.failed && s.last) || "";
  $("error").textContent = err;
}

function ask(msg) {
  return chrome.runtime.sendMessage(msg).then(show);
}

async function init() {
  const [tab] = await chrome.tabs.query({active: true, currentWindow: true});
  const saved = await chrome.storage.local.get("node");
  if (saved.node) $("node").value = saved.node;
  try {
    $("capture").value = new URL(tab.url).hostname.replace(/^www\./, "").split(".")[0].replace(/[^A-Za-z0-9_]/g, "_");
  } catch (_) {
    $("capture").value = "site";
  }
  $("go").addEventListener("click", async () => {
    await chrome.storage.local.set({node: $("node").value});
    return ask({cmd: "start", tabId: tab.id, capture: $("capture").value, node: $("node").value});
  });
  $("done").addEventListener("click", () => ask({cmd: "done"}));
  $("stop").addEventListener("click", () => ask({cmd: "stop"}));
  $("stop2").addEventListener("click", () => ask({cmd: "stop"}));
  await ask({cmd: "status"});
  setInterval(() => ask({cmd: "status"}), 1000);
}

init();
