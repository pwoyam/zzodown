"use strict";

/*
 * zzodown browser extension — background script.
 *
 * Runs as a service worker in Chrome (MV3) and as an event page in
 * Firefox (MV3). Both are declared in manifest.json; each browser uses
 * the key it understands and ignores the other (Chrome 121+ / Firefox
 * 121+). Keep this file free of DOM APIs and register every listener
 * synchronously at the top level so a sleeping background can be woken
 * by the event it needs to handle.
 *
 * The extension only ever talks to the zzodown desktop app on
 * http://127.0.0.1:17999 — nothing is sent to any remote server.
 */

// Firefox exposes promise-based APIs as `browser.*`; Chrome as
// `chrome.*` (promise-based in MV3). Use whichever exists.
const api = globalThis.browser ?? globalThis.chrome;

const APP_ORIGIN = "http://127.0.0.1:17999";
const PING_URL = APP_ORIGIN + "/ping";
const ADD_URL = APP_ORIGIN + "/add";

const MENU_ID = "zzodown-download";
const STORAGE_KEY_INTERCEPT = "interceptDownloads";

// Downloads whose known size is below this stay in the browser even
// when interception is on: tiny files often finish before they can be
// cancelled, and handing them to a download manager gains nothing.
// Unknown sizes (totalBytes <= 0) are still intercepted.
const MIN_INTERCEPT_BYTES = 1024 * 1024; // 1 MiB

const PING_TIMEOUT_MS = 1200;
const INTERCEPT_PING_TIMEOUT_MS = 800;
const ADD_TIMEOUT_MS = 4000;
const PING_CACHE_MS = 10000;

// ---------------------------------------------------------------------------
// Small in-memory state. The background may be unloaded when idle, so
// nothing here is the source of truth: the intercept setting lives in
// storage.local, and the ping cache is only an optimisation.
// ---------------------------------------------------------------------------

let interceptEnabled = null; // null = not loaded from storage yet
let pingCache = { ok: false, at: 0 };
const handledDownloadIds = new Set();
// URLs we deliberately restarted in the browser after a failed hand-off,
// so the interceptor lets that one browser download through (loop guard).
const bypassUrls = new Map(); // url -> expiry timestamp

// ---------------------------------------------------------------------------
// Feedback via the toolbar badge (no "notifications" permission needed).
// ---------------------------------------------------------------------------

async function setBadge(text, color, title) {
  try {
    await api.action.setBadgeText({ text });
    if (color) await api.action.setBadgeBackgroundColor({ color });
    if (title) await api.action.setTitle({ title });
  } catch (_) {
    // Badge feedback is best-effort; never fail the actual work for it.
  }
}

function badgeOk() {
  setBadge("OK", "#16A34A", "zzodown — sent. Confirm the download in the app.");
  // Clear the success badge shortly after. If the background is
  // unloaded first the badge simply stays until the next event.
  setTimeout(() => setBadge("", null, "zzodown"), 3500);
}

function badgeError(title) {
  setBadge("!", "#DC2626", title);
}

// ---------------------------------------------------------------------------
// Talking to the desktop app.
// ---------------------------------------------------------------------------

async function fetchWithTimeout(url, options, timeoutMs) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    return await fetch(url, { ...options, signal: controller.signal });
  } finally {
    clearTimeout(timer);
  }
}

/**
 * Is the zzodown app listening? Successful and failed results are both
 * cached briefly so download interception does not stall on a dead app
 * for every download, and does not re-ping for rapid-fire downloads.
 */
async function pingApp({ timeoutMs = PING_TIMEOUT_MS, useCache = true } = {}) {
  const now = Date.now();
  if (useCache && now - pingCache.at < PING_CACHE_MS) {
    return pingCache.ok;
  }
  let ok = false;
  try {
    const res = await fetchWithTimeout(PING_URL, { method: "GET" }, timeoutMs);
    if (res.ok) {
      const data = await res.json().catch(() => null);
      ok = Boolean(data && data.ok === true && data.app === "zzodown");
    }
  } catch (_) {
    ok = false; // connection refused / timeout: app not running
  }
  pingCache = { ok, at: Date.now() };
  return ok;
}

