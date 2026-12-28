# zzodown v0.9.0

First public pre-release. Simple, practical, beautiful download manager
for macOS, Windows, and Linux (Tauri 2 + Rust).

## Highlights
- Multi-connection segmented downloads (up to 32), resume with If-Range
  change detection, persisted download list
- Smart Paste: paste any text — or a whole `curl` command — and zzodown
  extracts the links and headers
- Browser extension (Chrome/Firefox) with cookies + referer, optional
  download interception
- Queue with per-download priority (weighted 4:2:1 bandwidth sharing),
  global speed limit, scheduling, proxy (HTTP/SOCKS5), batch URL patterns
  `file[001-010].zip`, SHA-256 verification
- Sleep/shut down when all downloads complete
- Persian/English UI, dark/light, orange/charcoal/milky design

## Install
Download the installer for your OS from the release assets.
- macOS: `.dmg` (universal). Not notarized yet — right-click → Open.
- Windows: `.msi` / NSIS `.exe`.
- Linux: `.deb` / `.AppImage` / `.rpm`.

Browser extension: see `extension/README.md` (load unpacked).

## Known limits
No torrent/magnet, no video-site (yt-dlp) downloads, no FTP yet.
