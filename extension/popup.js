"use strict";

/*
 * zzodown popup: app status, "send current tab", intercept toggle.
 * All real work (cookies, POST to the app) happens in background.js;
 * this file only talks to it via runtime messages and storage.
 */

const api = globalThis.browser ?? globalThis.chrome;
const STORAGE_KEY_INTERCEPT = "interceptDownloads";
const PING_URL = "http://127.0.0.1:17999/ping";

const statusDot = document.getElementById("statusDot");
const statusTitle = document.getElementById("statusTitle");
const statusDetail = document.getElementById("statusDetail");
const refreshBtn = document.getElementById("refreshBtn");
const messageBox = document.getElementById("message");
const tabUrlEl = document.getElementById("tabUrl");
const sendBtn = document.getElementById("sendBtn");
const interceptToggle = document.getElementById("interceptToggle");

let currentTab = null;
let appRunning = false;

function showMessage(text, kind) {
  messageBox.textContent = text;
  messageBox.className = "message show " + kind;
}

function clearMessage() {
  messageBox.textContent = "";
  messageBox.className = "message";
}

function isHttpUrl(value) {
  try {
    const url = new URL(value);
    return url.protocol === "http:" || url.protocol === "https:";
  } catch (_) {
    return false;
  }
}

function renderStatus() {
  statusDot.className = "dot " + (appRunning ? "ok" : "bad");
  statusTitle.textContent = appRunning ? "Connected" : "App not running";
  statusDetail.textContent = appRunning
    ? "zzodown is listening on 127.0.0.1:17999"
    : "Open the zzodown desktop app, then refresh.";
  updateSendButton();
}

function updateSendButton() {
  const sendable = currentTab && isHttpUrl(currentTab.url || "");
  sendBtn.disabled = !sendable;
  sendBtn.textContent = sendable
    ? "Send current tab URL"
    : "This tab can't be sent";
}

async function checkStatus() {
  statusDot.className = "dot";
  statusTitle.textContent = "Checking…";
  statusDetail.textContent = "Looking for zzodown on 127.0.0.1:17999";
  let ok = false;
  try {
    // Ask the background so its ping cache and badge stay in sync.
    const reply = await api.runtime.sendMessage({ type: "zzodown:ping" });
    ok = Boolean(reply && reply.ok);
  } catch (_) {
    // Background unreachable (rare): check directly from the popup.
    try {
      const controller = new AbortController();
      const timer = setTimeout(() => controller.abort(), 1500);
      const res = await fetch(PING_URL, { signal: controller.signal });
      clearTimeout(timer);
      const data = res.ok ? await res.json().catch(() => null) : null;
      ok = Boolean(data && data.ok === true && data.app === "zzodown");
    } catch (_) {
      ok = false;
    }
  }
  appRunning = ok;
  renderStatus();
  return ok;
}

async function loadTab() {
  try {
    const [tab] = await api.tabs.query({ active: true, currentWindow: true });
    currentTab = tab || null;
  } catch (_) {
    currentTab = null;
  }
  if (currentTab && currentTab.url) {
    tabUrlEl.textContent = "Current tab: " + currentTab.url;
    tabUrlEl.title = currentTab.url;
  } else {
    tabUrlEl.textContent = "Current tab: unavailable";
  }
  updateSendButton();
}

async function loadToggle() {
  try {
    const stored = await api.storage.local.get(STORAGE_KEY_INTERCEPT);
    interceptToggle.checked = stored[STORAGE_KEY_INTERCEPT] === true;
  } catch (_) {
    interceptToggle.checked = false;
  }
}

refreshBtn.addEventListener("click", () => {
  clearMessage();
  checkStatus();
});

interceptToggle.addEventListener("change", async () => {
  const enabled = interceptToggle.checked;
  try {
    await api.storage.local.set({ [STORAGE_KEY_INTERCEPT]: enabled });
  } catch (_) {
    interceptToggle.checked = !enabled;
    showMessage("Could not save that setting.", "error");
    return;
  }
  if (enabled && !appRunning) {
    showMessage(
      "Interception is on, but zzodown isn't running — downloads will " +
        "stay in the browser until you open the app.",
      "error"
    );
  } else {
    showMessage(
      enabled
        ? "Browser downloads will now go to zzodown."
        : "Interception off. Browser downloads stay in the browser.",
      "success"
    );
  }
});

sendBtn.addEventListener("click", async () => {
  if (!currentTab || !isHttpUrl(currentTab.url || "")) return;
  clearMessage();
  sendBtn.disabled = true;
  sendBtn.textContent = "Sending…";
  try {
    const reply = await api.runtime.sendMessage({
      type: "zzodown:send-url",
      url: currentTab.url,
      tabId: currentTab.id,
    });
    if (reply && reply.ok) {
      appRunning = true;
      renderStatus();
      showMessage("Sent to zzodown — confirm the download in the app.", "success");
    } else {
      showMessage(
        (reply && reply.error) || "zzodown did not accept the download.",
        "error"
      );
      checkStatus();
    }
  } catch (_) {
    showMessage("Could not reach the extension background. Try again.", "error");
  } finally {
    updateSendButton();
  }
});

loadToggle();
loadTab();
checkStatus();