function isHttpUrl(value) {
  try {
    const url = new URL(value);
    return url.protocol === "http:" || url.protocol === "https:";
  } catch (_) {
    return false;
  }
}

function isAppUrl(value) {
  try {
    return new URL(value).origin === APP_ORIGIN;
  } catch (_) {
    return false;
  }
}

/** Best-effort filename from a URL path, e.g. /files/report.pdf -> report.pdf. */
function filenameFromUrl(value) {
  try {
    const { pathname } = new URL(value);
    const last = pathname.split("/").filter(Boolean).pop() || "";
    const decoded = decodeURIComponent(last);
    // Only claim a filename when it looks like one (has an extension);
    // otherwise let the app decide from the server response.
    return /\.[A-Za-z0-9]{1,10}$/.test(decoded) ? decoded : "";
  } catch (_) {
    return "";
  }
}

function basename(path) {
  if (!path) return "";
  const parts = String(path).split(/[\\/]/).filter(Boolean);
  return parts.length ? parts[parts.length - 1] : "";
}

/**
 * Build a Cookie header value for `url` from the browser's cookie jar,
 * so the desktop app can fetch login-protected files. This is why the
 * extension needs the cookies permission plus <all_urls> host access:
 * cookies.getAll only returns cookies for hosts the extension may
 * access, and downloads can come from any host. Cookies are read only
 * for the exact URL being sent, and only sent to 127.0.0.1.
 */
async function cookieHeaderFor(url, referer, tabId) {
  if (!api.cookies || !api.cookies.getAll) return "";

  // In private/incognito windows cookies live in a separate store.
  let storeId;
  if (typeof tabId === "number" && api.cookies.getAllCookieStores) {
    try {
      const stores = await api.cookies.getAllCookieStores();
      const match = (stores || []).find(
        (store) => Array.isArray(store.tabIds) && store.tabIds.includes(tabId)
      );
      if (match) storeId = match.id;
    } catch (_) {
      // Fall through to the default store.
    }
  }

  const queries = [{ url, ...(storeId ? { storeId } : {}) }];
  // Partitioned (CHIPS) cookies are keyed by the top-level site; ask
  // for those too when we know the referring page. Browsers that do
  // not support partitionKey simply fail this extra query.
  if (referer && isHttpUrl(referer)) {
    try {
      queries.push({
        url,
        ...(storeId ? { storeId } : {}),
        partitionKey: { topLevelSite: new URL(referer).origin },
      });
    } catch (_) {
      // Ignore — the unpartitioned query above still runs.
    }
  }

  const byKey = new Map();
  for (const query of queries) {
    try {
      const cookies = await api.cookies.getAll(query);
      for (const cookie of cookies || []) {
        const key = [cookie.name, cookie.domain, cookie.path].join("\n");
        if (!byKey.has(key)) byKey.set(key, cookie);
      }
    } catch (_) {
      // No permission for this host / unsupported query shape: send
      // the download without cookies rather than not at all.
    }
  }

  // Longest path first, matching how browsers order the Cookie header.
  return [...byKey.values()]
    .sort((a, b) => (b.path || "").length - (a.path || "").length)
    .map((cookie) => `${cookie.name}=${cookie.value}`)
    .join("; ");
}

/**
 * Send one download to the desktop app.
 * Throws an Error with a user-readable message on failure.
 */
