"use strict";
/* zzodown frontend — orange / charcoal / milky cream, editorial flat.
   Smart Paste, drop anywhere, clipboard link offer.

   API contract (existing + planned, all new calls fail gracefully):
     add_download {url, connections?, filename?, checksum?}
       -> legacy fallback add_download {urls:[...]} -> {added, errors}
     list_downloads, pause_download {id}, resume_download {id},
     cancel_download {id}, remove_download {id, deleteFiles},
     extract_urls {text}, get_settings, set_settings {settings},
     pause_all / resume_all (fallback: loop per-download),
     open_file {id} (fallback: opener open_path),
     reveal_download {id} (fallback: opener reveal_item_in_dir).
   Settings: download_dir|folder, connections, auto_sort,
     clipboard_watch, max_concurrent, speed_limit_bps (+ theme, lang).
   Download fields accept both spellings: speed|speed_bps, eta|eta_secs,
     filename|name, finished_path|path; statuses queued, downloading,
     paused, completed, failed|error, cancelled, checksum_failed.
   Progress event "download-updated" may carry the full record or a
   compact {id,status,downloaded,total,speed_bps,eta_secs,segments?}.

   Low-RAM rules: progress events are merged locally and coalesced to
   at most ~4 DOM renders/sec; rows are keyed and updated in place;
   no per-row timers; the canvas rAF loop runs only while downloads
   are active (or the speed readout is settling) and the document is
   visible; speed history is capped at 60 points. */

const invoke = window.__TAURI__?.core?.invoke
  ?? (async () => { throw new Error("backend unavailable"); });
const listen = window.__TAURI__?.event?.listen ?? (async () => () => {});
const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)").matches;
const SAMPLE_LINK = "https://speed.cloudflare.com/__down?bytes=104857600";
const HISTORY_MAX = 60;
const RENDER_MS = 250; // coalesce progress -> max ~4 DOM updates/sec

const I18N = {
  en: {
    placeholder: "Paste or type a link…",
    add: "Download", downloads: "Downloads",
    all: "All", downloading: "Downloading", completed: "Completed",
    paused: "Paused", queued: "Queued", cancelled: "Cancelled",
    failed: "Failed", checksumFailed: "Checksum failed", done: "Done",
    emptyTitle: "Nothing here yet",
    emptySub: "Paste a link above, drop it anywhere,\nor copy one and zzodown will offer to grab it.",
    tryLink: "Try a link",
    pause: "Pause", resume: "Resume", retry: "Retry", remove: "Remove",
    removeFiles: "Remove + delete files",
    openFile: "Open file", reveal: "Show in folder", copyLink: "Copy link",
    copied: "Link copied", duplicate: "Already in your list",
    pauseAll: "Pause all", resumeAll: "Resume all",
    sort: "Sort", sortNewest: "Newest", sortName: "Name",
    sortSize: "Size", sortProgress: "Progress",
    advanced: "Advanced", advName: "File name (optional)",
    advChecksum: "Checksum (optional)",
    advHint: "Applied when you add a single link. Checksum format: sha256:…",
    advUnsupported: "Rename/checksum need the updated engine — added without them",
    left: "left", of: "of", peak: "Peak",
    activeNow: n => n === 1 ? "1 download in progress" : `${n} downloads in progress`,
    queuedNow: n => n === 1 ? "1 queued" : `${n} queued`,
    idle: "Ready when you are",
    statActive: "Active", statDone: "Completed", statTotal: "Downloaded",
    overallDone: "done", overallLeft: "left", overallIdle: "overall",
    clipFound: "Link copied — download it?",
    dropTitle: "Type a link",
    dropSub: "or click — I'll grab the link you copied",
    dropHint: "Drag from your browser, or copy a link and click the button.",
    manual: "Type a link", clipNone: "No link in your clipboard — type or paste it here",
    ready: n => n === 1 ? "Ready to download" : `${n} links ready to download`,
    drop: "Drop to download",
    added: n => n === 1 ? "1 download started" : `${n} downloads started`,
    noLink: "No link found in that text",
    settings: "Settings",
    setDir: "Download folder", setDirSub: "Where finished files are saved",
    browse: "Browse…",
    setConn: "Connections per file",
    setConnSub: "Parallel segments, 1–32. 8 is a good default",
    setConcurrent: "Max concurrent downloads",
    setConcurrentSub: "Extra downloads wait in the queue",
    setSpeedLimit: "Speed limit",
    setSpeedLimitSub: "Total cap across all downloads. 0 = unlimited",
    mbps: "MB/s",
    setSort: "Auto-sort by type",
    setSortSub: "Save finished files into subfolders by file type",
    setClip: "Clipboard watch",
    setClipSub: "Offer one-click download when you copy a link",
    save: "Save", actions: "Actions",
    settingsSub: "Appearance, language, downloads and more.",
    back: "Back", appearance: "Appearance", appearanceSub: "Light, dark, or follow the system",
    themeLight: "Light", themeDark: "Dark", themeAuto: "Auto",
    language: "Language", languageSub: "Interface language",
    secGeneral: "General", secDownloads: "Downloads", secBehavior: "Behavior",
    priority: "Priority", prioHigh: "High", prioNormal: "Normal", prioLow: "Low",
    topLabel: "Downloads",
    scheduled: "Scheduled", schedule: "Schedule",
    sched1h: "In 1 hour", schedTonight: "Tonight 2:00", schedTomorrow: "Tomorrow 9:00",
    advCookie: "Cookie (optional)", advReferer: "Referer (optional)",
    advUA: "User-Agent (optional)", advWhen: "Start at (optional)",
    curlAdded: "curl command detected — headers included",
    batchAdded: n => `${n} links from pattern`,
    setProxy: "Proxy", setProxySub: "http:// or socks5:// — empty = direct",
    setAfter: "When all complete", afterNone: "Do nothing",
    afterSleep: "Sleep", afterShutdown: "Shut down",
    setExt: "Browser extension", setExtSub: "Listen on 127.0.0.1:17999",
    extAdded: name => `From extension: ${name}`,
    shutdownPending: mode => mode === "sleep"
      ? "All done — sleeping in 10s" : "All done — shutting down in 10s",
    cancel: "Cancel",
  },
  fa: {
    placeholder: "لینک را پیست یا تایپ کن…",
    add: "دانلود", downloads: "دانلودها",
    all: "همه", downloading: "در حال دانلود", completed: "تمام‌شده",
    paused: "متوقف", queued: "در صف", cancelled: "لغو شده",
    failed: "ناموفق", checksumFailed: "چک‌سام رد شد", done: "تمام شد",
    emptyTitle: "هنوز چیزی اینجا نیست",
    emptySub: "بالا لینک بچسبان، هر جا رهایش کن،\nیا لینکی کپی کن تا zzodown پیشنهاد دانلود بدهد.",
    tryLink: "یک لینک امتحان کن",
    pause: "توقف", resume: "ادامه", retry: "تلاش دوباره", remove: "حذف",
    removeFiles: "حذف + پاک کردن فایل",
    openFile: "باز کردن فایل", reveal: "نمایش در پوشه", copyLink: "کپی لینک",
    copied: "لینک کپی شد", duplicate: "از قبل در فهرست هست",
    pauseAll: "توقف همه", resumeAll: "ادامه همه",
    sort: "مرتب‌سازی", sortNewest: "جدیدترین", sortName: "نام",
    sortSize: "حجم", sortProgress: "پیشرفت",
    advanced: "پیشرفته", advName: "نام فایل (اختیاری)",
    advChecksum: "چک‌سام (اختیاری)",
    advHint: "وقتی یک لینک اضافه می‌کنی اعمال می‌شود. قالب چک‌سام: sha256:…",
    advUnsupported: "تغییر نام/چک‌سام به موتور جدید نیاز دارد — بدون آن‌ها اضافه شد",
    left: "مانده", of: "از", peak: "اوج",
    activeNow: n => n === 1 ? "۱ دانلود در حال انجام" : `${n} دانلود در حال انجام`,
    queuedNow: n => n === 1 ? "۱ مورد در صف" : `${n} مورد در صف`,
    idle: "آماده‌ام، لینک را بده",
    statActive: "فعال", statDone: "تمام‌شده", statTotal: "دانلود شده",
    overallDone: "رفته", overallLeft: "مانده", overallIdle: "مجموع",
    clipFound: "لینک کپی شد — دانلودش کنم؟",
    dropTitle: "لینک را وارد کن",
    dropSub: "یا کلیک کن — لینکی که کپی کردی را خودم برمی‌دارم",
    dropHint: "از مرورگر بکش و رها کن، یا لینک را کپی کن و روی دکمه بزن.",
    manual: "تایپ لینک", clipNone: "در کلیپ‌بورد لینکی نیست — اینجا تایپ یا پیست کن",
    ready: n => n === 1 ? "آماده دانلود" : `${n} لینک آماده دانلود است`,
    drop: "رها کن تا دانلود شود",
    added: n => n === 1 ? "۱ دانلود شروع شد" : `${n} دانلود شروع شد`,
    noLink: "لینکی در آن متن پیدا نشد",
    settings: "تنظیمات",
    setDir: "پوشه دانلود", setDirSub: "فایل‌های تمام‌شده کجا ذخیره شوند",
    browse: "انتخاب…",
    setConn: "کانکشن برای هر فایل",
    setConnSub: "بخش‌های موازی، ۱ تا ۳۲. ۸ انتخاب خوبی است",
    setConcurrent: "حداکثر دانلود هم‌زمان",
    setConcurrentSub: "دانلودهای اضافه در صف می‌مانند",
    setSpeedLimit: "محدودیت سرعت",
    setSpeedLimitSub: "سقف مجموع همه دانلودها. ۰ یعنی نامحدود",
    mbps: "MB/s",
    setSort: "مرتب‌سازی خودکار",
    setSortSub: "فایل‌های تمام‌شده بر اساس نوع فایل در زیرپوشه ذخیره شوند",
    setClip: "مراقب کلیپ‌بورد",
    setClipSub: "وقتی لینکی کپی می‌کنی، دانلود یک‌کلیکی پیشنهاد بده",
    save: "ذخیره", actions: "کارها",
    settingsSub: "ظاهر، زبان، دانلودها و بیشتر.",
    back: "بازگشت", appearance: "ظاهر", appearanceSub: "روشن، تاریک، یا هماهنگ با سیستم",
    themeLight: "روشن", themeDark: "تاریک", themeAuto: "خودکار",
    language: "زبان", languageSub: "زبان رابط کاربری",
    secGeneral: "عمومی", secDownloads: "دانلودها", secBehavior: "رفتار",
    priority: "اولویت", prioHigh: "بالا", prioNormal: "عادی", prioLow: "پایین",
    topLabel: "دانلودها",
    scheduled: "زمان‌بندی‌شده", schedule: "زمان‌بندی",
    sched1h: "یک ساعت دیگر", schedTonight: "امشب ساعت ۲", schedTomorrow: "فردا ساعت ۹",
    advCookie: "کوکی (اختیاری)", advReferer: "Referer (اختیاری)",
    advUA: "User-Agent (اختیاری)", advWhen: "شروع در (اختیاری)",
    curlAdded: "دستور curl شناسایی شد — هدرها اعمال شدند",
    batchAdded: n => `${n} لینک از الگو`,
    setProxy: "پروکسی", setProxySub: "http:// یا socks5:// — خالی یعنی مستقیم",
    setAfter: "بعد از اتمام همه", afterNone: "هیچ‌کاری نکن",
    afterSleep: "خواب", afterShutdown: "خاموشی",
    setExt: "افزونه مرورگر", setExtSub: "گوش دادن روی 127.0.0.1:17999",
    extAdded: name => `از افزونه: ${name}`,
    shutdownPending: mode => mode === "sleep"
      ? "همه تمام شد — ۱۰ ثانیه دیگر خواب" : "همه تمام شد — ۱۰ ثانیه دیگر خاموشی",
    cancel: "لغو",
  },
};

