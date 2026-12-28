# zzodown ⤓

**Simple, practical, beautiful download manager** for macOS, Windows, and Linux.
Built with Tauri 2 (Rust engine + minimal web UI).

**دانلود منیجر ساده، کاربردی و زیبا** برای مک، ویندوز و لینوکس.

## ✨ Features / قابلیت‌ها

- **Multi-connection segmented downloads** — files split into up to 32 parallel
  Range segments, each retried independently on failure.
  دانلود چندکانکشنی با بخش‌های موازی تا ۳۲ کانکشن.
- **Resume** — pause anytime; progress is kept in a `.part` file + JSON sidecar
  and resumes exactly where it stopped, even after restarting the app. The
  download list itself is persisted and restored on launch. If the file on
  the server changed meanwhile (ETag / Last-Modified, sent as `If-Range`),
  the partial is discarded and the download restarts cleanly instead of
  mixing two versions.
  ادامه دانلود از همان‌جا که قطع شده، حتی بعد از بستن برنامه.
- **Smart Paste (ابتکار اصلی)** — paste *any* text (a message, a whole chat)
  and zzodown extracts every link inside it automatically.
  هر متنی بچسبان؛ همه لینک‌های داخلش خودکار پیدا می‌شوند.
- **Drop anywhere** — drag links or text onto the window.
- **Clipboard watch** — copy a link anywhere and get a one-click download offer.
  وقتی لینکی کپی می‌کنی، پیشنهاد دانلود یک‌کلیکی می‌گیری.
- **Single-connection fallback** for servers without Range support.
- **Queue** — max concurrent downloads (default 3), extras wait and auto-start.
- **Speed limit**, **pause/resume all**, **duplicate detection**.
- **Priority per download** (row menu → Priority: High / Normal / Low) — with a
  global speed limit, bandwidth is split by weight **4:2:1**; without a limit,
  High doubles its connections (up to 32), Low quarters them, and higher
  priority jumps ahead in the queue.
- **Browser extension** (Chrome/Firefox, in `extension/`) — right-click any
  link → "Download with zzodown", with cookies + referer included; optional
  interception of browser downloads. Talks to the app on 127.0.0.1:17999.
  افزونه مرورگر با راست‌کلیک و ارسال کوکی و Referer.
- **Custom headers** — cookie / referer / user-agent per download (advanced
  fields), and **Smart Paste+**: paste a `curl` command (DevTools "Copy as
  cURL") and zzodown extracts the URL and every header automatically.
  پیست دستور curl و استخراج خودکار لینک و هدرها.
- **Scheduling** — start a download at a set time (row menu → Schedule, or
  the advanced "Start at" field); survives app restarts.
- **Proxy** — HTTP / HTTPS / SOCKS5 (Settings → Proxy), with auth in the URL.
- **Batch patterns** — `file[001-010].zip` expands to every URL (step too:
  `[1-20:2]`), up to 500 links.
- **Sleep / shut down when all downloads complete** (Settings, 10 s grace
  with a cancel toast).
- **SHA-256 verification** — optional checksum per download.
- **Completion notifications**, open file / reveal in folder / copy link.
- **Low RAM** — throttled progress events, graph animates only while downloading.
- **Live speed wave graph**, segmented per-connection progress, speed + ETA.
- **Dark / light** themes, **Persian / English** UI (layout stays fixed; only text translates).
- Orange / charcoal / milky design: gradient speed band with a live wave
  graph, overall percent, and a compact link button (drag a link onto it,
  or click to grab the copied link). No sidebar.

## 🧩 Browser extension / افزونه مرورگر

See [`extension/README.md`](extension/README.md) — load unpacked in Chrome
(`chrome://extensions` → Developer mode) or Firefox (`about:debugging`).
The app listens on `127.0.0.1:17999` (Settings → Browser extension).

## 🛠 Build / ساخت

Requirements: **Rust** (https://rustup.rs) + **Node.js** (https://nodejs.org).
On macOS also Xcode Command Line Tools (`xcode-select --install`).
On Linux: `libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev`.

```bash
npm install
npm run dev      # run in development
npm run build    # produce native installers in src-tauri/target/release/bundle/
```

- macOS → `.app` / `.dmg`
- Windows → `.msi` / `.exe` (NSIS)
- Linux → `.deb` / `.AppImage` / `.rpm`

Icons are generated automatically: `npm run dev` / `npm run build` run
`scripts/gen-icons.mjs` (Node stdlib only) via predev/prebuild hooks, which
creates any missing PNG sizes plus `icon.ico` / `icon.icns` — a fresh clone
builds with no manual step. Existing icons are kept; use
`node scripts/gen-icons.mjs --force` to regenerate all of them.

## 🧪 Tests

The download engine is a separate pure-Rust crate with unit + integration
tests (segmented correctness, pause/resume, single-connection fallback,
filename/category detection, Smart Paste extraction) against a local server:

```bash
cd crates/engine && cargo test
```

## 📁 Structure

```
zzodown/
├── crates/engine/     # Rust download engine (tested, UI-independent)
│   ├── src/lib.rs
│   └── tests/engine_test.rs
├── src/               # Frontend (plain HTML/CSS/JS, no framework)
│   ├── index.html
│   ├── style.css
│   └── main.js
├── src-tauri/         # Tauri 2 shell: commands, events, settings, plugins
│   ├── src/lib.rs
│   ├── tauri.conf.json
│   └── capabilities/
└── package.json
```

## ⚙️ Commands (Rust ↔ frontend)

`add_download`, `list_downloads`, `pause_download`, `resume_download`,
`cancel_download`, `remove_download`, `pause_all`, `resume_all`,
`set_priority`, `extract_urls`, `get_settings`, `set_settings`,
`open_file`, `reveal_download`, `copy_link` + `download-updated` progress
events (including real per-segment progress).

Settings (download folder, connections, auto-sort, clipboard watch, theme,
language) persist in the OS app-config directory as `settings.json`; the
download list persists in the app-data directory as `downloads.json`.

## 🚧 Known limitations

No browser extension yet, no cookie/referer forwarding (some sites need
them), no scheduling, no torrent/magnet support, and no SOCKS proxy.
HTTP(S) file downloads only.

## 📄 License

MIT — see [LICENSE](LICENSE).