async function sendToZzodown({ url, referer = "", filename = "", tabId } = {}) {
  if (!url || !isHttpUrl(url)) {
    throw new Error("Only http(s) URLs can be sent to zzodown.");
  }
  if (isAppUrl(url)) {
    throw new Error("That URL points at the zzodown app itself.");
  }

  const cookie = await cookieHeaderFor(url, referer, tabId);

  const body = { url };
  if (referer && isHttpUrl(referer)) body.referer = referer;
  if (cookie) body.cookie = cookie;
  if (typeof navigator !== "undefined" && navigator.userAgent) {
    body.user_agent = navigator.userAgent;
  }
  const name = filename || filenameFromUrl(url);
  if (name) body.filename = name;

  let res;
  try {
    res = await fetchWithTimeout(
      ADD_URL,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      },
      ADD_TIMEOUT_MS
    );
  } catch (_) {
    pingCache = { ok: false, at: Date.now() };
    throw new Error("zzodown is not running (no answer from 127.0.0.1:17999).");
  }
  if (!res.ok) {
    throw new Error(`zzodown rejected the download (HTTP ${res.status}).`);
  }
  pingCache = { ok: true, at: Date.now() };
  return true;
}

// ---------------------------------------------------------------------------
// Intercept setting (storage.local, default OFF).
// ---------------------------------------------------------------------------

async function loadInterceptSetting() {
  try {
    const stored = await api.storage.local.get(STORAGE_KEY_INTERCEPT);
    interceptEnabled = stored[STORAGE_KEY_INTERCEPT] === true;
  } catch (_) {
    interceptEnabled = false;
  }
  return interceptEnabled;
}

api.storage.onChanged.addListener((changes, area) => {
  if (area === "local" && STORAGE_KEY_INTERCEPT in changes) {
    interceptEnabled = changes[STORAGE_KEY_INTERCEPT].newValue === true;
  }
});

// ---------------------------------------------------------------------------
// Context menu: "Download with zzodown" on links, media and pages.
// ---------------------------------------------------------------------------

async function ensureContextMenu() {
  try {
    await api.contextMenus.removeAll();
    await api.contextMenus.create({
      id: MENU_ID,
      title: "Download with zzodown",
      contexts: ["link", "image", "video", "audio", "page"],
    });
  } catch (_) {
    // Menu already exists or API unavailable; clicks are handled below
    // either way.
  }
}

api.runtime.onInstalled.addListener(async () => {
  const stored = await api.storage.local.get(STORAGE_KEY_INTERCEPT);
  if (typeof stored[STORAGE_KEY_INTERCEPT] !== "boolean") {
    await api.storage.local.set({ [STORAGE_KEY_INTERCEPT]: false });
  }
  await ensureContextMenu();
});

if (api.runtime.onStartup) {
  api.runtime.onStartup.addListener(() => {
    ensureContextMenu();
  });
}

api.contextMenus.onClicked.addListener(async (info, tab) => {
  if (info.menuItemId !== MENU_ID) return;

  // Link/media target if there is one, otherwise the page itself.
  const url = info.linkUrl || info.srcUrl || info.pageUrl || (tab && tab.url) || "";
  const isPageItself = !info.linkUrl && !info.srcUrl;
  // The referer is the page containing the link/media (the frame URL
  // when inside an iframe). For "download this page" there is no
  // containing page, so no referer is sent.
  const referer = isPageItself ? "" : info.frameUrl || info.pageUrl || "";

  try {
    await sendToZzodown({ url, referer, tabId: tab && tab.id });
    badgeOk();
  } catch (err) {
    badgeError(`zzodown — ${err.message} Open the zzodown app and try again.`);
  }
});

// ---------------------------------------------------------------------------
// Optional interception of browser downloads (off by default).
//
// Safety rules:
//  - only http(s), never the app's own origin, never our own downloads;
//  - known files smaller than 1 MiB stay in the browser;
//  - the app is pinged first (cached): if it is not running, the
//    browser download is left completely alone;
//  - if the hand-off fails after cancelling, the download is restarted
//    in the browser and that restart is exempted from interception.
// Note: downloads started by a form POST cannot be replayed by the app
// (it would issue a GET); such downloads may fail in zzodown. Turn
// interception off for sites that behave that way.
// ---------------------------------------------------------------------------

function consumeBypass(url) {
  const expiry = bypassUrls.get(url);
  if (!expiry) return false;
  bypassUrls.delete(url);
  return expiry > Date.now();
}