/* SF-symbol-like outline icons (stroke, round caps) */
const svg = p => `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor"
  stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">${p}</svg>`;
const ICON = {
  all: svg('<path d="M12 3v12m0 0 4.5-4.5M12 15 7.5 10.5"/><path d="M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2"/>'),
  downloading: svg('<path d="M12 15V4m0 11 4-4m-4 4-4-4"/><path d="M5 20h14"/>'),
  completed: svg('<circle cx="12" cy="12" r="9"/><path d="m8.5 12.2 2.4 2.4 4.6-5"/>'),
  paused: svg('<circle cx="12" cy="12" r="9"/><path d="M10 9v6M14 9v6" stroke-width="2.2"/>'),
  gear: svg('<circle cx="12" cy="12" r="3.2"/><path d="M12 2.8v3M12 18.2v3M2.8 12h3M18.2 12h3M5.5 5.5l2.1 2.1M16.4 16.4l2.1 2.1M18.5 5.5l-2.1 2.1M7.6 16.4l-2.1 2.1"/>'),
  moon: svg('<path d="M20 14.5A8.5 8.5 0 1 1 9.5 4a7 7 0 0 0 10.5 10.5Z"/>'),
  sun: svg('<circle cx="12" cy="12" r="4"/><path d="M12 2.5v2.5M12 19v2.5M2.5 12H5M19 12h2.5M5 5l1.8 1.8M17.2 17.2 19 19M19 5l-1.8 1.8M6.8 17.2 5 19"/>'),
  contrast: svg('<circle cx="12" cy="12" r="8.5"/><path d="M12 3.5v17a8.5 8.5 0 0 0 0-17Z" fill="currentColor" stroke="none"/>'),
  pause: svg('<path d="M9 5v14M15 5v14" stroke-width="2.4"/>'),
  play: svg('<path d="M8 5.5v13l11-6.5Z" fill="currentColor" stroke="none"/>'),
  x: svg('<path d="m6 6 12 12M18 6 6 18"/>'),
  folder: svg('<path d="M3 7a2 2 0 0 1 2-2h4l2 2.5h8A2 2 0 0 1 21 9.5V17a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z"/>'),
  open: svg('<path d="M14 4h6v6"/><path d="M20 4 11 13"/><path d="M19 13.5V19a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V6a1 1 0 0 1 1-1h5.5"/>'),
  copy: svg('<rect x="9" y="9" width="11" height="11" rx="2.5"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/>'),
  trash: svg('<path d="M4 7h16M9 7V5a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v2m3 0-1 13a1 1 0 0 1-1 1H8a1 1 0 0 1-1-1L6 7"/>'),
  sliders: svg('<path d="M5 7h9M18 7h1M5 12h3M12 12h7M5 17h11M20 17h-1"/><circle cx="16" cy="7" r="2.2"/><circle cx="10" cy="12" r="2.2"/><circle cx="18" cy="17" r="2.2"/>'),
  sort: svg('<path d="M7 5v13m0 0-3.5-3.5M7 18l3.5-3.5M17 19V6m0 0 3.5 3.5M17 6l-3.5 3.5"/>'),
  list: svg('<path d="M9 6h11M9 12h11M9 18h11"/><circle cx="5" cy="6" r="1.2" fill="currentColor"/><circle cx="5" cy="12" r="1.2" fill="currentColor"/><circle cx="5" cy="18" r="1.2" fill="currentColor"/>'),
  grid: svg('<rect x="4" y="4" width="7" height="7" rx="2"/><rect x="13" y="4" width="7" height="7" rx="2"/><rect x="4" y="13" width="7" height="7" rx="2"/><rect x="13" y="13" width="7" height="7" rx="2"/>'),
  dots: svg('<circle cx="5" cy="12" r="1.5" fill="currentColor" stroke="none"/><circle cx="12" cy="12" r="1.5" fill="currentColor" stroke="none"/><circle cx="19" cy="12" r="1.5" fill="currentColor" stroke="none"/>'),
  retry: svg('<path d="M20 12a8 8 0 1 1-2.3-5.6M20 3v5h-5"/>'),
  chevron: svg('<path d="m9 5 7 7-7 7"/>'),
  back: svg('<path d="m14.5 5-7 7 7 7"/>'),
  gauge: svg('<path d="M4 14a8 8 0 1 1 16 0"/><path d="M12 14l4.2-4.2"/><path d="M3 19h18"/>'),
  layers: svg('<path d="m12 3 9 5-9 5-9-5Z"/><path d="m3 13 9 5 9-5"/>'),
  tune: svg('<path d="M4 8h7M15 8h5M4 16h3M11 16h9"/><circle cx="13" cy="8" r="2.4" fill="currentColor" stroke="none"/><circle cx="9" cy="16" r="2.4" fill="currentColor" stroke="none"/>'),
  flame: svg('<path d="M12 3c1 3-2.5 4.6-2.5 7a2.6 2.6 0 0 0 5.2 0c0-1-.6-1.8-1.2-2.6 2.3 1.2 3.9 3.4 3.9 6A5.4 5.4 0 0 1 6.6 13C6.6 8.8 10.6 6.6 12 3Z"/>'),
  prioNormal: svg('<path d="m6 14 6-6 6 6"/>'),
  prioLow: svg('<path d="m6 10 6 6 6-6"/>'),
  lang: svg('<circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18"/>'),
};

/* extension pill colours (decorative only, by extension hash) */
const EXT_COLORS = ["#E85D04", "#2B2B2B", "#B3541E", "#6B5D4F",
                    "#8A3324", "#3E3E3E", "#C97B2D", "#57534E"];

let settings = { lang: "en", theme: "auto", clipboard_watch: false,
                 connections: 8, auto_sort: false, download_dir: "",
                 max_concurrent: 3, speed_limit_bps: 0,
                 proxy_url: "", after_complete: "none",
                 extension_listener: true };
let downloads = [];
let byId = new Map();
let indexById = new Map();
let filter = "all";            // all | downloading | completed | paused
let sortKey = "newest";        // newest | name | size | progress
let viewMode = "list";         // list | grid
let lastClipboard = "";
let totalSpeed = 0;
const rows = new Map();        // id -> keyed row element + cached fields
let speedHistory = [];         // sampled once per second, bytes/sec
let displaySpeed = 0;          // eased value shown in the hero
let targetOverall = null;      // 0..100, or null = idle/unknown
let displayOverall = 0;        // eased overall percent shown in the band
let overallState = "idle";     // idle | active | unknown | complete
let legacyAdd = false;         // backend only speaks add_download {urls}

