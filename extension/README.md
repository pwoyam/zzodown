# zzodown browser extension

A Manifest V3 extension for Chrome and Firefox that sends downloads to the
[zzodown](../README.md) desktop download manager running on the same computer.

- Right-click any link, image, video, audio or page → **Download with zzodown**.
- Toolbar popup: app connection status, **Send current tab URL**, and an
  optional **Intercept browser downloads** toggle (off by default).
- When a download is sent, the zzodown app shows a confirmation toast — the
  download starts from there, not silently.

## Requirements

- The zzodown desktop app running, listening on `127.0.0.1:17999`.
- Chrome 121+ or Firefox 121+ (see "Firefox notes" for why).

## Install (development / unpacked)

### Chrome

1. Open `chrome://extensions`.
2. Turn on **Developer mode** (top-right).
3. Click **Load unpacked** and select this `extension/` folder.
4. Pin the zzodown icon from the puzzle-piece menu if you want it visible.

### Firefox

1. Open `about:debugging#/runtime/this-firefox`.
2. Click **Load Temporary Add-on…** and select `manifest.json` in this folder.
3. Temporary add-ons are removed when Firefox restarts; load it again after a
   restart. A permanent install needs a signed build from
   [addons.mozilla.org](https://addons.mozilla.org) (AMO) — see "Firefox notes".

## How it talks to the app

The extension only ever connects to the local app; it has no server of its own.

| Request | Purpose |
| --- | --- |
| `GET http://127.0.0.1:17999/ping` | Status check. Expects `{"app":"zzodown","ok":true}`. |
| `POST http://127.0.0.1:17999/add` | Hand over one download (JSON body below). Any 2xx response counts as accepted. |

`POST /add` body — only `url` is required; empty fields are omitted:

```json
{
  "url": "https://example.com/files/report.pdf",
  "referer": "https://example.com/download-page",
  "cookie": "session=abc123; theme=dark",
  "user_agent": "Mozilla/5.0 …",
  "filename": "report.pdf"
}
```

- `referer` is the page containing the link/media (the frame URL inside an
  iframe), or the download's referrer when intercepting. It is omitted when
  you send a page itself.
- `cookie` is a ready-to-send `Cookie` header value built from the browser's
  cookies for that exact URL (including partitioned cookies for the referring
  site when the browser supports querying them), so login-protected downloads
  work in the app.
- `filename` comes from the browser download, or from the URL path when it
  looks like a file name; otherwise the app decides from the server response.

You can test the app side without the extension:

```sh
curl http://127.0.0.1:17999/ping
curl -X POST http://127.0.0.1:17999/add \
  -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com/file.zip"}'
```

### If the app is not running

- Context menu / popup sends fail with a red `!` badge on the toolbar icon
  (hover it for the reason). Nothing is queued — open zzodown and retry.
- With interception on, the app is pinged first (result cached for 10 s).
  If it does not answer, the browser download is **left completely alone**.

### Download interception

Off by default; enable it in the popup. When on, each new browser download is
cancelled and handed to zzodown instead, with these guards:

- Only `http(s)` downloads. `blob:`, `data:`, `file:` etc. stay in the browser.
- Downloads whose known size is under **1 MiB** stay in the browser (they often
  finish before they can be cancelled, and gain nothing from a manager).
  Unknown sizes are intercepted.
- The app must answer `/ping` first; otherwise nothing is cancelled.
- If the hand-off fails after cancelling, the download is restarted in the
  browser (and that restart is exempt from interception, so there is no loop).
- Downloads started by a form **POST** cannot be replayed faithfully — the app
  would issue a GET and may get a login/error page instead of the file. Turn
  interception off for sites that download that way. The same applies to
  one-time/signed URLs that expire on first use: the browser may have already
  consumed them before the hand-off.

## Permissions — and why

| Permission | Why |
| --- | --- |
| `contextMenus` | The "Download with zzodown" right-click entry. |
| `downloads` | Optional interception: observe, cancel and (on failure) restart browser downloads. |
| `cookies` | Read cookies for the exact URL being sent, so the app can fetch login-protected files. |
| `storage` | Remember the intercept toggle. |
| `activeTab` | Read the current tab's URL for "Send current tab URL". |
| host: `http://127.0.0.1:17999/*` | Talk to the desktop app. |
| host: `<all_urls>` | `cookies.getAll` only returns cookies for hosts the extension has host access to, and a download can come from any host — so cookie access for arbitrary download sites requires `<all_urls>`. It is **not** used to read page content: there are no content scripts, and cookies are only read for a URL you explicitly send (context menu / popup) or a download you chose to intercept. |

## Privacy

- **Localhost only.** The URL, referer, cookies and user agent are sent to
  `127.0.0.1:17999` on your own machine — never to any remote server. There is
  no analytics, no account, and no network code besides those two endpoints.
- Cookies are sensitive (they can carry your login session). They are only
  read for the specific download being handed over, and only handed to the
  local app. Treat the app's listener accordingly: anything that can POST to
  `127.0.0.1:17999` can ask zzodown to download something, so the app should
  keep its confirmation toast and bind to loopback only.
- The only stored data is the intercept on/off setting (`storage.local`).

## Firefox notes

- Firefox MV3 does not run background **service workers**; it uses a
  non-persistent **event page** declared with `background.scripts`. Chrome MV3
  requires `background.service_worker`. This manifest declares **both** keys
  pointing at the same `background.js`; Chrome 121+ ignores `scripts` and
  Firefox 121+ ignores `service_worker`, so one folder works in both. Older
  browsers may refuse the combined manifest, hence the 121 minimums.
- `browser_specific_settings.gecko.id` (`zzodown@localhost`) is required for
  signing MV3 add-ons. Change it to an ID under a domain you control before
  submitting to AMO.
- Before an AMO submission, add a
  `browser_specific_settings.gecko.data_collection_permissions` declaration
  (required for new extensions since November 2025) and choose the categories
  deliberately: this extension transmits cookies/auth data, albeit only to a
  local app on the user's machine. It is intentionally not declared here so a
  local/dev build does not make a possibly-wrong claim.
- Host permissions: current Firefox shows MV3 host permissions at install. On
  older versions you may need to grant site access manually in
  `about:addons` → zzodown → **Permissions**, or cookie sending will silently
  produce downloads without cookies.
- Private windows: the extension must be allowed in private windows
  (`about:addons` → zzodown → **Run in Private Windows**) to work there.
  Intercepted downloads do not expose their tab, so cookies for a
  private-window download may come from the default store and be missing;
  context-menu sends do use the correct cookie store.
- The `downloads` API differs slightly (e.g. filename/referrer availability),
  and very fast downloads can complete before interception cancels them; in
  that case the file simply stays downloaded in the browser and is not sent
  twice.

## Development

```
extension/
  manifest.json       MV3 manifest (Chrome + Firefox)
  background.js       Context menu, interception, app communication
  popup.html/.js      Toolbar popup (status, send tab, intercept toggle)
  generate-icons.js   Regenerates icons/ (Node only, no dependencies)
  icons/              icon16.png, icon48.png, icon128.png
```

```sh
node generate-icons.js          # rebuild the PNG icons
node --check background.js      # syntax-check
node --check popup.js
node --check generate-icons.js
```

There is no build step and there are no dependencies: load the folder as-is.

## Troubleshooting

- **Popup says "App not running"** — start zzodown, check
  `curl http://127.0.0.1:17999/ping`, then hit **Refresh** in the popup.
- **Red `!` badge** — hover the toolbar icon; the tooltip says what failed.
- **Download arrives without login / gets a login page** — the site may need
  cookies the extension could not read (host permission not granted in
  Firefox, private window, or a POST-based download). Try the context menu on
  the link instead of interception.
- **Interception does nothing** — check the toggle is on, the app is running,
  and the file is not a known size under 1 MiB or a `blob:` download.