async function restartInBrowser(url, filename) {
  bypassUrls.set(url, Date.now() + 30000);
  const options = { url };
  // downloads.download wants a path relative to the downloads folder.
  const name = basename(filename);
  if (name && !name.includes("..")) options.filename = name;
  await api.downloads.download(options);
}

async function handleCreatedDownload(item) {
  if (!item || typeof item.id !== "number") return;
  if (handledDownloadIds.has(item.id)) return;
  handledDownloadIds.add(item.id);
  // Keep the set from growing forever in a long-lived event page.
  if (handledDownloadIds.size > 500) handledDownloadIds.clear();

  const url = item.finalUrl || item.url || "";
  if (!isHttpUrl(url) || isAppUrl(url)) return; // blob:, data:, file:, ...
  if (item.byExtensionId && item.byExtensionId === api.runtime.id) return;
  if (consumeBypass(url)) return;
  if (item.totalBytes > 0 && item.totalBytes < MIN_INTERCEPT_BYTES) return;

  const enabled =
    interceptEnabled === null ? await loadInterceptSetting() : interceptEnabled;
  if (!enabled) return;

  // Never cancel a browser download unless the app is actually there.
  const running = await pingApp({
    timeoutMs: INTERCEPT_PING_TIMEOUT_MS,
    useCache: true,
  });
  if (!running) {
    badgeError(
      "zzodown is not running, so this download stayed in the browser."
    );
    return;
  }

  // The download may have finished while we were checking (small or
  // very fast files). If so, leave it — sending it too would duplicate.
  try {
    const [current] = await api.downloads.search({ id: item.id });
    if (!current || current.state !== "in_progress") return;
  } catch (_) {
    // If we cannot check, still try to cancel; cancel failing below
    // is treated as "browser kept it".
  }

  try {
    await api.downloads.cancel(item.id);
  } catch (_) {
    return; // Already finished/interrupted: browser handled it.
  }
  try {
    await api.downloads.erase({ id: item.id });
  } catch (_) {
    // A leftover "cancelled" entry in the download list is harmless.
  }

  const filename = basename(item.filename) || filenameFromUrl(url);
  try {
    await sendToZzodown({
      url,
      referer: item.referrer || "",
      filename,
      // DownloadItem carries no tab id; cookies come from the default
      // store. (Private-window downloads may therefore miss cookies.)
    });
    badgeOk();
  } catch (err) {
    // Hand-off failed after we cancelled: give the download back to
    // the browser instead of losing it.
    try {
      await restartInBrowser(url, filename);
      badgeError(
        `zzodown — ${err.message} The download was restarted in the browser.`
      );
    } catch (_) {
      badgeError(
        `zzodown — ${err.message} The browser download was cancelled; ` +
          "please start it again."
      );
    }
  }
}

api.downloads.onCreated.addListener((item) => {
  handleCreatedDownload(item).catch(() => {
    // Never let an interception error break browser downloads.
  });
});

// ---------------------------------------------------------------------------
// Messages from the popup.
// ---------------------------------------------------------------------------

api.runtime.onMessage.addListener((message, sender, sendResponse) => {
  if (!message || typeof message.type !== "string") return undefined;

  if (message.type === "zzodown:ping") {
    pingApp({ useCache: false }).then((ok) => {
      if (ok) setBadge("", null, "zzodown");
      sendResponse({ ok });
    });
    return true; // keep the message channel open for the async reply
  }

  if (message.type === "zzodown:send-url") {
    sendToZzodown({
      url: message.url,
      referer: message.referer || "",
      filename: message.filename || "",
      tabId: message.tabId,
    })
      .then(() => {
        badgeOk();
        sendResponse({ ok: true });
      })
      .catch((err) => {
        badgeError(`zzodown — ${err.message}`);
        sendResponse({ ok: false, error: err.message });
      });
    return true;
  }

  return undefined;
});

// Warm the cached setting so the first intercepted download is fast.
loadInterceptSetting();