try {
  sortKey = localStorage.getItem("zzodown-sort") || sortKey;
  } catch (_) { /* storage unavailable: defaults are fine */ }
const store = (k, v) => { try { localStorage.setItem(k, v); } catch (_) {} };

const $ = id => document.getElementById(id);
const t = () => I18N[settings.lang] || I18N.en;
const esc = s => String(s).replace(/[&<>"']/g, c =>
  ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));

/* ---------- normalisation (existing + planned field spellings) ---------- */
function normStatus(s) {
  if (s === "error") return "failed";
  return ["queued", "downloading", "paused", "completed", "failed",
          "cancelled", "checksum_failed", "scheduled"].includes(s) ? s : "queued";
}
function normDownload(d, prev) {
  const p = prev || {};
  const url = d.url ?? p.url ?? "";
  const total = d.total ?? p.total ?? 0;
  const downloaded = d.downloaded ?? p.downloaded ?? 0;
  const status = normStatus(d.status ?? p.status);
  let percent = d.percent ?? p.percent;
  if (percent == null || status === "completed")
    percent = total > 0 ? (downloaded / total) * 100
            : status === "completed" ? 100 : 0;
  return {
    id: String(d.id ?? p.id),
    url,
    filename: d.filename ?? d.name ?? p.filename
      ?? (url.split(/[/?#]/).filter(Boolean).pop() || "download"),
    dest_dir: d.dest_dir ?? p.dest_dir ?? "",
    total, downloaded, percent, status,
    error: d.error ?? p.error ?? "",
    connections: d.connections ?? p.connections ?? settings.connections,
    speed: d.speed_bps ?? d.speed ?? p.speed ?? 0,
    eta: d.eta_secs ?? d.eta ?? p.eta ?? null,
    created: d.created ?? p.created ?? 0,
    finished_path: d.finished_path ?? d.path ?? d.file_path
      ?? p.finished_path ?? "",
    segments: Array.isArray(d.segments) ? d.segments : p.segments,
    priority: ["high", "normal", "low"].includes(d.priority)
      ? d.priority : (p.priority || "normal"),
    scheduled_at: d.scheduled_at ?? p.scheduled_at ?? null,
    has_headers: d.has_headers ?? p.has_headers ?? false,
  };
}
function setDownloads(list) {
  downloads = (Array.isArray(list) ? list : list?.downloads ?? [])
    .map(d => normDownload(d, byId.get(String(d.id))));
  byId = new Map(downloads.map(d => [d.id, d]));
  indexById = new Map(downloads.map((d, i) => [d.id, i]));
  recomputeSpeed();
}
function recomputeSpeed() {
  totalSpeed = downloads.reduce(
    (a, d) => a + (d.status === "downloading" ? d.speed || 0 : 0), 0);
}
const activeCount = () =>
  downloads.filter(d => d.status === "downloading").length;

/* ---------- formatting ---------- */
function splitBytes(n) {
  const u = ["B", "KB", "MB", "GB", "TB"];
  if (!n || n < 1) return ["0", "B"];
  const i = Math.min(u.length - 1, Math.floor(Math.log(n) / Math.log(1024)));
  const v = n / 1024 ** i;
  return [v >= 100 ? v.toFixed(0) : v.toFixed(1), u[i]];
}
const fmtBytes = n => `\u2066${splitBytes(n).join(" ")}\u2069`;
const fmtSpeed = n => { const [v, u] = splitBytes(n); return `\u2066${v} ${u}/s\u2069`; };
function fmtEta(s) {
  if (s == null || !isFinite(s) || s < 0) return "";
  s = Math.round(s);
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m ${String(s % 60).padStart(2, "0")}s`;
  return `${Math.floor(s / 3600)}h ${Math.round((s % 3600) / 60)}m`;
}
const extOf = name => (name.match(/\.([a-z0-9]{1,5})$/i)?.[1] || "file");
function extColor(ext) {
  let h = 0;
  for (const c of ext.toLowerCase()) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  return EXT_COLORS[h % EXT_COLORS.length];
}

/* ---------- adding downloads ---------- */
const isArgError = e =>
  /missing required|invalid args|unknown command|command .* not found/i
    .test(String(e));

async function addOne(url, opts) {
  /* Planned signature first; fall back to the legacy batch shape only
     when the backend clearly does not speak it. */
  if (!legacyAdd) {
    try {
      const args = { url, connections: settings.connections };
      if (opts.filename) args.filename = opts.filename;
      if (opts.checksum) args.checksum = opts.checksum;
      if (opts.cookie) args.cookie = opts.cookie;
      if (opts.referer) args.referer = opts.referer;
      if (opts.userAgent) args.userAgent = opts.userAgent;
      if (opts.headers?.length) args.headers = opts.headers;
      if (opts.scheduledAt) args.scheduledAt = opts.scheduledAt;
      const res = await invoke("add_download", args);
      if (Array.isArray(res?.errors) && res.errors.length)
        throw new Error(res.errors[0].error || "add failed");
      if (res?.added?.[0]?.duplicate) throw new Error("duplicate");
      return true;
    } catch (e) {
      if (!isArgError(e)) throw e;
      legacyAdd = true;
    }
  }
  const res = await invoke("add_download", { urls: [url] });
  if (res?.errors?.length) throw new Error(res.errors[0].error || "add failed");
  if (opts.filename || opts.checksum) toast(t().advUnsupported);
  return true;
}

async function addFromText(text, opts = {}) {
  /* Smart Paste+: a pasted curl command carries URL + headers. */
  try {
    const cmd = await invoke("parse_curl_command", { text: text || "" });
    if (cmd?.url) {
      const h = cmd.headers || {};
      const ok = await addFromText(cmd.url, {
        ...opts,
        filename: opts.filename || cmd.filename || undefined,
        cookie: h.cookie || undefined,
        referer: h.referer || undefined,
        userAgent: h.user_agent || undefined,
        headers: h.extra?.length ? h.extra : undefined,
      });
      if (ok) toast(t().curlAdded);
      return ok;
    }
  } catch (_) { /* not curl / old backend */ }
  let urls = [];
  try {
    const found = await invoke("extract_urls", { text: text || "" });
    urls = (found || []).map(u => typeof u === "string" ? u : u?.url)
      .filter(Boolean);
  } catch (_) { /* fall through to noLink */ }
  if (!urls.length) { toast(t().noLink); return; }
  /* Batch patterns: file[001-010].zip expands to every URL. */
  if (urls.length === 1 && /\[[^\]]*-\d+[^\]]*\]/.test(urls[0])) {
    try {
      const expanded = await invoke("expand_batch", { url: urls[0] });
      if (expanded?.length > 1) {
        urls = expanded;
        toast(t().batchAdded(urls.length));
      }
    } catch (_) { /* keep the single URL */ }
  }

  /* de-dupe within the paste and against the current list */
  const existing = new Set(downloads
    .filter(d => !["failed", "cancelled"].includes(d.status))
    .map(d => d.url.trim()));
  const seen = new Set();
  let duplicates = 0;
  urls = urls.filter(u => {
    const k = u.trim();
    if (seen.has(k) || existing.has(k)) { duplicates++; return false; }
    seen.add(k); return true;
  });
  if (!urls.length) { toast(t().duplicate); return; }

  const single = urls.length === 1;
  let added = 0, firstError = "";
  for (const url of urls) {
    try {
      await addOne(url, single ? opts
        : { cookie: opts.cookie, referer: opts.referer,
            userAgent: opts.userAgent, headers: opts.headers,
            scheduledAt: opts.scheduledAt });
      added++;
    } catch (e) {
      if (/duplicate|already/i.test(String(e))) duplicates++;
      else if (!firstError) firstError = String(e);
    }
  }
  if (added && duplicates) toast(`${t().added(added)} · ${t().duplicate}`);
  else if (added) toast(t().added(added));
  else if (duplicates) toast(t().duplicate);
  else if (firstError) toast(firstError);
  refresh();
  return added > 0 || (duplicates > 0 && !firstError);
}

/* ---------- per-download actions (defensive) ---------- */
async function act(fn) {
  try { await fn(); } catch (e) { toast(String(e)); }
  refresh();
}
const pauseOne = d => act(() => invoke("pause_download", { id: d.id }));
const resumeOne = d => act(() => invoke("resume_download", { id: d.id }));
async function removeOne(d, deleteFiles = false) {
  await act(() =>
    invoke("remove_download", { id: d.id, deleteFiles: !!deleteFiles }));
}
/* Open/reveal go through backend commands only: the backend
   validates the path is inside a download folder. */
const openOne = d => act(() => invoke("open_file", { id: d.id }));
const revealOne = d => act(() => invoke("reveal_download", { id: d.id }));
async function copyLink(d) {
  try { await navigator.clipboard.writeText(d.url); }
  catch (_) {
    try { await invoke("plugin:clipboard-manager|write_text", { text: d.url }); }
    catch (e) { toast(String(e)); return; }
  }
  toast(t().copied);
}
async function setPriority(d, priority) {
  await act(() => invoke("set_priority", { id: d.id, priority }));
}
async function pauseAll() {
  await act(() => invoke("pause_all"));
}
async function resumeAll() {
  await act(() => invoke("resume_all"));
}
/* ---------- dropdown menu (sort + row actions) ---------- */
let menuAnchor = null;
function closeMenu() {
  $("menu").classList.add("hidden");
  menuAnchor = null;
}
function openMenu(anchor, items) {
  const menu = $("menu");
  if (menuAnchor === anchor && !menu.classList.contains("hidden")) {
    closeMenu(); return;
  }
  menuAnchor = anchor;
  menu.innerHTML = items.map((it, i) => it.sep
    ? `<div class="menu-sep"><span>${esc(it.label)}</span></div>`
    : `<button role="menuitem" data-i="${i}" class="${it.danger ? "danger" : ""}">
       ${it.icon || ""}<span>${esc(it.label)}</span>
       ${it.check ? '<span class="check">✓</span>' : ""}
     </button>`).join("");
  menu.querySelectorAll("button").forEach(b => b.onclick = () => {
    closeMenu();
    items[+b.dataset.i].fn();
  });
  menu.classList.remove("hidden");
  menu.classList.remove("pop"); void menu.offsetWidth; menu.classList.add("pop");
  const r = anchor.getBoundingClientRect();
  const mw = menu.offsetWidth, mh = menu.offsetHeight;
  const rtl = false;
  let x = rtl ? r.left : r.right - mw;
  x = Math.max(8, Math.min(x, innerWidth - mw - 8));
  let y = r.bottom + 6;
  if (y + mh > innerHeight - 8) y = Math.max(8, r.top - mh - 6);
  menu.style.left = x + "px";
  menu.style.top = y + "px";
}
document.addEventListener("click", e => {
  if (!$("menu").contains(e.target)) closeMenu();
});

/* ---------- sidebar ---------- */
function counts() {
  const c = { all: downloads.length, downloading: 0, completed: 0, paused: 0 };
  downloads.forEach(d => {
    const k = d.status === "scheduled" ? "paused" : d.status;
    if (c[k] != null) c[k]++;
  });
  return c;
}
let filterSig = "";
function renderFilters() {
  const c = counts(), L = t();
  const sig = [settings.lang, filter, c.all, c.downloading,
               c.completed, c.paused].join("|");
  if (sig === filterSig) return;
  filterSig = sig;
  const item = (key, label) =>
    `<button class="seg-tab ${filter === key ? "sel" : ""}" data-filter="${key}" role="tab" aria-selected="${filter === key}">
       ${ICON[key]}<span class="lbl">${label}</span><span class="n">${c[key]}</span>
     </button>`;
  $("filterTabs").innerHTML =
    item("all", L.all) + item("downloading", L.downloading) +
    item("completed", L.completed) + item("paused", L.paused);
  document.querySelectorAll(".seg-tab").forEach(b =>
    b.onclick = () => { if (filter !== b.dataset.filter) { filter = b.dataset.filter; renderAll(); } });
  $("settingsBtn").innerHTML = `${ICON.tune}<span>${L.settings}</span>`;
  $("settingsBtn").title = L.settings;
}

/* ---------- download rows (incremental, keyed) ---------- */
function visible() {
  let items = filter === "all" ? [...downloads]
    : downloads.filter(d => d.status === filter ||
        (filter === "paused" && d.status === "scheduled"));
  const by = {
    newest: (a, b) => (b.created || 0) - (a.created || 0),
    name: (a, b) => a.filename.localeCompare(b.filename),
    size: (a, b) => (b.total || 0) - (a.total || 0),
    progress: (a, b) => (b.percent || 0) - (a.percent || 0),
  }[sortKey];
  if (by) items.sort(by);
  return items;
}

function buildRow(d) {
  const el = document.createElement("div");
  el.className = "row";
  el.dataset.id = d.id;
  el.innerHTML = `
    <div class="file-icon"><span class="ext"></span></div>
    <div class="row-body">
      <div class="row-top">
        <span class="row-name"></span><span class="chip"></span><span class="prio-badge hidden"></span>
      </div>
      <div class="row-meta"></div>
      <div class="segments"></div>
    </div>
    <div class="row-side">
      <div class="row-pct"></div>
      <div class="row-speed"></div>
    </div>
    <div class="row-actions">
      <button class="icon-btn primary-btn-act"></button>
      <button class="icon-btn menu-btn"></button>
    </div>`;
  const r = { el, id: d.id, segCount: 0, segFills: [], last: {},
    ext: el.querySelector(".ext"), name: el.querySelector(".row-name"),
    chip: el.querySelector(".chip"), prio: el.querySelector(".prio-badge"),
    meta: el.querySelector(".row-meta"),
    segs: el.querySelector(".segments"), pct: el.querySelector(".row-pct"),
    speed: el.querySelector(".row-speed"),
    primary: el.querySelector(".primary-btn-act"),
    menuBtn: el.querySelector(".menu-btn") };
  r.primary.onclick = () => {
    const cur = byId.get(r.id); if (!cur) return;
    if (["downloading", "queued"].includes(cur.status)) pauseOne(cur);
    else if (cur.status === "completed") openOne(cur);
    else resumeOne(cur);
  };
  r.menuBtn.onclick = e => {
    e.stopPropagation();
    const cur = byId.get(r.id); if (!cur) return;
    openRowMenu(r.menuBtn, cur);
  };
  rows.set(d.id, r);
  return r;
}

function openRowMenu(anchor, d) {
  const L = t();
  const items = [];
  if (["downloading", "queued"].includes(d.status))
    items.push({ icon: ICON.pause, label: L.pause, fn: () => pauseOne(d) });
  if (["paused", "scheduled"].includes(d.status))
    items.push({ icon: ICON.play, label: L.resume, fn: () => resumeOne(d) });
  if (["failed", "cancelled", "checksum_failed"].includes(d.status))
    items.push({ icon: ICON.retry, label: L.retry, fn: () => resumeOne(d) });
  if (d.status === "completed" || d.finished_path) {
    items.push({ icon: ICON.open, label: L.openFile, fn: () => openOne(d) });
    items.push({ icon: ICON.folder, label: L.reveal, fn: () => revealOne(d) });
  }
  items.push({ icon: ICON.copy, label: L.copyLink, fn: () => copyLink(d) });
  if (!["completed", "downloading", "checksum_failed"].includes(d.status)) {
    const at = (h, addDays) => {
      const dte = new Date(); dte.setDate(dte.getDate() + addDays);
      dte.setHours(h, 0, 0, 0);
      if (dte.getTime() <= Date.now()) dte.setDate(dte.getDate() + 1);
      return Math.floor(dte.getTime() / 1000);
    };
    const sched = secs => act(() =>
      invoke("set_schedule", { id: d.id, at: secs }));
    items.push({ sep: true, label: L.schedule });
    items.push({ icon: ICON.gauge, label: L.sched1h,
                 fn: () => sched(Math.floor(Date.now() / 1000) + 3600) });
    items.push({ icon: ICON.moon, label: L.schedTonight, fn: () => sched(at(2, 0)) });
    items.push({ icon: ICON.sun, label: L.schedTomorrow, fn: () => sched(at(9, 1)) });
  }
  if (!["completed", "checksum_failed"].includes(d.status)) {
    items.push({ sep: true, label: L.priority });
    [["high", ICON.flame, L.prioHigh],
     ["normal", ICON.prioNormal, L.prioNormal],
     ["low", ICON.prioLow, L.prioLow]].forEach(([key, icon, label]) =>
      items.push({ icon, label, check: (d.priority || "normal") === key,
                   fn: () => setPriority(d, key) }));
  }
  items.push({ icon: ICON.trash, label: L.remove, danger: true,
               fn: () => removeOne(d, false) });
  items.push({ icon: ICON.trash, label: L.removeFiles, danger: true,
               fn: () => removeOne(d, true) });
  openMenu(anchor, items);
}

const setText = (r, key, el, value) => {
  if (r.last[key] !== value) { r.last[key] = value; el.textContent = value; }
};
const setHtml = (r, key, el, value) => {
  if (r.last[key] !== value) { r.last[key] = value; el.innerHTML = value; }
};

function segmentFractions(d) {
  /* Real per-segment progress from the engine: each bar is one
     connection's actual byte range. Before segments exist (queued)
     or for unknown sizes, one honest overall bar. */
  if (Array.isArray(d.segments) && d.segments.length) {
    return d.segments.map(s => {
      if (typeof s === "number") return Math.max(0, Math.min(1, s));
      const tot = s.total ?? s.size ??
        (s.end != null && s.start != null ? s.end - s.start + 1 : 0);
      const got = s.downloaded ?? s.done ?? 0;
      return tot > 0 ? Math.max(0, Math.min(1, got / tot)) : 0;
    });
  }
  return [Math.max(0, Math.min(1, (d.percent || 0) / 100))];
}

function updateRow(d) {
  const L = t();
  const r = rows.get(d.id) || buildRow(d);
  const pct = d.status === "completed" ? 100 : Math.min(100, d.percent || 0);

  const stateCls = "row" +
    (d.status === "completed" ? " done" : "") +
    (d.status === "paused" || d.status === "cancelled" ? " paused-state" : "") +
    (d.status === "queued" ? " queued-state" : "") +
    (d.status === "failed" ? " error-state" : "") +
    (d.status === "checksum_failed" ? " checksum-state" : "");
  if (r.last.cls !== stateCls) { r.last.cls = stateCls; r.el.className = stateCls; }

  const ext = extOf(d.filename);
  setText(r, "ext", r.ext, ext);
  const color = extColor(ext);
  if (r.last.color !== color) { r.last.color = color; r.ext.style.background = color; }
  setText(r, "name", r.name, d.filename);
  if (r.last.url !== d.url) { r.last.url = d.url; r.name.title = d.url; }

  const chipLabel = { downloading: L.downloading, paused: L.paused,
    queued: L.queued, completed: L.done, failed: L.failed,
    cancelled: L.cancelled, checksum_failed: L.checksumFailed,
    scheduled: L.scheduled }[d.status];
  setText(r, "chip", r.chip, chipLabel);
  const chipCls = "chip " + d.status;
  if (r.last.chipCls !== chipCls) { r.last.chipCls = chipCls; r.chip.className = chipCls; }

  const prioKey = (d.priority || "normal") + settings.lang;
  if (r.last.prio !== prioKey) {
    r.last.prio = prioKey;
    const show = d.priority === "high" || d.priority === "low";
    r.prio.classList.toggle("hidden", !show);
    r.prio.className = "prio-badge " + (d.priority || "normal") +
      (show ? "" : " hidden");
    r.prio.innerHTML = d.priority === "high"
      ? `${ICON.flame}<span>${L.prioHigh}</span>`
      : `${ICON.prioLow}<span>${L.prioLow}</span>`;
    r.prio.title = `${L.priority}: ${d.priority === "high" ? L.prioHigh : L.prioLow}`;
  }

  const parts = [];
  if (d.total) parts.push(`${fmtBytes(d.downloaded)} ${L.of} ${fmtBytes(d.total)}`);
  else if (d.downloaded) parts.push(fmtBytes(d.downloaded));
  if (d.status === "downloading" && d.eta != null && fmtEta(d.eta))
    parts.push(`${fmtEta(d.eta)} ${L.left}`);
  if (d.status === "scheduled" && d.scheduled_at)
    parts.push(new Date(d.scheduled_at * 1000).toLocaleString(
      settings.lang === "fa" ? "fa-IR" : "en-US",
      { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" }));
  if ((d.status === "failed" || d.status === "checksum_failed") && d.error)
    parts.push(`<span class="err">${esc(d.error)}</span>`);
  setHtml(r, "meta", r.meta,
    parts.map(p => p.startsWith("<") ? p : esc(p)).join(" · "));

  const fracs = segmentFractions(d);
  if (r.segCount !== fracs.length) {
    r.segCount = fracs.length;
    r.segs.innerHTML = fracs.map(() => `<div class="seg"><i></i></div>`).join("");
    r.segFills = [...r.segs.children];
    r.last.widths = null;
  }
  const widths = fracs.map(f => (f * 100).toFixed(1)).join(",");
  if (r.last.widths !== widths) {
    r.last.widths = widths;
    fracs.forEach((f, i) => {
      r.segFills[i].firstChild.style.width = (f * 100).toFixed(1) + "%";
    });
  }
  fracs.forEach((f, i) => r.segFills[i].classList.toggle("active",
    d.status === "downloading" && f > 0 && f < 1));

  setText(r, "pct", r.pct,
    d.status === "completed" ? "100%"
    : d.total ? Math.floor(pct) + "%" : "—");
  setText(r, "speed", r.speed,
    d.status === "downloading" ? fmtSpeed(d.speed) : "");

  const primary = ["downloading", "queued"].includes(d.status)
      ? [ICON.pause, L.pause, ""]
    : d.status === "completed"
      ? [ICON.open, L.openFile, ""]
      : [ICON.play, d.status === "paused" || d.status === "queued"
          ? L.resume : L.retry, "primary"];
  const primaryKey = primary[1] + primary[2] + settings.lang;
  if (r.last.primary !== primaryKey) {
    r.last.primary = primaryKey;
    r.primary.innerHTML = primary[0];
    r.primary.title = primary[1];
    r.primary.className = "icon-btn primary-btn-act " + primary[2];
    r.menuBtn.innerHTML = ICON.dots;
    r.menuBtn.title = L.actions;
  }
  return r.el;
}

function renderList() {
  const items = visible();
  const list = $("list");
  const seen = new Set();
  items.forEach((d, i) => {
    seen.add(d.id);
    const el = updateRow(d);
    el.classList.remove("leaving");
    if (!el.isConnected) el.classList.add("enter");
    if (list.children[i] !== el) list.insertBefore(el, list.children[i] || null);
  });
  [...list.children].forEach(el => {
    if (!seen.has(el.dataset.id) && !el.classList.contains("leaving")) {
      el.classList.add("leaving");
      setTimeout(() => el.remove(), reducedMotion ? 0 : 260);
    }
  });
  [...rows.keys()].forEach(id => { if (!byId.has(id)) rows.delete(id); });
  $("empty").classList.toggle("hidden", items.length > 0);
}

/* ---------- speed hero + wave canvas ---------- */
/* Overall percent across this session's in-flight downloads
   (downloading + queued + paused) with a known size. Completed-only
   lists read 100%; an empty list is a quiet idle dash; in-flight
   downloads whose sizes are all unknown show an indeterminate thread. */
function computeOverall() {
  const inflight = downloads.filter(d =>
    ["downloading", "queued", "paused", "scheduled"].includes(d.status));
  const known = inflight.filter(d => d.total > 0);
  if (known.length) {
    const total = known.reduce((a, d) => a + d.total, 0);
    const got = known.reduce(
      (a, d) => a + Math.min(d.downloaded || 0, d.total), 0);
    return { state: "active", pct: total ? (got / total) * 100 : 0 };
  }
  if (inflight.length) return { state: "unknown", pct: null };
  if (downloads.some(d => d.status === "completed"))
    return { state: "complete", pct: 100 };
  return { state: "idle", pct: null };
}
const fmtPct = v => {
  const s = v >= 99.95 ? "100" : v < 10 ? v.toFixed(1) : String(Math.floor(v));
  return settings.lang === "fa" ? `${s}٪` : `${s}%`;
};
let overallAria = -1;
function paintOverall() {
  const el = $("overall");
  const pct = Math.max(0, Math.min(100, displayOverall));
  el.style.setProperty("--overall", (pct / 100).toFixed(4));
  const doneTxt = targetOverall == null ? "—" : fmtPct(pct);
  const leftTxt = targetOverall == null ? "—" : fmtPct(100 - pct);
  if ($("overallDoneNum").textContent !== doneTxt)
    $("overallDoneNum").textContent = doneTxt;
  if ($("overallLeftNum").textContent !== leftTxt)
    $("overallLeftNum").textContent = leftTxt;
  const aria = Math.round(pct);
  if (aria !== overallAria) {
    overallAria = aria;
    el.setAttribute("aria-valuenow", targetOverall == null ? 0 : aria);
  }
}
let heroSig = "";
function renderHero() {
  const L = t();
  const active = activeCount();
  const queued = downloads.filter(d => d.status === "queued").length;
  const done = downloads.filter(d => d.status === "completed").length;
  const totalBytes = downloads.reduce((a, d) => a + (d.downloaded || 0), 0);
  const overall = computeOverall();
  targetOverall = overall.pct;
  const sig = [settings.lang, active, queued, done, overall.state,
               fmtBytes(totalBytes)].join("|");
  if (sig !== heroSig) {
    heroSig = sig;
    $("speedSub").textContent = active ? L.activeNow(active)
      : queued ? L.queuedNow(queued) : L.idle;
    $("statusDot").classList.toggle("live", active > 0);
    $("speedStats").innerHTML = `
      <div class="stat"><span class="dot active">▶</span>
        <span class="txt"><b>${active}</b><span class="lbl">${L.statActive}</span></span></div>
      <div class="stat"><span class="dot done">✓</span>
        <span class="txt"><b>${done}</b><span class="lbl">${L.statDone}</span></span></div>
      <div class="stat"><span class="dot total">↓</span>
        <span class="txt"><b>${fmtBytes(totalBytes)}</b><span class="lbl">${L.statTotal}</span></span></div>`;
    overallState = overall.state;
    const ov = $("overall");
    ov.className = "overall " + overall.state;
    $("overallDoneLbl").textContent =
      overall.state === "idle" ? L.overallIdle : L.overallDone;
    $("overallLeftLbl").textContent = L.overallLeft;
    ov.setAttribute("aria-label",
      `${L.overallDone} / ${L.overallLeft}`);
    const now = new Date();
    $("topStatus").textContent =
      now.toLocaleDateString(settings.lang === "fa" ? "fa-IR" : "en-US",
        { weekday: "short", month: "short", day: "numeric" }) +
      (totalBytes ? ` · ${fmtBytes(totalBytes)}` : "");
    $("pauseAllBtn").disabled = active + queued === 0;
    $("resumeAllBtn").disabled =
      !downloads.some(d => ["paused", "failed"].includes(d.status));
  }
  if (reducedMotion) {
    displaySpeed = totalSpeed; paintSpeed(); drawWave();
    displayOverall = targetOverall ?? 0; paintOverall();
  } else ensureLoop();
}

function paintSpeed() {
  const orb = $("speedOrb");
  if (orb) {
    const k = displaySpeed <= 0 ? 0
      : Math.min(1, Math.log10(displaySpeed + 1) / 8); // ~100MB/s = full
    orb.style.setProperty("--orb", k.toFixed(3));
    orb.classList.toggle("live", displaySpeed > 0);
  }
  const [v, u] = splitBytes(Math.round(displaySpeed));
  if ($("speedNum").textContent !== v) $("speedNum").textContent = v;
  const unit = u + "/s";
  if ($("speedUnit").textContent !== unit) $("speedUnit").textContent = unit;
}

let wavePhase = 0;
let peakTipSig = "";
function drawWave() {
  const cv = $("wave"), chart = $("chartWrap");
  const w = chart.clientWidth, h = chart.clientHeight;
  if (!w || !h) return;
  const dpr = Math.min(2, window.devicePixelRatio || 1);
  if (cv.width !== Math.round(w * dpr) || cv.height !== Math.round(h * dpr)) {
    cv.width = Math.round(w * dpr); cv.height = Math.round(h * dpr);
  }
  const ctx = cv.getContext("2d");
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);

  const hist = speedHistory.slice(-HISTORY_MAX);
  const values = Array(HISTORY_MAX - hist.length).fill(0).concat(hist);
  const peak = Math.max(...values);
  const rtl = false;
  const base = h - 8, span = h * 0.8;
  let peakPt = null;
  const pts = values.map((v, i) => {
    const x = (i / (HISTORY_MAX - 1)) * w;
    const flow = reducedMotion ? 0 : Math.sin(wavePhase + i * 0.32) * 2;
    const idleWave = peak === 0 ? Math.sin(i * 0.32) * 5 + 7 : 0;
    const y = base - (peak ? (v / peak) * span : 0) - idleWave + flow;
    const pt = [rtl ? w - x : x, y];
    if (peak && v === peak) peakPt = pt;
    return pt;
  });

  const dark = document.documentElement.dataset.theme === "dark";
  const grad = ctx.createLinearGradient(0, 0, 0, h);
  /* deeper orange on the light dawn band so the wave stays legible */
  grad.addColorStop(0, dark ? "rgba(249,115,22,.42)" : "rgba(232,93,4,.34)");
  grad.addColorStop(0.65, dark ? "rgba(249,115,22,.16)" : "rgba(232,93,4,.15)");
  grad.addColorStop(1, "rgba(249,115,22,0)");
  ctx.beginPath();
  ctx.moveTo(pts[0][0], h);
  pts.forEach(([x, y], i) => {
    if (!i) { ctx.lineTo(x, y); return; }
    const [px, py] = pts[i - 1];
    ctx.quadraticCurveTo(px, py, (px + x) / 2, (py + y) / 2);
  });
  ctx.lineTo(pts[pts.length - 1][0], pts[pts.length - 1][1]);
  ctx.lineTo(pts[pts.length - 1][0], h);
  ctx.closePath();
  ctx.fillStyle = grad;
  ctx.fill();

  ctx.beginPath();
  pts.forEach(([x, y], i) => {
    if (!i) { ctx.moveTo(x, y); return; }
    const [px, py] = pts[i - 1];
    ctx.quadraticCurveTo(px, py, (px + x) / 2, (py + y) / 2);
  });
  ctx.strokeStyle = dark ? "#FF8A2A" : "#E85D04";
  ctx.lineWidth = 2.4; ctx.lineJoin = "round";
  ctx.shadowColor = dark ? "rgba(249,115,22,.75)" : "rgba(232,93,4,.45)";
  ctx.shadowBlur = dark ? 12 : 7;
  ctx.stroke();
  ctx.shadowBlur = 0;

  /* peak dot + tooltip */
  const tip = $("peakTip");
  if (peakPt && peak > 0) {
    ctx.beginPath();
    ctx.arc(peakPt[0], peakPt[1], 5, 0, Math.PI * 2);
    ctx.fillStyle = dark ? "#F97316" : "#E85D04"; ctx.fill();
    ctx.lineWidth = 2.5; ctx.strokeStyle = dark ? "#fff" : "#FFF8F0"; ctx.stroke();
    const label = `${t().peak} ${fmtSpeed(peak)}`;
    const sig = [label, Math.round(peakPt[0]), Math.round(peakPt[1])].join("|");
    if (sig !== peakTipSig) {
      peakTipSig = sig;
      tip.textContent = label;
      tip.style.left = Math.max(46, Math.min(w - 46, peakPt[0])) + "px";
      tip.style.top = Math.max(26, peakPt[1]) + "px";
    }
    tip.classList.remove("hidden");
  } else {
    peakTipSig = "";
    tip.classList.add("hidden");
  }
}

/* rAF runs only while active / settling, and never while hidden. */
let rafId = null;
function ensureLoop() {
  if (rafId != null || document.hidden || reducedMotion) return;
  const overallSettled = targetOverall == null
    ? displayOverall === 0
    : Math.abs(targetOverall - displayOverall) < 0.05;
  if (activeCount() === 0 && Math.abs(totalSpeed - displaySpeed) < 512
      && overallSettled) {
    displaySpeed = totalSpeed; paintSpeed(); drawWave();
    displayOverall = targetOverall ?? 0; paintOverall();
    return;
  }
  rafId = requestAnimationFrame(frame);
}
let lastFrame = 0;
function frame(now) {
  rafId = null;
  if (document.hidden) return;
  if (now - lastFrame < 32) { rafId = requestAnimationFrame(frame); return; }
  lastFrame = now;
  displaySpeed += (totalSpeed - displaySpeed) * 0.09;
  if (Math.abs(totalSpeed - displaySpeed) < 512) displaySpeed = totalSpeed;
  paintSpeed();
  const ovTarget = targetOverall ?? 0;
  displayOverall += (ovTarget - displayOverall) * 0.07;
  if (Math.abs(ovTarget - displayOverall) < 0.05) displayOverall = ovTarget;
  paintOverall();
  wavePhase += 0.045;
  drawWave();
  ensureLoop();
}
document.addEventListener("visibilitychange", () => {
  if (document.hidden && rafId != null) {
    cancelAnimationFrame(rafId); rafId = null;
  } else ensureLoop();
});

/* ---------- settings ---------- */
function mergeSettings(base, ret) {
  if (!ret || typeof ret !== "object") return base;
  return { ...base, ...ret,
    download_dir: ret.download_dir ?? ret.folder ?? base.download_dir,
    max_concurrent: ret.max_concurrent ?? base.max_concurrent,
    speed_limit_bps: ret.speed_limit_bps ?? base.speed_limit_bps };
}
async function saveSettings(next) {
  settings = next;
  try {
    const ret = await invoke("set_settings", { settings: {
      ...next, folder: next.download_dir } });
    settings = mergeSettings(next, ret);
  } catch (e) { toast(String(e)); return false; }
  return true;
}

function applyTheme() {
  const dark = settings.theme === "dark" ||
    (settings.theme === "auto" &&
     matchMedia("(prefers-color-scheme: dark)").matches);
  document.documentElement.dataset.theme = dark ? "dark" : "light";
}
function openSheet() {
  const L = t(), s = settings;
  $("sheetTitle").textContent = L.settings;
  $("settingsHeroIcon").innerHTML = ICON.tune;
  $("sheetClose").innerHTML = `${ICON.back}<span>${L.back}</span>`;
  const row = (icon, label, ctl, cls = "") => `
    <div class="set-row ${cls}">
      <span class="set-tile">${icon}</span>
      <label>${label}</label>
      <div class="ctl">${ctl}</div>
    </div>`;
  const seg = (id, options, current) => `
    <div class="set-seg" id="${id}" role="tablist">${options.map(([v, label]) =>
      `<button data-v="${v}" class="${current === v ? "sel" : ""}">${label}</button>`
    ).join("")}</div>`;
  const sw = (key, icon, label) => row(icon, label, `
    <span class="switch mac-switch">
      <input type="checkbox" id="set-${key}" ${s[key] ? "checked" : ""}><i></i>
    </span>`);
  const limitMBs = s.speed_limit_bps
    ? +(s.speed_limit_bps / 1048576).toFixed(2) : 0;
  $("sheetBody").innerHTML = `
    <h3 class="set-section">${L.secGeneral}</h3>
    <div class="set-group">
      ${row(ICON.contrast, L.appearance,
        seg("set-theme", [["light", L.themeLight], ["dark", L.themeDark],
                          ["auto", L.themeAuto]], s.theme))}
      ${row(ICON.lang, L.language,
        seg("set-lang", [["en", "English"], ["fa", "فارسی"]], s.lang))}
    </div>
    <h3 class="set-section">${L.secDownloads}</h3>
    <div class="set-group">
      ${row(ICON.folder, L.setDir, `
        <span class="set-value" id="dirValue" title="${esc(s.download_dir)}">${esc(s.download_dir)}</span>
        <button class="pill-btn" id="browseBtn">${L.browse}</button>
        <span class="set-chevron">${ICON.chevron}</span>`)}
      ${row(ICON.layers, L.setConn,
        `<input type="number" id="set-connections" min="1" max="32" value="${s.connections}">`)}
      ${row(ICON.downloading, L.setConcurrent,
        `<input type="number" id="set-max_concurrent" min="1" max="10" value="${s.max_concurrent ?? 3}">`)}
      ${row(ICON.gauge, L.setSpeedLimit, `
        <input type="number" id="set-speed_limit" min="0" step="0.1" value="${limitMBs}">
        <span class="unit">${L.mbps}</span>`)}
      ${row(ICON.lang, L.setProxy, `
        <input type="text" id="set-proxy" class="set-text" autocomplete="off"
               spellcheck="false" placeholder="socks5://127.0.0.1:1080"
               value="${esc(s.proxy_url || "")}">`)}
    </div>
    <h3 class="set-section">${L.secBehavior}</h3>
    <div class="set-group">
      ${sw("auto_sort", ICON.sort, L.setSort)}
      ${sw("clipboard_watch", ICON.copy, L.setClip)}
      ${sw("extension_listener", ICON.open, L.setExt)}
      ${row(ICON.moon, L.setAfter,
        seg("set-after", [["none", L.afterNone], ["sleep", L.afterSleep],
                          ["shutdown", L.afterShutdown]],
            s.after_complete || "none"))}
    </div>`;

  /* theme + language: instant apply, persisted like before */
  $("set-theme").querySelectorAll("button").forEach(b => b.onclick = async () => {
    if (settings.theme === b.dataset.v) return;
    settings = { ...settings, theme: b.dataset.v };
    applyTheme();
    $("set-theme").querySelectorAll("button").forEach(x =>
      x.classList.toggle("sel", x === b));
    await saveSettings(settings);
    renderChrome(); renderAll(); drawWave();
  });
  $("set-lang").querySelectorAll("button").forEach(b => b.onclick = async () => {
    if (settings.lang === b.dataset.v) return;
    await saveSettings({ ...settings, lang: b.dataset.v });
    rows.forEach(r => { r.last = {}; });
    renderChrome(); renderAll(); drawWave();
    openSheet(); // re-render settings texts in the new language
  });

  /* download settings: apply on change, no Save button (macOS style) */
  const clamp = (v, lo, hi, dflt) =>
    Math.max(lo, Math.min(hi, parseInt(v, 10) || dflt));
  const persist = patch => saveSettings({ ...settings, ...patch });
  $("browseBtn").onclick = async () => {
    const picked = await invoke("plugin:dialog|open", {
      options: { directory: true, multiple: false },
    }).catch(e => { toast(String(e)); return null; });
    if (typeof picked === "string") {
      $("dirValue").textContent = picked;
      $("dirValue").title = picked;
      persist({ download_dir: picked });
    }
  };
  $("set-connections").onchange = e =>
    persist({ connections: clamp(e.target.value, 1, 32, 8) });
  $("set-max_concurrent").onchange = e =>
    persist({ max_concurrent: clamp(e.target.value, 1, 10, 3) });
  $("set-speed_limit").onchange = e => persist({
    speed_limit_bps: Math.round(
      Math.max(0, parseFloat(e.target.value) || 0) * 1048576) });
  $("set-proxy").onchange = async e => {
    const ok = await persist({ proxy_url: e.target.value.trim() });
    if (!ok) e.target.value = settings.proxy_url || "";
  };
  $("set-extension_listener").onchange = e =>
    persist({ extension_listener: e.target.checked });
  $("set-after").querySelectorAll("button").forEach(b => b.onclick = async () => {
    if (settings.after_complete === b.dataset.v) return;
    $("set-after").querySelectorAll("button").forEach(x =>
      x.classList.toggle("sel", x === b));
    await persist({ after_complete: b.dataset.v });
  });
  $("set-auto_sort").onchange = e => persist({ auto_sort: e.target.checked });
  $("set-clipboard_watch").onchange = e =>
    persist({ clipboard_watch: e.target.checked });

  $("sheet").classList.remove("hidden");
  requestAnimationFrame(() => $("sheet").classList.add("open"));
  document.querySelector(".window").inert = true;
  requestAnimationFrame(() => $("sheetClose").focus());
}
function closeSheet() {
  const sheet = $("sheet");
  if (sheet.classList.contains("hidden")) return;
  sheet.classList.remove("open");
  document.querySelector(".window").inert = false;
  setTimeout(() => {
    sheet.classList.add("hidden");
    $("settingsBtn").focus();
  }, reducedMotion ? 0 : 380);
}
$("settingsBtn").onclick = openSheet;
$("sheetClose").onclick = closeSheet;
document.addEventListener("keydown", e => {
  if (e.key === "Escape") { closeSheet(); closeMenu(); }
});

/* ---------- toast ---------- */
let toastTimer = null;
function toast(text, action, actionLabel) {
  const el = $("toast"), yes = $("toastYes");
  $("toastText").textContent = text;
  yes.textContent = actionLabel || t().add;
  yes.classList.toggle("hidden", !action);
  yes.onclick = action ? () => { el.classList.add("hidden"); action(); } : null;
  el.classList.remove("hidden");
  el.classList.remove("pop"); void el.offsetWidth; el.classList.add("pop");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.classList.add("hidden"), action ? 9000 : 3200);
}
$("toastNo").onclick = () => $("toast").classList.add("hidden");

/* ---------- clipboard watch ---------- */
async function readClipboard() {
  try { return await invoke("plugin:clipboard-manager|read_text"); }
  catch (_) {
    try { return await navigator.clipboard.readText(); } catch (_) { return ""; }
  }
}
let clipBusy = false;
async function checkClipboard() {
  if (!settings.clipboard_watch || document.hidden || clipBusy) return;
  clipBusy = true;
  try {
    const text = await readClipboard();
    if (!text || text === lastClipboard || document.hidden) return;
    lastClipboard = text;
    const first = (await invoke("extract_urls", { text }))?.[0];
    if (first && !downloads.some(d => d.url === first))
      toast(`${t().clipFound} ${first.slice(0, 44)}`, () => addFromText(text));
  } catch (e) { toast(String(e)); }
  finally { clipBusy = false; }
}

/* ---------- chrome (static labels) ---------- */
function renderChrome() {
  const L = t();
  document.documentElement.lang = settings.lang;
  document.documentElement.dir = "ltr"; /* fa: texts only, layout never mirrors */
  $("pasteInput").placeholder = L.placeholder;
  $("addBtn").textContent = L.add;
  $("dropTitle").textContent = L.dropTitle;
  $("dropBtn").setAttribute("aria-label", L.dropTitle);
  $("clearBtn").innerHTML = ICON.x;
  if (previewUrls.length) $("prevName").textContent = previewLabel();
  $("advBtn").innerHTML = ICON.sliders;
  $("advBtn").title = L.advanced;
  $("advNameLabel").textContent = L.advName;
  $("advChecksumLabel").textContent = L.advChecksum;
  $("advCookieLabel").textContent = L.advCookie;
  $("advRefererLabel").textContent = L.advReferer;
  $("advUALabel").textContent = L.advUA;
  $("advWhenLabel").textContent = L.advWhen;
  $("emptyTitle").textContent = L.emptyTitle;
  $("tryLinkBtn").textContent = L.tryLink;
  $("dropText").textContent = L.drop;
  $("topLabel").textContent = L.topLabel;
  $("pauseAllBtn").innerHTML = `${ICON.pause}<span class="lbl">${L.pauseAll}</span>`;
  $("resumeAllBtn").innerHTML = `${ICON.play}<span class="lbl">${L.resumeAll}</span>`;
  const sortLabel = { newest: L.sortNewest, name: L.sortName,
                      size: L.sortSize, progress: L.sortProgress }[sortKey];
  $("sortBtn").innerHTML =
    `${ICON.sort}<span class="lbl">${L.sort}: ${sortLabel}</span>`;
  filterSig = ""; heroSig = ""; // labels may have changed
}
function renderAll() {
  renderFilters();
  renderHero();
  renderList();
}

/* ---------- download button: drop / click-grab-clipboard / manual ---------- */
let previewUrls = [];   // links grabbed from clipboard, awaiting confirm
function previewLabel() {
  if (previewUrls.length !== 1) return t().ready(previewUrls.length);
  try {
    const seg = decodeURIComponent(
      new URL(previewUrls[0]).pathname.split("/").filter(Boolean).pop() || "");
    return seg || t().ready(1);
  } catch (_) { return t().ready(1); }
}
function setDropState(state) {           // idle | preview | manual
  $("dropTextWrap").classList.toggle("hidden", state !== "idle");
  $("dropPreview").classList.toggle("hidden", state !== "preview");
  $("pasteInput").classList.toggle("hidden", state !== "manual");
  $("addBtn").classList.toggle("hidden", state === "idle");
  $("clearBtn").classList.toggle("hidden", state === "idle");
  $("dropBtn").classList.toggle("manual", state === "manual");
  $("dropBtn").classList.toggle("preview", state === "preview");
  if (state !== "preview") previewUrls = [];
  if (state === "idle") $("pasteInput").value = "";
}
function showPreview(urls) {
  previewUrls = urls;
  $("prevName").textContent = previewLabel();
  $("prevUrl").textContent = urls[0] + (urls.length > 1 ? `  +${urls.length - 1}` : "");
  setDropState("preview");
  $("dropBtn").classList.remove("pop"); void $("dropBtn").offsetWidth;
  $("dropBtn").classList.add("pop");
}
async function grabClipboard() {
  const text = await readClipboard();
  let urls = [];
  try {
    urls = ((await invoke("extract_urls", { text: text || "" })) || [])
      .map(u => typeof u === "string" ? u : u?.url).filter(Boolean);
  } catch (_) { /* fall through */ }
  if (urls.length) { lastClipboard = text; showPreview(urls); }
  else { toast(t().clipNone); setDropState("manual"); $("pasteInput").focus(); }
}
$("dropBtn").addEventListener("click", e => {
  if (e.target.closest("button, input")) return;
  if (!$("pasteInput").classList.contains("hidden")) return; // typing
  if (previewUrls.length) { $("addBtn").click(); return; }  // confirm
  grabClipboard();
});
$("dropBtn").addEventListener("keydown", e => {
  if (e.target !== $("dropBtn")) return;
  if (e.key === "Enter" || e.key === " ") { e.preventDefault(); $("dropBtn").click(); }
  if (e.key === "Escape") setDropState("idle");
});
$("clearBtn").onclick = () => setDropState("idle");
$("addBtn").onclick = () => {
  const v = previewUrls.length ? previewUrls.join("\n") : $("pasteInput").value;
  if (!v.trim()) return;
  const when = $("advWhen").value
    ? Math.floor(new Date($("advWhen").value).getTime() / 1000) : 0;
  const opts = {
    filename: $("advName").value.trim() || undefined,
    checksum: $("advChecksum").value.trim() || undefined,
    cookie: $("advCookie").value.trim() || undefined,
    referer: $("advReferer").value.trim() || undefined,
    userAgent: $("advUA").value.trim() || undefined,
    scheduledAt: when > Date.now() / 1000 ? when : undefined,
  };
  const wasPreview = previewUrls.length > 0;
  setDropState("idle");
  ["advName", "advChecksum", "advCookie", "advReferer", "advUA", "advWhen"]
    .forEach(id => { $(id).value = ""; });
  addFromText(v, opts).then(ok => {
    if (ok) return;                       // failed: give it back
    if (wasPreview) showPreview(v.split("\n"));
    else { setDropState("manual"); $("pasteInput").value = v; }
    $("advName").value = opts.filename || "";
    $("advChecksum").value = opts.checksum || "";
  });
};
$("pasteInput").addEventListener("keydown", e => {
  if (e.key === "Enter") $("addBtn").click();
  if (e.key === "Escape") setDropState("idle");
});
$("advBtn").onclick = () => {
  const panel = $("advPanel");
  const open = panel.classList.toggle("hidden") === false;
  $("advBtn").classList.toggle("on", open);
  $("advBtn").setAttribute("aria-expanded", open);
  if (open) $("advName").focus();
};
$("tryLinkBtn").onclick = () => showPreview([SAMPLE_LINK]);
$("pauseAllBtn").onclick = pauseAll;
$("resumeAllBtn").onclick = resumeAll;
$("sortBtn").onclick = e => {
  e.stopPropagation();
  const L = t();
  openMenu($("sortBtn"), [
    ["newest", L.sortNewest], ["name", L.sortName],
    ["size", L.sortSize], ["progress", L.sortProgress],
  ].map(([key, label]) => ({
    icon: ICON.sort, label, check: sortKey === key,
    fn: () => { sortKey = key; store("zzodown-sort", key);
                renderChrome(); renderList(); },
  })));
};
document.addEventListener("paste", e => {
  if (e.target.closest?.("input, textarea") || !$("sheet").classList.contains("hidden")) return;
  const text = e.clipboardData?.getData("text");
  if (!/(https?|ftp):\/\/|www\.|^\s*curl\b/i.test(text || "")) return;
  e.preventDefault();
  addFromText(text);
});
let dragDepth = 0;
document.addEventListener("dragenter", e => {
  e.preventDefault(); dragDepth++;
  $("dropVeil").classList.remove("hidden");
});
document.addEventListener("dragleave", () => {
  if (--dragDepth <= 0) { dragDepth = 0; $("dropVeil").classList.add("hidden"); }
});
document.addEventListener("dragover", e => {
  e.preventDefault();
  $("dropBtn").classList.toggle("drag-over",
    !!e.target.closest?.("#dropBtn"));
});
document.addEventListener("drop", e => {
  e.preventDefault(); dragDepth = 0;
  $("dropVeil").classList.add("hidden");
  $("dropBtn").classList.remove("drag-over");
  const text = e.dataTransfer.getData("text/uri-list") ||
               e.dataTransfer.getData("text/plain");
  if (text) addFromText(text);
});
/* ---------- data flow: coalesced renders, max ~4/sec ---------- */
let renderTimer = null, lastRender = 0;
function scheduleRender() {
  if (renderTimer != null) return;
  const wait = Math.max(0, RENDER_MS - (performance.now() - lastRender));
  renderTimer = setTimeout(() => {
    renderTimer = null;
    lastRender = performance.now();
    renderAll();
  }, wait);
}
let refreshInFlight = false, refreshAgain = false;
async function refresh() {
  if (refreshInFlight) { refreshAgain = true; return; }
  refreshInFlight = true;
  try {
    setDownloads(await invoke("list_downloads"));
    lastRender = performance.now();
    renderAll();
  } catch (_) { /* backend not ready yet; tick will retry */ }
  refreshInFlight = false;
  if (refreshAgain) { refreshAgain = false; refresh(); }
}
function onProgress(payload) {
  const items = Array.isArray(payload) ? payload : [payload];
  let needRefresh = false;
  for (const item of items) {
    if (!item || item.id == null) { needRefresh = true; continue; }
    const prev = byId.get(String(item.id));
    if (!prev) { needRefresh = true; continue; } // compact event, unknown id
    const next = normDownload(item, prev);
    byId.set(next.id, next);
    downloads[indexById.get(next.id)] = next;
    /* terminal transitions may carry path/error only in the full record */
    if (next.status !== prev.status &&
        ["completed", "failed", "checksum_failed"].includes(next.status) &&
        !next.finished_path && !next.error) needRefresh = true;
  }
  recomputeSpeed();
  scheduleRender();
  if (needRefresh) scheduleRefresh();
}
let refreshTimer = null;
function scheduleRefresh() {
  if (refreshTimer != null) return;
  refreshTimer = setTimeout(() => { refreshTimer = null; refresh(); },
    RENDER_MS);
}

matchMedia("(prefers-color-scheme: dark)").addEventListener("change", e => {
  if (settings.theme !== "auto") return;
  document.documentElement.dataset.theme = e.matches ? "dark" : "light";
  renderChrome(); renderAll(); drawWave();
});

/* ---------- init ---------- */
(async () => {
  try {
    settings = mergeSettings(settings, await invoke("get_settings"));
  } catch (_) { /* defaults */ }
  applyTheme();
  renderChrome();
  renderAll();
  drawWave();
  await refresh();
  try { await listen("download-updated", e => onProgress(e.payload)); }
  catch (_) { /* safety tick below still refreshes while active */ }
  try {
    await listen("extension-download", e => {
      toast(t().extAdded(e.payload?.filename || ""));
      refresh();
    });
    await listen("extension-error", e => toast(String(e.payload)));
    await listen("shutdown-pending", e =>
      toast(t().shutdownPending(e.payload),
            () => invoke("cancel_shutdown"), t().cancel));
  } catch (_) { /* older backend */ }

  let tick = 0;
  setInterval(() => {           // single 1s housekeeping tick
    tick++;
    if (totalSpeed > 0 || speedHistory.some(v => v > 0)) {
      speedHistory.push(totalSpeed);
      if (speedHistory.length > HISTORY_MAX) speedHistory.shift();
      if (!document.hidden) drawWave();
    }
    if (tick % 5 === 0 && activeCount() > 0) refresh(); // safety net
    if (tick % 3 === 0) checkClipboard();
  }, 1000);
  window.addEventListener("focus", checkClipboard);
  let resizeTimer = null;
  window.addEventListener("resize", () => {
    clearTimeout(resizeTimer);
    resizeTimer = setTimeout(drawWave, 120);
  });
})();
