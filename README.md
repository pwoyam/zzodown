# zzodown ⤓

**Simple, practical, beautiful download manager** for macOS, Windows, and Linux.
Built with Tauri 2 (Rust engine + minimal web UI).

**دانلود منیجر ساده، کاربردی و زیبا** برای مک، ویندوز و لینوکس.

## ✨ Features / قابلیت‌ها

- **Multi-connection segmented downloads** — files split into up to 32 parallel
  Range segments, with automatic rebalancing per segment and retry.
  دانلود چندکانکشنی با بخش‌های موازی تا ۳۲ کانکشن.
- **Resume** — pause anytime; progress is kept in a `.part` file + JSON sidecar
  and resumes exactly where it stopped, even after restarting the app.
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
- **SHA-256 verification** — optional checksum per download.
- **Completion notifications**, open file / reveal in folder / copy link.
- **Low RAM** — throttled progress events, graph animates only while downloading.
- **Live speed wave graph**, segmented per-connection progress, speed + ETA.
- **Dark / light** themes, **Persian / English** UI with RTL.
- Apple-glass design: rounded sidebar, glassy wavy paste pill, speed hero card.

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

Icons: `src-tauri/icons/icon.png` is the source icon. To regenerate all
platform icons (`.icns`, `.ico`, sizes) run:

```bash
npx tauri icon src-tauri/icons/icon.png
```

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
`cancel_download`, `remove_download`, `extract_urls`, `get_settings`,
`set_settings` + `download-updated` progress events.

Settings (download folder, connections, auto-sort, clipboard watch, theme,
language) persist in the OS app-config directory as `settings.json`.

## 📄 License

MIT
