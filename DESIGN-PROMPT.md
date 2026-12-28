# Prompt for an AI coding assistant — zzodown UI redesign

You are a senior product designer + frontend engineer specializing in Apple Human Interface Guidelines. Redesign the UI of **zzodown**, a cross-platform desktop download manager built with Tauri 2 (Rust backend in `src-tauri/` and `crates/engine/`, plain HTML/CSS/JS frontend in `src/`). It runs on macOS, Windows, and Linux. The current UI works but is buggy, cluttered, and not truly minimal. Your job: make it feel like a native Apple app — calm, spacious, precise — while keeping every feature working.

## Do not change
- The Rust engine (`crates/engine/`) and Tauri command names/signatures in `src-tauri/src/lib.rs`. Read them first; the frontend must keep calling the same commands (`add_download`, `list_downloads`, `pause_download`, `resume_download`, `cancel_download`, `remove_download`, `pause_all`, `resume_all`, `extract_urls`, `get_settings`, `set_settings`, `copy_link`, reveal/open actions) and listening to the same `download-updated` events.
- Features: multi-connection segmented downloads with resume, Smart Paste (extract URLs from any pasted text), drag-and-drop links, clipboard-watch offer, download queue with max concurrency, global speed limit, pause/resume all, duplicate detection, rename before download, SHA-256 verification, completion notifications, settings (folder, connections, auto-sort, clipboard watch), dark/light themes, Persian/English toggle with full RTL.

## Design direction — Apple minimalism, strictly
- One clear focal point per screen. Remove visual noise: fewer cards, fewer borders, fewer badges, fewer colors. If an element doesn't help the user download or monitor, delete it or move it into settings.
- Generous whitespace, 8pt spacing grid, large title typography, `-apple-system` font stack, tabular numerals for speed/percent/ETA.
- Color: near-monochrome surfaces (white / #1C1C1E dark), one accent only — Apple blue (#007AFF light, #0A84FF dark). No rainbow category colors, no decorative gradients except a very subtle one in the speed visualization.
- Sidebar: translucent material feel (backdrop blur), SF-Symbol-style outline icons, selected item = soft gray pill. Only: All, Downloading, Completed, Paused. No file categories.
- Toolbar: pill-shaped controls with hairline borders and soft shadows, like macOS Finder/Notes.
- The link input is the hero: a glassy pill (translucent, blurred, hairline gradient border, gentle animated wave shimmer, blue focus glow). Placeholder: "Paste anything — a link, a message, a whole chat…"
- Speed display must be special but calm: one large speed number with a smooth flowing area-wave graph behind it, peak dot with tooltip, and small stats (active / completed / downloaded). Animate with easing; never jitter.
- Each download row: file icon with extension badge, name, segmented progress bar (each segment = one connection chunk filling in parallel, active segments shimmer), percent, speed, ETA, and minimal icon actions (pause/resume, reveal, remove) that appear on hover.
- Empty state: one beautiful, quiet illustration (glossy blue folder), one line of text, one button. Nothing else.
- Motion: 200–300ms ease-out transitions, respect `prefers-reduced-motion`, no layout shift ever.

## Bugs to hunt and fix
Audit the current `src/main.js` / `src/style.css` / `src/index.html` and fix: full-list re-renders on progress events (focus loss, animation death), unthrottled events, speed history sampling errors, toast state leaking between messages, global paste hijacking settings inputs, clipboard checks while window is hidden, silent command errors, settings sheet animation/Escape/RTL direction, overflow and RTL mirroring issues, responsive behavior under 760px.

## Performance / RAM budget
- Progress events throttled/coalesced to ≤4/sec in the UI; incremental keyed DOM updates only; no per-row timers.
- Canvas graph animates only while downloads are active and the window is visible; pause rAF when idle/hidden.
- `backdrop-filter` only on small surfaces (input, sidebar), never full-screen layers.
- Cap speed history; lazy-render long lists.

## Deliverables
1. Rewritten `src/index.html`, `src/style.css`, `src/main.js` (plain JS, no framework, no build step).
2. A short changelog: design decisions, bugs fixed, performance changes.
3. Verify: `node --check src/main.js`, every element id referenced in JS exists in HTML, both themes and both languages (fa RTL / en LTR) reviewed, and `npm run dev` instructions unchanged.

Quality bar: it should look like it shipped with macOS. When in doubt, remove something.
