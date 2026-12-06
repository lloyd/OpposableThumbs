const $ = (id) => document.getElementById(id);

function show(res) {
  const s = res && res.state;
  $("go").textContent = s ? "Stop capturing" : "Start capturing this tab";
  if (res && !res.ok) {
    $("status").textContent = res.error;
  } else if (s) {
    $("status").textContent =
      `Capturing "${s.capture}": ${s.sent} sent, ${s.failed} failed\n${s.last || ""}`;
  } else {
    $("status").textContent = "";
  }
}

function ask(msg) {
  return chrome.runtime.sendMessage(msg).then(show);
}

async function init() {
  const [tab] = await chrome.tabs.query({active: true, currentWindow: true});
  const saved = await chrome.storage.local.get("node");
  if (saved.node) $("node").value = saved.node;
  try {
    $("capture").value = new URL(tab.url).hostname.replace(/[^A-Za-z0-9_-]/g, "_");
  } catch (_) {
    $("capture").value = "capture";
  }
  $("go").addEventListener("click", async () => {
    const res = await chrome.runtime.sendMessage({cmd: "status"});
    if (res.state) return ask({cmd: "stop"});
    await chrome.storage.local.set({node: $("node").value});
    return ask({cmd: "start", tabId: tab.id, capture: $("capture").value, node: $("node").value});
  });
  await ask({cmd: "status"});
  setInterval(() => ask({cmd: "status"}), 1000);
}

init();
