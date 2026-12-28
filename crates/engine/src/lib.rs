//! zzodown-engine — multi-connection segmented downloader.
//!
//! - Probe (HEAD, falling back to a 1-byte Range GET) for size, range
//!   support, and filename (Content-Disposition, then URL).
//! - Segmented parallel download with Range requests (1–32 connections).
//! - Resume from a `.part` file plus a JSON sidecar with per-segment progress.
//! - Pause / resume / cancel, live speed + ETA via a progress callback.
//! - Single-connection fallback when the server does not support ranges.
//! - Category detection by extension, optional auto-sort into subfolders.
//! - Queue with a max-concurrent limit (higher priority first, then
//!   FIFO), per-download priority (High/Normal/Low): with a global
//!   speed limit the bandwidth is split by weight (4:2:1) via
//!   per-download token buckets; without a limit, priority scales the
//!   connection count (High x2 up to 32, Low /4) and queue order.
//!   Duplicate detection (same URL + folder),
//!   optional SHA-256 verification, pause-all / resume-all.
//! - One shared reqwest client, bounded 64 KiB write slices, and progress
//!   callbacks throttled to at most ~4/sec per download (state changes
//!   and the final state are always emitted).

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const USER_AGENT: &str = "zzodown/0.9";
/// Writes / hashing / rate-limit accounting happen in slices no larger
/// than this, so a huge network chunk never becomes a huge buffer copy.
const MAX_SLICE: usize = 64 * 1024;
/// Minimum gap between progress callbacks for a running download.
const EMIT_INTERVAL: Duration = Duration::from_millis(250);

/// Lowercase hex SHA-256 of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex(&hasher.finalize())
}

/// Lowercase hex SHA-256 of a file, read in bounded 64 KiB buffers.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; MAX_SLICE];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Accept `abc…`, `sha256:abc…`, any case; return the normalized digest.
pub fn normalize_checksum(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    let s = s
        .strip_prefix("sha256:")
        .or_else(|| s.strip_prefix("SHA256:"))
        .unwrap_or(s)
        .trim()
        .to_ascii_lowercase();
    if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(s)
    } else {
        Err("checksum must be a 64-character SHA-256 hex digest".into())
    }
}

/// Per-download priority. Weights split a global speed limit
/// 4:2:1 (High:Normal:Low); without a limit, priority scales the
/// connection count and queue order instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
}

impl Priority {
    pub fn weight(&self) -> u64 {
        match self {
            Priority::High => 4,
            Priority::Normal => 2,
            Priority::Low => 1,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Priority::High => "high",
            Priority::Normal => "normal",
            Priority::Low => "low",
        }
    }
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "high" => Ok(Priority::High),
            "normal" => Ok(Priority::Normal),
            "low" => Ok(Priority::Low),
            other => Err(format!("unknown priority: {other}")),
        }
    }
}

/// Connections actually used for a download: High doubles the user's
/// setting (cap 32), Low quarters it (floor 1), Normal keeps it.
pub fn effective_connections(base: u32, priority: Priority) -> u32 {
    match priority {
        Priority::High => (base.saturating_mul(2)).clamp(1, 32),
        Priority::Normal => base.clamp(1, 32),
        Priority::Low => (base / 4).max(1),
    }
}

/// One download's share of a global speed limit, by priority weight.
/// `total_weight` is the summed weight of all running downloads.
pub fn share_bps(limit_bps: u64, priority: Priority, total_weight: u64) -> f64 {
    if limit_bps == 0 {
        return 0.0; // unlimited
    }
    limit_bps as f64 * priority.weight() as f64 / total_weight.max(priority.weight()) as f64
}

/// Global speed limit (bytes/sec across all downloads; 0 = unlimited),
/// enforced as weighted per-download token buckets: each running
/// download may pass `share_bps(limit, its priority, total weight)`.
struct RateLimiter {
    limit_bps: AtomicU64,
}

impl RateLimiter {
    fn new() -> Self {
        Self {
            limit_bps: AtomicU64::new(0),
        }
    }
    fn limit(&self) -> u64 {
        self.limit_bps.load(Ordering::Relaxed)
    }
    fn set_limit(&self, bps: u64) {
        self.limit_bps.store(bps, Ordering::Relaxed);
    }
    /// Largest slice worth accounting at once at this share rate.
    fn slice_size(&self, rate_bps: f64) -> usize {
        if rate_bps <= 0.0 {
            MAX_SLICE
        } else {
            ((rate_bps / 8.0) as usize).clamp(1024, MAX_SLICE)
        }
    }
    /// Wait until `bytes` may pass at `rate_bps` (<= 0 = unlimited).
    /// Returns false if pause/cancel was requested while waiting
    /// (caller drops the unwritten slice). The bucket lives on the
    /// download, so all its segment workers share one allowance.
    async fn acquire(&self, bytes: usize, dl: &Download, rate_bps: f64) -> bool {
        loop {
            if rate_bps <= 0.0 {
                return true;
            }
            if dl.pause.load(Ordering::Relaxed) || dl.cancel.load(Ordering::Relaxed) {
                return false;
            }
            let wait = {
                let mut st = dl.bucket.lock().unwrap();
                let now = Instant::now();
                let capacity = (rate_bps / 4.0).clamp(2048.0, 256.0 * 1024.0);
                st.0 = (st.0 + now.duration_since(st.1).as_secs_f64() * rate_bps).min(capacity);
                st.1 = now;
                if st.0 >= bytes as f64 {
                    st.0 -= bytes as f64;
                    return true;
                }
                Duration::from_secs_f64((bytes as f64 - st.0) / rate_bps)
            };
            tokio::time::sleep(wait.min(Duration::from_millis(50))).await;
        }
    }
}

fn content_length(resp: &reqwest::Response) -> u64 {
    // resp.content_length() is 0 for HEAD responses; parse the header.
    resp.headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested)
// ---------------------------------------------------------------------------

pub fn category_for(filename: &str) -> &'static str {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "m4v" | "wmv" | "flv" | "ts" => "Video",
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "m4a" | "opus" => "Music",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "epub"
        | "csv" | "rtf" | "odt" => "Documents",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "iso" | "dmg" => "Archives",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "svg" | "heic" | "bmp" | "tiff" => "Images",
        "app" | "exe" | "msi" | "apk" | "deb" | "rpm" | "pkg" | "bin" => "Apps",
        _ => "Other",
    }
}

fn percent_decode(s: &str) -> String {
    // Total function: never slice the &str at byte offsets (a malformed
    // escape like "100%a\u{633}.zip" used to panic on a non-char-boundary).
    let bytes = s.as_bytes();
    let hex = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn safe_name(name: &str) -> String {
    // Strip path separators, control chars, and every character Windows
    // forbids in filenames ( : ? * < > | " ), on every platform, so a
    // name that is fine on macOS does not break on Windows.
    let cleaned: String = name
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '?' | '*' | '<' | '>' | '|' | '"')
                || (c as u32) < 0x20
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    // Windows also forbids trailing dots/spaces.
    let trimmed = cleaned
        .trim()
        .trim_end_matches(['.', ' '])
        .trim_start_matches('.')
        .trim();
    if trimmed.is_empty() {
        return "download".to_string();
    }
    // Reserved DOS device names (with or without extension).
    let stem = trimmed.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0');
    if reserved {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    }
}

pub fn filename_from(content_disposition: Option<&str>, url: &str) -> String {
    if let Some(cd) = content_disposition {
        // RFC 5987: filename*=UTF-8''name
        if let Some(pos) = cd.to_ascii_lowercase().find("filename*=") {
            let rest = &cd[pos + "filename*=".len()..];
            let value = rest
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"');
            let name = value.rsplit("''").next().unwrap_or(value);
            if !name.is_empty() {
                return safe_name(&percent_decode(name));
            }
        }
        if let Some(pos) = cd.to_ascii_lowercase().find("filename=") {
            let rest = &cd[pos + "filename=".len()..];
            let value = rest
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"');
            if !value.is_empty() {
                return safe_name(&percent_decode(value));
            }
        }
    }
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    // strip scheme://host so a bare domain yields no filename
    let path = match no_query.find("://") {
        Some(p) => match no_query[p + 3..].find('/') {
            Some(s) => &no_query[p + 3 + s..],
            None => "",
        },
        None => no_query,
    };
    let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if name.is_empty() {
        "download".to_string()
    } else {
        safe_name(&percent_decode(name))
    }
}

/// Smart Paste core: extract every http(s) URL from arbitrary text.
pub fn extract_urls(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let lower = text.to_ascii_lowercase();
    let mut i = 0;
    while i < text.len() {
        let rest = &lower[i..];
        let start = match (rest.find("http://"), rest.find("https://")) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let s = i + start;
        let mut e = s;
        for (idx, ch) in text[s..].char_indices() {
            if ch.is_whitespace() || "<>\"'()[]{}|\\^`".contains(ch) {
                break;
            }
            e = s + idx + ch.len_utf8();
        }
        let url = text[s..e]
            .trim_end_matches(['.', ',', ';', ':', '!', '?'])
            .to_string();
        if url.len() > "https://".len() && !out.contains(&url) {
            out.push(url);
        }
        i = e.max(s + 1);
    }
    out
}

/// Custom request headers for one download (from the browser
/// extension, a pasted curl command, or the advanced fields).
/// Sent on the probe and on every connection; persisted with the
/// download so resume after an app restart keeps working on
/// cookie/referer-protected links.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadHeaders {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cookie: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub referer: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_agent: String,
    /// Any other headers (name, value), e.g. from `curl -H`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<(String, String)>,
}

impl DownloadHeaders {
    pub fn is_empty(&self) -> bool {
        self.cookie.is_empty()
            && self.referer.is_empty()
            && self.user_agent.is_empty()
            && self.extra.is_empty()
    }
    /// Drop header names/values that could break the request or
    /// smuggle extra headers (CR/LF), and skip Range/If-Range/Host
    /// which the engine controls itself.
    pub fn sanitized(mut self) -> Self {
        let clean = |v: &str| v.replace(['\r', '\n'], " ").trim().to_string();
        self.cookie = clean(&self.cookie);
        self.referer = clean(&self.referer);
        self.user_agent = clean(&self.user_agent);
        self.extra.retain(|(name, value)| {
            let n = name.trim().to_ascii_lowercase();
            !n.is_empty()
                && !matches!(n.as_str(), "range" | "if-range" | "host" | "content-length")
                && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !value.contains(['\r', '\n'])
        });
        self
    }
    fn apply(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if !self.cookie.is_empty() {
            req = req.header(reqwest::header::COOKIE, &self.cookie);
        }
        if !self.referer.is_empty() {
            req = req.header(reqwest::header::REFERER, &self.referer);
        }
        if !self.user_agent.is_empty() {
            req = req.header(reqwest::header::USER_AGENT, &self.user_agent);
        }
        for (name, value) in &self.extra {
            req = req.header(name.as_str(), value.as_str());
        }
        req
    }
}

/// A download request recovered from a pasted curl command.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurlCommand {
    pub url: String,
    pub headers: DownloadHeaders,
    pub filename: Option<String>,
}

/// Split a shell-ish command line honoring single/double quotes,
/// backslash escapes and `^` line continuations (Windows cmd).
fn shell_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    let mut quote: Option<char> = None;
    let mut started = false;
    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            Some('"') => {
                if c == '"' {
                    quote = None;
                } else if c == '\\' {
                    match chars.peek() {
                        Some(&n) if matches!(n, '"' | '\\' | '$' | '`') => {
                            cur.push(n);
                            chars.next();
                        }
                        _ => cur.push(c),
                    }
                } else {
                    cur.push(c);
                }
            }
            _ => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    started = true;
                }
                '\\' | '^' => match chars.peek() {
                    Some('\n') | Some('\r') => {
                        chars.next();
                    }
                    Some(&n) => {
                        cur.push(n);
                        chars.next();
                        started = true;
                    }
                    None => {}
                },
                c if c.is_whitespace() => {
                    if started || !cur.is_empty() {
                        words.push(std::mem::take(&mut cur));
                        started = false;
                    }
                }
                _ => {
                    cur.push(c);
                    started = true;
                }
            },
        }
    }
    if started || !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// Parse a pasted `curl ...` command (e.g. Chrome DevTools
/// "Copy as cURL") into URL + headers. Returns None when the text
/// is not a curl command with an http(s) URL.
pub fn parse_curl(text: &str) -> Option<CurlCommand> {
    let words = shell_words(text.trim());
    let first = words.first()?;
    let base = first.rsplit(['/', '\\']).next().unwrap_or(first);
    if !base.eq_ignore_ascii_case("curl") && !base.eq_ignore_ascii_case("curl.exe") {
        return None;
    }
    let mut out = CurlCommand::default();
    let mut i = 1;
    let value_flags = [
        "-H",
        "--header",
        "-b",
        "--cookie",
        "-e",
        "--referer",
        "-A",
        "--user-agent",
        "-o",
        "--output",
        "--url",
        "-u",
        "--user",
        "-X",
        "--request",
        "--data",
        "--data-raw",
        "--data-binary",
        "-d",
        "--form",
        "-F",
        "--proxy",
        "-x",
        "--connect-timeout",
        "--max-time",
        "-m",
        "--retry",
        "--cacert",
        "--cert",
        "--key",
        "-w",
        "--write-out",
        "--resolve",
        "--interface",
    ];
    while i < words.len() {
        let w = words[i].clone();
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if f.starts_with('-') => (f.to_string(), Some(v.to_string())),
            _ => (w.clone(), None),
        };
        let mut take = |i: &mut usize| -> Option<String> {
            if let Some(v) = &inline {
                return Some(v.clone());
            }
            *i += 1;
            words.get(*i).cloned()
        };
        match flag.as_str() {
            "-H" | "--header" => {
                if let Some(h) = take(&mut i) {
                    if let Some((name, value)) = h.split_once(':') {
                        let (name, value) = (name.trim(), value.trim());
                        match name.to_ascii_lowercase().as_str() {
                            "cookie" => out.headers.cookie = value.to_string(),
                            "referer" | "referrer" => out.headers.referer = value.to_string(),
                            "user-agent" => out.headers.user_agent = value.to_string(),
                            _ => out
                                .headers
                                .extra
                                .push((name.to_string(), value.to_string())),
                        }
                    }
                }
            }
            "-b" | "--cookie" => {
                if let Some(v) = take(&mut i) {
                    out.headers.cookie = v;
                }
            }
            "-e" | "--referer" => {
                if let Some(v) = take(&mut i) {
                    out.headers.referer = v;
                }
            }
            "-A" | "--user-agent" => {
                if let Some(v) = take(&mut i) {
                    out.headers.user_agent = v;
                }
            }
            "-o" | "--output" => {
                if let Some(v) = take(&mut i) {
                    if v != "-" {
                        out.filename = Some(safe_name(&v));
                    }
                }
            }
            "--url" => {
                if let Some(v) = take(&mut i) {
                    out.url = v;
                }
            }
            f if value_flags.contains(&f) => {
                let _ = take(&mut i);
            }
            f if f.starts_with('-') && f.len() > 1 => {}
            _ => {
                let lower = w.to_ascii_lowercase();
                if (lower.starts_with("http://") || lower.starts_with("https://"))
                    && out.url.is_empty()
                {
                    out.url = w.clone();
                }
            }
        }
        i += 1;
    }
    if out.url.is_empty() {
        return None;
    }
    out.headers = out.headers.sanitized();
    Some(out)
}

/// Expand a batch URL pattern: `file[001-010].zip`, optional step
/// `[1-20:2]`, several patterns expand as a cartesian product.
/// Capped at 500 URLs. A URL without a valid pattern returns itself.
pub fn expand_batch_pattern(url: &str) -> Vec<String> {
    fn expand_one(url: &str) -> Option<Vec<String>> {
        let open = url.find('[')?;
        let close = url[open..].find(']')? + open;
        let inner = &url[open + 1..close];
        let (range, step) = match inner.split_once(':') {
            Some((r, s)) => (r, s.trim().parse::<i64>().ok()?),
            None => (inner, 1),
        };
        let (a, b) = range.split_once('-')?;
        let (a, b) = (a.trim(), b.trim());
        let (start, end): (i64, i64) = (a.parse().ok()?, b.parse().ok()?);
        if step == 0 || (end - start).abs() > 100_000 {
            return None;
        }
        let width = a.len().max(b.len());
        let pad = a.starts_with('0') || b.starts_with('0');
        let step = if end >= start {
            step.abs()
        } else {
            -step.abs()
        };
        let mut nums = Vec::new();
        let mut n = start;
        loop {
            nums.push(if pad {
                format!("{n:0width$}", width = width)
            } else {
                n.to_string()
            });
            if nums.len() > 500 || n == end {
                break;
            }
            n += step;
            if (step > 0 && n > end) || (step < 0 && n < end) {
                break;
            }
        }
        let mut out = Vec::new();
        for num in nums {
            let replaced = format!("{}{}{}", &url[..open], num, &url[close + 1..]);
            // Recurse for further patterns in the remainder.
            match expand_one(&replaced) {
                Some(more) => out.extend(more),
                None => out.push(replaced),
            }
            if out.len() >= 500 {
                out.truncate(500);
                break;
            }
        }
        Some(out)
    }
    expand_one(url).unwrap_or_else(|| vec![url.to_string()])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub start: u64,
    pub end: u64, // inclusive
    pub done: u64,
}

impl Segment {
    pub fn size(&self) -> u64 {
        self.end - self.start + 1
    }
    pub fn complete(&self) -> bool {
        self.done >= self.size()
    }
}

pub fn split_segments(total: u64, connections: u32) -> Vec<Segment> {
    if total == 0 {
        return Vec::new();
    }
    let by_size = (total / (256 * 1024)).max(1);
    let n = (connections.max(1) as u64).min(by_size).min(total);
    let size = total / n;
    (0..n)
        .map(|i| Segment {
            start: i * size,
            end: if i == n - 1 {
                total - 1
            } else {
                (i + 1) * size - 1
            },
            done: 0,
        })
        .collect()
}

fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|s| s.to_str());
    for i in 1..10000 {
        let name = match ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        let cand = path.with_file_name(name);
        if !cand.exists() {
            return cand;
        }
    }
    path.to_path_buf()
}

fn header_str(resp: &reqwest::Response, name: reqwest::header::HeaderName) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Reserve a filename in `dir` that collides with nothing: no other
/// download in the same folder, no finished file, and no `.part` /
/// sidecar belonging to a different URL. A sidecar whose URL matches
/// this download is its own resume state and may be reused.
fn reserve_filename(
    dir: &Path,
    wanted: &str,
    url: &str,
    taken: &std::collections::HashSet<String>,
) -> String {
    let free = |name: &str| -> bool {
        if taken.contains(name) {
            return false;
        }
        if dir.join(name).exists() {
            return false;
        }
        let sidecar = dir.join(format!("{name}.part.zzodown.json"));
        if sidecar.exists() {
            let own = std::fs::read_to_string(&sidecar)
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .and_then(|v| v["url"].as_str().map(|u| u == url))
                .unwrap_or(false);
            if !own {
                return false;
            }
        } else if dir.join(format!("{name}.part")).exists() {
            return false;
        }
        true
    };
    if free(wanted) {
        return wanted.to_string();
    }
    let path = Path::new(wanted);
    let stem = path.file_stem().and_then(|x| x.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|x| x.to_str());
    for i in 1..10000 {
        let cand = match ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        if free(&cand) {
            return cand;
        }
    }
    wanted.to_string()
}

// ---------------------------------------------------------------------------
// Download state
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadInfo {
    pub id: String,
    pub url: String,
    pub filename: String,
    pub category: String,
    pub dest_dir: String,
    pub total: u64,
    pub downloaded: u64,
    pub percent: f64,
    /// queued|downloading|paused|completed|error|cancelled|checksum_failed
    pub status: String,
    pub error: String,
    pub connections: u32,
    pub speed: u64,       // bytes/sec
    pub eta: Option<u64>, // seconds
    pub created: u64,     // unix millis
    pub finished_path: String,
    /// Normalized expected SHA-256 ("" when none was given).
    #[serde(default)]
    pub expected_sha256: String,
    /// Actual SHA-256, filled in after verification ("" until then;
    /// only computed when an expected checksum was given).
    #[serde(default)]
    pub sha256: String,
    /// True only on the value returned by `add` when this download
    /// already existed (same URL + folder) and nothing new was started.
    #[serde(default)]
    pub duplicate: bool,
    /// Bandwidth/queue priority: "high" | "normal" | "low".
    #[serde(default)]
    pub priority: Priority,
    /// Real per-segment progress (start/end inclusive, done bytes).
    /// Empty before the download starts; single-connection downloads
    /// report one segment spanning the whole file.
    #[serde(default)]
    pub segments: Vec<Segment>,
    /// Unix seconds when a scheduled download should start
    /// (status "scheduled"); None = start as soon as possible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_at: Option<u64>,
    /// True when custom headers (cookie/referer/UA) are attached.
    /// Header values themselves are never sent to the frontend.
    #[serde(default)]
    pub has_headers: bool,
}

/// Optional per-download settings for [`DownloadManager::add_with_options`].
#[derive(Clone, Debug)]
pub struct AddOptions {
    pub connections: u32,
    pub auto_sort: bool,
    /// Optional expected SHA-256 hex digest (`sha256:` prefix allowed).
    pub expected_sha256: Option<String>,
    /// Optional filename override (sanitized before use).
    pub filename: Option<String>,
    /// Starting priority (default Normal).
    pub priority: Priority,
    /// Custom cookie/referer/user-agent/extra headers.
    pub headers: DownloadHeaders,
    /// Start at this unix time (seconds) instead of immediately.
    pub scheduled_at: Option<u64>,
}

impl Default for AddOptions {
    fn default() -> Self {
        Self {
            connections: 8,
            auto_sort: false,
            expected_sha256: None,
            filename: None,
            priority: Priority::Normal,
            headers: DownloadHeaders::default(),
            scheduled_at: None,
        }
    }
}

struct Download {
    info: Mutex<DownloadInfo>,
    segments: Mutex<Vec<Segment>>,
    single_done: AtomicU64,
    range_ok: AtomicBool,
    pause: AtomicBool,
    cancel: AtomicBool,
    running: AtomicBool,
    last_emit: Mutex<Option<Instant>>,
    speed_state: Mutex<(u64, Instant, f64)>, // last bytes, last time, smoothed speed
    bucket: Mutex<(f64, Instant)>,           // weighted rate-limit tokens
    /// Server validators captured at probe time, persisted in the
    /// sidecar and sent as If-Range on resume so a changed file on
    /// the server is detected instead of silently mixed.
    etag: Mutex<Option<String>>,
    last_modified: Mutex<Option<String>>,
    /// Set by remove(): suppresses sidecar writes / finish rename so
    /// deleted files are not recreated by a winding-down worker.
    removed: AtomicBool,
    /// Set by a worker that detected the server file changed
    /// (validator mismatch / 200 instead of 206): restart cleanly.
    restart: AtomicBool,
    /// Set when the server claimed Range support but answers 200.
    range_broken: AtomicBool,
    headers: Mutex<DownloadHeaders>,
}

impl Download {
    fn part_path(&self) -> PathBuf {
        let i = self.info.lock().unwrap();
        Path::new(&i.dest_dir).join(format!("{}.part", i.filename))
    }
    fn sidecar_path(&self) -> PathBuf {
        let i = self.info.lock().unwrap();
        Path::new(&i.dest_dir).join(format!("{}.part.zzodown.json", i.filename))
    }
    fn downloaded(&self) -> u64 {
        let segs = self.segments.lock().unwrap();
        if segs.is_empty() {
            self.single_done.load(Ordering::Relaxed)
        } else {
            segs.iter().map(|s| s.done).sum()
        }
    }
    fn snapshot(&self) -> DownloadInfo {
        let mut info = self.info.lock().unwrap().clone();
        info.downloaded = self.downloaded();
        info.segments = {
            let segs = self.segments.lock().unwrap();
            if !segs.is_empty() {
                segs.clone()
            } else if info.total > 0 {
                vec![Segment {
                    start: 0,
                    end: info.total - 1,
                    done: self.single_done.load(Ordering::Relaxed).min(info.total),
                }]
            } else {
                Vec::new()
            }
        };
        info.percent = if info.total > 0 {
            (1000.0 * info.downloaded as f64 / info.total as f64).round() / 10.0
        } else {
            0.0
        };
        // speed / eta
        let mut st = self.speed_state.lock().unwrap();
        let now = Instant::now();
        let dt = now.duration_since(st.1).as_secs_f64();
        if dt >= 0.4 {
            let inst = info.downloaded.saturating_sub(st.0) as f64 / dt;
            st.2 = if st.2 == 0.0 {
                inst
            } else {
                0.6 * st.2 + 0.4 * inst
            };
            st.0 = info.downloaded;
            st.1 = now;
        }
        if info.status == "downloading" {
            info.speed = st.2 as u64;
            info.eta = if st.2 > 0.0 && info.total > info.downloaded {
                Some(((info.total - info.downloaded) as f64 / st.2) as u64)
            } else {
                None
            };
        } else {
            info.speed = 0;
            info.eta = None;
        }
        info
    }
    fn set_status(&self, status: &str, error: &str) {
        let mut i = self.info.lock().unwrap();
        i.status = status.to_string();
        i.error = error.to_string();
    }
    fn validator(&self) -> Option<String> {
        self.etag
            .lock()
            .unwrap()
            .clone()
            .or_else(|| self.last_modified.lock().unwrap().clone())
    }
    /// Compare a response's validators with the stored ones, adopting
    /// fresh values. Returns true when the server file has CHANGED
    /// since the stored progress was downloaded.
    fn check_validators(&self, resp: &reqwest::Response) -> bool {
        let mut changed = false;
        if let Some(etag) = header_str(resp, reqwest::header::ETAG) {
            let mut cur = self.etag.lock().unwrap();
            if let Some(old) = cur.as_ref() {
                if *old != etag {
                    changed = true;
                }
            }
            *cur = Some(etag);
        } else if let Some(lm) = header_str(resp, reqwest::header::LAST_MODIFIED) {
            let mut cur = self.last_modified.lock().unwrap();
            if let Some(old) = cur.as_ref() {
                if *old != lm {
                    changed = true;
                }
            }
            *cur = Some(lm);
        }
        changed
    }
    fn save_state(&self) {
        if self.removed.load(Ordering::Relaxed) {
            return; // removed: never recreate the sidecar
        }
        let data = {
            let info = self.info.lock().unwrap();
            serde_json::json!({
                "url": info.url, "filename": info.filename, "total": info.total,
                "expected_sha256": info.expected_sha256,
                "priority": info.priority.as_str(),
                "segments": *self.segments.lock().unwrap(),
                "single_done": self.single_done.load(Ordering::Relaxed),
                "headers": *self.headers.lock().unwrap(),
                "etag": *self.etag.lock().unwrap(),
                "last_modified": *self.last_modified.lock().unwrap(),
            })
        };
        let _ = std::fs::write(self.sidecar_path(), data.to_string());
    }
    fn load_state(&self) -> bool {
        let (url, total) = {
            let i = self.info.lock().unwrap();
            (i.url.clone(), i.total)
        };
        if !self.part_path().exists() {
            return false;
        }
        let Ok(text) = std::fs::read_to_string(self.sidecar_path()) else {
            return false;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            return false;
        };
        if v["url"].as_str() != Some(&url) || v["total"].as_u64() != Some(total) {
            return false;
        }
        if let Ok(segs) = serde_json::from_value::<Vec<Segment>>(v["segments"].clone()) {
            *self.segments.lock().unwrap() = segs;
        }
        self.single_done
            .store(v["single_done"].as_u64().unwrap_or(0), Ordering::Relaxed);
        if let Some(saved) = v["priority"].as_str() {
            if let Ok(priority) = Priority::parse(saved) {
                self.info.lock().unwrap().priority = priority;
            }
        }
        if let Some(etag) = v["etag"].as_str() {
            let mut cur = self.etag.lock().unwrap();
            if cur.is_none() {
                *cur = Some(etag.to_string());
            }
        }
        if let Some(lm) = v["last_modified"].as_str() {
            let mut cur = self.last_modified.lock().unwrap();
            if cur.is_none() {
                *cur = Some(lm.to_string());
            }
        }
        if let Ok(headers) = serde_json::from_value::<DownloadHeaders>(v["headers"].clone()) {
            let mut cur = self.headers.lock().unwrap();
            if cur.is_empty() && !headers.is_empty() {
                *cur = headers;
                self.info.lock().unwrap().has_headers = true;
            }
        }
        if let Some(expected) = v["expected_sha256"].as_str() {
            let mut i = self.info.lock().unwrap();
            if i.expected_sha256.is_empty() {
                i.expected_sha256 = expected.to_string();
            }
        }
        true
    }
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub type ProgressCallback = Arc<dyn Fn(DownloadInfo) + Send + Sync>;

/// Folder equality for duplicate detection (canonical when possible).
fn same_dir(a: &str, b: &Path) -> bool {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(Path::new(a)) == canon(b)
}

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

pub struct DownloadManager {
    /// The one shared HTTP client for every probe and connection
    /// (connection pooling is reused across downloads). Behind a
    /// Mutex so set_proxy() can swap it; clones are cheap (Arc).
    client: Mutex<reqwest::Client>,
    proxy_url: Mutex<Option<String>>,
    scheduler_running: AtomicBool,
    downloads: Mutex<HashMap<String, Arc<Download>>>,
    /// FIFO of download ids waiting for a concurrency slot.
    queue: Mutex<VecDeque<String>>,
    pump_lock: Mutex<()>,
    active: AtomicU64,
    max_concurrent: AtomicU64,
    limiter: RateLimiter,
    /// Summed priority weights of currently running downloads.
    total_weight: Mutex<u64>,
    on_progress: Mutex<Option<ProgressCallback>>,
    counter: AtomicU64,
    /// Captured so sync entry points (resume, set_max_concurrent, …)
    /// can spawn even when called outside a Tokio runtime context.
    runtime: Mutex<Option<tokio::runtime::Handle>>,
    /// Where the download list is persisted (None = in-memory only).
    persistence_path: Mutex<Option<PathBuf>>,
    /// Stall timeout for a single read (ms). A connection that goes
    /// silent longer than this errors and is retried.
    read_timeout_ms: AtomicU64,
}

impl Default for DownloadManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadManager {
    fn build_client(proxy: Option<&str>) -> Result<reqwest::Client, String> {
        let mut builder = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(32)
            .pool_idle_timeout(Duration::from_secs(30));
        if let Some(url) = proxy.map(str::trim).filter(|u| !u.is_empty()) {
            // http://, https://, socks5://, socks5h:// (with optional
            // user:pass@). reqwest validates the scheme.
            builder = builder.proxy(reqwest::Proxy::all(url).map_err(|e| e.to_string())?);
        }
        builder.build().map_err(|e| e.to_string())
    }

    pub fn new() -> Self {
        let client = Self::build_client(None).expect("reqwest client");
        Self {
            client: Mutex::new(client),
            proxy_url: Mutex::new(None),
            scheduler_running: AtomicBool::new(false),
            downloads: Mutex::new(HashMap::new()),
            queue: Mutex::new(VecDeque::new()),
            pump_lock: Mutex::new(()),
            active: AtomicU64::new(0),
            max_concurrent: AtomicU64::new(3),
            limiter: RateLimiter::new(),
            total_weight: Mutex::new(0),
            on_progress: Mutex::new(None),
            counter: AtomicU64::new(0),
            runtime: Mutex::new(tokio::runtime::Handle::try_current().ok()),
            persistence_path: Mutex::new(None),
            read_timeout_ms: AtomicU64::new(30_000),
        }
    }

    pub fn set_progress_callback(&self, cb: ProgressCallback) {
        *self.on_progress.lock().unwrap() = Some(cb);
    }

    /// Stall timeout for one read (default 30 s). A connection that
    /// goes silent longer than this is dropped and retried.
    pub fn set_read_timeout(&self, timeout: Duration) {
        self.read_timeout_ms
            .store(timeout.as_millis().max(50) as u64, Ordering::Relaxed);
    }
    fn client(&self) -> reqwest::Client {
        self.client.lock().unwrap().clone()
    }

    /// Route all downloads through a proxy: `http://host:port`,
    /// `socks5://user:pass@host:port`, … Empty/None = direct.
    /// Applies to new requests; running connections finish as-is.
    pub fn set_proxy(&self, proxy: Option<&str>) -> Result<(), String> {
        let url = proxy.map(str::trim).filter(|u| !u.is_empty());
        if let Some(u) = url {
            let lower = u.to_ascii_lowercase();
            if !["http://", "https://", "socks5://", "socks5h://"]
                .iter()
                .any(|p| lower.starts_with(p))
            {
                return Err("proxy must start with http://, https:// or socks5://".into());
            }
        }
        let client = Self::build_client(url)?;
        *self.client.lock().unwrap() = client;
        *self.proxy_url.lock().unwrap() = url.map(|u| u.to_string());
        Ok(())
    }

    pub fn proxy(&self) -> Option<String> {
        self.proxy_url.lock().unwrap().clone()
    }

    fn read_timeout(&self) -> Duration {
        Duration::from_millis(self.read_timeout_ms.load(Ordering::Relaxed).max(50))
    }

    /// Persist the download list to `path` (JSON) on every state
    /// change, so closing the app no longer loses the list.
    pub fn set_persistence_path(&self, path: PathBuf) {
        // Do not persist here: that would overwrite the saved list
        // with the (still empty) in-memory one before restore_list().
        *self.persistence_path.lock().unwrap() = Some(path);
    }

    fn persist_list(&self) {
        let Some(path) = self.persistence_path.lock().unwrap().clone() else {
            return;
        };
        let records: Vec<serde_json::Value> = self
            .downloads
            .lock()
            .unwrap()
            .values()
            .map(|dl| {
                let info = dl.snapshot();
                serde_json::json!({
                    "info": info,
                    "etag": *dl.etag.lock().unwrap(),
                    "last_modified": *dl.last_modified.lock().unwrap(),
                    "headers": *dl.headers.lock().unwrap(),
                    "range_ok": dl.range_ok.load(Ordering::Relaxed),
                    "single_done": dl.single_done.load(Ordering::Relaxed),
                })
            })
            .collect();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Write-then-rename so a crash mid-write keeps the old list.
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, serde_json::to_string(&records).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    /// Restore a list previously written by `set_persistence_path`.
    /// Downloads that were queued/downloading come back as paused and
    /// resumable (their `.part` + sidecar carry the progress).
    /// Returns how many entries were restored.
    pub fn restore_list(&self) -> usize {
        let Some(path) = self.persistence_path.lock().unwrap().clone() else {
            return 0;
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            return 0;
        };
        let Ok(records) = serde_json::from_str::<Vec<serde_json::Value>>(&text) else {
            return 0;
        };
        let mut restored = 0;
        for rec in records {
            let Ok(mut info) = serde_json::from_value::<DownloadInfo>(rec["info"].clone()) else {
                continue;
            };
            if matches!(info.status.as_str(), "downloading" | "queued") {
                info.status = "paused".into();
            }
            info.has_headers = serde_json::from_value::<DownloadHeaders>(rec["headers"].clone())
                .map(|h| !h.is_empty())
                .unwrap_or(false);
            info.speed = 0;
            info.eta = None;
            info.duplicate = false;
            let segments = info.segments.clone();
            let dl = Arc::new(Download {
                segments: Mutex::new(segments),
                single_done: AtomicU64::new(rec["single_done"].as_u64().unwrap_or(0)),
                range_ok: AtomicBool::new(rec["range_ok"].as_bool().unwrap_or(false)),
                pause: AtomicBool::new(false),
                cancel: AtomicBool::new(false),
                running: AtomicBool::new(false),
                last_emit: Mutex::new(None),
                speed_state: Mutex::new((0, Instant::now(), 0.0)),
                bucket: Mutex::new((0.0, Instant::now())),
                etag: Mutex::new(rec["etag"].as_str().map(|x| x.to_string())),
                last_modified: Mutex::new(rec["last_modified"].as_str().map(|x| x.to_string())),
                removed: AtomicBool::new(false),
                restart: AtomicBool::new(false),
                range_broken: AtomicBool::new(false),
                headers: Mutex::new(
                    serde_json::from_value::<DownloadHeaders>(rec["headers"].clone())
                        .unwrap_or_default(),
                ),
                info: Mutex::new(info),
            });
            // Sidecar (if present) is the freshest progress source.
            dl.load_state();
            let id = dl.info.lock().unwrap().id.clone();
            let mut downloads = self.downloads.lock().unwrap();
            if !downloads.contains_key(&id) {
                downloads.insert(id, dl);
                restored += 1;
            }
        }
        restored
    }

    // ---------------- settings ----------------

    pub fn max_concurrent(&self) -> u32 {
        self.max_concurrent.load(Ordering::Relaxed) as u32
    }

    /// Cap on simultaneously downloading items (1–10, default 3).
    /// Raising it immediately starts queued downloads.
    pub fn set_max_concurrent(self: &Arc<Self>, n: u32) {
        self.max_concurrent
            .store(n.clamp(1, 10) as u64, Ordering::Relaxed);
        self.pump();
    }

    /// Global speed limit in bytes/sec across all downloads;
    /// 0 = unlimited (the default).
    pub fn speed_limit_bps(&self) -> u64 {
        self.limiter.limit()
    }

    pub fn set_speed_limit_bps(&self, bps: u64) {
        self.limiter.set_limit(bps);
    }

    /// This download's current share of the global limit (0 = unlimited).
    fn share_rate(&self, dl: &Download) -> f64 {
        let priority = dl.info.lock().unwrap().priority;
        share_bps(
            self.limiter.limit(),
            priority,
            *self.total_weight.lock().unwrap(),
        )
    }

    /// Set a download's priority. Applies immediately to bandwidth
    /// sharing, reorders it within the queue, and persists in the
    /// resume sidecar. Connection-count scaling applies from the
    /// next (re)start.
    pub fn set_priority(&self, id: &str, priority: Priority) -> Result<DownloadInfo, String> {
        let dl = self.get(id)?;
        {
            let mut total = self.total_weight.lock().unwrap();
            let mut info = dl.info.lock().unwrap();
            if dl.running.load(Ordering::Relaxed) {
                *total = total
                    .saturating_sub(info.priority.weight())
                    .saturating_add(priority.weight());
            }
            info.priority = priority;
        }
        // No burst credit carried across a priority change.
        *dl.bucket.lock().unwrap() = (0.0, Instant::now());
        dl.save_state();
        self.emit_force(&dl);
        Ok(dl.snapshot())
    }

    fn remember_runtime(&self) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            *self.runtime.lock().unwrap() = Some(handle);
        }
    }

    /// Progress callback, coalesced to at most ~4/sec per download
    /// while it is downloading. Any other status (queued, paused,
    /// completed, …) is always delivered immediately.
    fn emit(&self, dl: &Download) {
        if dl.info.lock().unwrap().status == "downloading" {
            let mut last = dl.last_emit.lock().unwrap();
            if last.map(|t| t.elapsed() < EMIT_INTERVAL).unwrap_or(false) {
                return; // coalesced: the next tick carries fresh numbers
            }
            *last = Some(Instant::now());
        }
        self.emit_force(dl);
    }

    fn emit_force(&self, dl: &Download) {
        self.persist_list();
        *dl.last_emit.lock().unwrap() = Some(Instant::now());
        let cb = self.on_progress.lock().unwrap().clone();
        if let Some(cb) = cb {
            cb(dl.snapshot());
        }
    }

    /// Schedule (or reschedule) a download to start at unix time
    /// `at_secs`. Past times start immediately. Works for queued,
    /// paused, errored and already-scheduled downloads.
    pub fn set_schedule(self: &Arc<Self>, id: &str, at_secs: u64) -> Result<DownloadInfo, String> {
        let dl = self.get(id)?;
        let status = dl.info.lock().unwrap().status.clone();
        if !["queued", "paused", "error", "cancelled", "scheduled"].contains(&status.as_str()) {
            return Err(format!("cannot schedule a {status} download"));
        }
        self.dequeue(id);
        dl.pause.store(false, Ordering::Relaxed);
        dl.cancel.store(false, Ordering::Relaxed);
        dl.info.lock().unwrap().scheduled_at = Some(at_secs);
        if at_secs <= unix_now_secs() {
            dl.info.lock().unwrap().scheduled_at = None;
            dl.set_status("queued", "");
            self.enqueue(id);
            self.emit_force(&dl);
            self.pump();
        } else {
            dl.set_status("scheduled", "");
            self.emit_force(&dl);
            self.ensure_scheduler();
        }
        Ok(dl.snapshot())
    }

    /// Start the schedule ticker if any restored download is
    /// scheduled (call after restore_list).
    pub fn kick_scheduler(self: &Arc<Self>) {
        let any = self
            .downloads
            .lock()
            .unwrap()
            .values()
            .any(|dl| dl.info.lock().unwrap().status == "scheduled");
        if any {
            self.ensure_scheduler();
        }
    }

    /// Background ticker: promotes due scheduled downloads to the
    /// queue. Started lazily, stops when nothing is scheduled.
    fn ensure_scheduler(self: &Arc<Self>) {
        self.remember_runtime();
        if self.scheduler_running.swap(true, Ordering::Relaxed) {
            return;
        }
        let mgr = self.clone();
        let task = async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let now = unix_now_secs();
                let mut any_scheduled = false;
                let due: Vec<Arc<Download>> = {
                    let downloads = mgr.downloads.lock().unwrap();
                    downloads
                        .values()
                        .filter(|dl| {
                            let info = dl.info.lock().unwrap();
                            if info.status == "scheduled" {
                                any_scheduled = true;
                                info.scheduled_at.map(|t| t <= now).unwrap_or(true)
                            } else {
                                false
                            }
                        })
                        .cloned()
                        .collect()
                };
                for dl in due {
                    let id = dl.info.lock().unwrap().id.clone();
                    dl.info.lock().unwrap().scheduled_at = None;
                    dl.set_status("queued", "");
                    mgr.enqueue(&id);
                    mgr.emit_force(&dl);
                }
                mgr.pump();
                if !any_scheduled {
                    mgr.scheduler_running.store(false, Ordering::Relaxed);
                    // A schedule may have landed while we were
                    // deciding to stop: re-check before exiting.
                    let again = mgr
                        .downloads
                        .lock()
                        .unwrap()
                        .values()
                        .any(|dl| dl.info.lock().unwrap().status == "scheduled");
                    if again && !mgr.scheduler_running.swap(true, Ordering::Relaxed) {
                        continue;
                    }
                    if again {
                        return; // another ticker took over
                    }
                    return;
                }
            }
        };
        match self.runtime.lock().unwrap().clone() {
            Some(handle) => {
                handle.spawn(task);
            }
            None => {
                tokio::spawn(task);
            }
        }
    }

    // ---------------- queue ----------------

    fn enqueue(&self, id: &str) {
        let mut q = self.queue.lock().unwrap();
        if !q.iter().any(|x| x == id) {
            q.push_back(id.to_string());
        }
    }

    fn dequeue(&self, id: &str) {
        self.queue.lock().unwrap().retain(|x| x != id);
    }

    /// Start queued downloads while a concurrency slot is free.
    fn pump(self: &Arc<Self>) {
        self.remember_runtime();
        let _guard = self.pump_lock.lock().unwrap();
        loop {
            if self.active.load(Ordering::Relaxed) >= self.max_concurrent.load(Ordering::Relaxed) {
                return;
            }
            // First queued id that still exists, is still queued, and is
            // not a previous run of itself still winding down.
            let next = {
                let downloads = self.downloads.lock().unwrap();
                let mut queue = self.queue.lock().unwrap();
                // Highest priority first; FIFO within the same priority.
                let pos = queue
                    .iter()
                    .enumerate()
                    .filter_map(|(i, id)| {
                        downloads.get(id).and_then(|dl| {
                            let info = dl.info.lock().unwrap();
                            (!dl.running.load(Ordering::Relaxed) && info.status == "queued")
                                .then(|| (i, info.priority.weight()))
                        })
                    })
                    .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
                    .map(|(i, _)| i);
                match pos {
                    Some(p) => {
                        let id = queue.remove(p).unwrap();
                        downloads.get(&id).cloned()
                    }
                    None => {
                        // Drop ids that no longer exist / are not queued.
                        queue.retain(|id| {
                            downloads
                                .get(id)
                                .map(|dl| dl.info.lock().unwrap().status == "queued")
                                == Some(true)
                        });
                        None
                    }
                }
            };
            match next {
                Some(dl) => self.start(dl),
                None => return,
            }
        }
    }

    /// Actually run a download now (caller checked a slot is free).
    fn start(self: &Arc<Self>, dl: Arc<Download>) {
        dl.pause.store(false, Ordering::Relaxed);
        dl.cancel.store(false, Ordering::Relaxed);
        {
            let mut total = self.total_weight.lock().unwrap();
            dl.running.store(true, Ordering::Relaxed);
            *total += dl.info.lock().unwrap().priority.weight();
        }
        *dl.bucket.lock().unwrap() = (0.0, Instant::now());
        self.active.fetch_add(1, Ordering::Relaxed);
        dl.set_status("downloading", "");
        {
            let mut st = dl.speed_state.lock().unwrap();
            *st = (dl.downloaded(), Instant::now(), 0.0);
        }
        let mgr = self.clone();
        let dl2 = dl.clone();
        let task = async move {
            mgr.run(dl2.clone()).await;
            {
                let mut total = mgr.total_weight.lock().unwrap();
                dl2.running.store(false, Ordering::Relaxed);
                *total = total.saturating_sub(dl2.info.lock().unwrap().priority.weight());
            }
            mgr.active.fetch_sub(1, Ordering::Relaxed);
            mgr.emit_force(&dl2); // final state, always
            mgr.pump(); // a slot freed: start the next queued download
        };
        match self.runtime.lock().unwrap().clone() {
            Some(handle) => {
                handle.spawn(task);
            }
            None => {
                tokio::spawn(task);
            }
        }
        self.emit_force(&dl);
    }

    /// Probe size / range support / filename / validators.
    /// Range support is always verified with a real 1-byte Range GET:
    /// a server that advertises Accept-Ranges but answers 200 is
    /// treated as no-range from the start (single-connection).
    async fn probe(
        &self,
        url: &str,
        headers: &DownloadHeaders,
    ) -> Result<(u64, bool, String, Option<String>, Option<String>), String> {
        let mut head: Option<(u64, String, Option<String>, Option<String>)> = None;
        if let Ok(resp) = headers.apply(self.client().head(url)).send().await {
            if resp.status().is_success() {
                head = Some((
                    content_length(&resp),
                    filename_from(
                        resp.headers()
                            .get(reqwest::header::CONTENT_DISPOSITION)
                            .and_then(|v| v.to_str().ok()),
                        url,
                    ),
                    header_str(&resp, reqwest::header::ETAG),
                    header_str(&resp, reqwest::header::LAST_MODIFIED),
                ));
            }
        }
        match self.probe_range(url, headers).await {
            Ok((total, range_ok, name, etag, last_modified)) => {
                let (head_total, head_name, head_etag, head_lm) =
                    head.unwrap_or((0, name.clone(), None, None));
                Ok((
                    if total > 0 { total } else { head_total },
                    range_ok,
                    if name.is_empty() || name == "download" {
                        head_name
                    } else {
                        name
                    },
                    etag.or(head_etag),
                    last_modified.or(head_lm),
                ))
            }
            Err(e) => match head {
                // Range probe failed but HEAD worked: single-connection.
                Some((total, name, etag, lm)) if total > 0 => Ok((total, false, name, etag, lm)),
                _ => Err(e),
            },
        }
    }

    async fn probe_range(
        &self,
        url: &str,
        headers: &DownloadHeaders,
    ) -> Result<(u64, bool, String, Option<String>, Option<String>), String> {
        let resp = headers
            .apply(self.client().get(url))
            .header(reqwest::header::RANGE, "bytes=0-0")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let name = filename_from(
            resp.headers()
                .get(reqwest::header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok()),
            url,
        );
        let etag = header_str(&resp, reqwest::header::ETAG);
        let last_modified = header_str(&resp, reqwest::header::LAST_MODIFIED);
        if resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            let total = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit('/').next().and_then(|n| n.trim().parse().ok()))
                .unwrap_or(0);
            Ok((total, true, name, etag, last_modified))
        } else if resp.status().is_success() {
            Ok((content_length(&resp), false, name, etag, last_modified))
        } else {
            Err(format!("HTTP {}", resp.status()))
        }
    }

    pub async fn add(
        self: &Arc<Self>,
        url: &str,
        dest_dir: &Path,
        connections: u32,
        auto_sort: bool,
    ) -> Result<DownloadInfo, String> {
        self.add_with_options(
            url,
            dest_dir,
            AddOptions {
                connections,
                auto_sort,
                ..AddOptions::default()
            },
        )
        .await
    }

    /// Add a download. It starts immediately if a concurrency slot is
    /// free, otherwise it waits with status "queued".
    ///
    /// Duplicate detection: if the same URL is already queued,
    /// downloading, paused, or completed in the same destination folder,
    /// the existing download is returned with `duplicate: true` and
    /// nothing new is started.
    pub async fn add_with_options(
        self: &Arc<Self>,
        url: &str,
        dest_dir: &Path,
        options: AddOptions,
    ) -> Result<DownloadInfo, String> {
        self.remember_runtime();
        let url = url.trim().to_string();
        let lower = url.to_ascii_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            return Err("Only http(s) URLs are supported".into());
        }
        let expected_sha256 = match &options.expected_sha256 {
            Some(raw) if !raw.trim().is_empty() => normalize_checksum(raw)?,
            _ => String::new(),
        };
        let connections = options.connections.clamp(1, 32);
        let headers = options.headers.clone().sanitized();
        let (total, range_ok, probed_name, etag, last_modified) =
            self.probe(&url, &headers).await?;
        let wanted_name = match &options.filename {
            Some(name) if !name.trim().is_empty() => safe_name(name.trim()),
            _ => probed_name,
        };
        let category = category_for(&wanted_name).to_string();
        let dir = if options.auto_sort {
            dest_dir.join(&category)
        } else {
            dest_dir.to_path_buf()
        };
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        // Duplicate check + filename reservation atomically under the
        // downloads lock: two same-name downloads must never share a
        // `.part` file (that silently corrupted both).
        let filename = {
            let downloads = self.downloads.lock().unwrap();
            let duplicate = downloads.values().find(|other| {
                let i = other.info.lock().unwrap();
                i.url == url
                    && same_dir(&i.dest_dir, &dir)
                    && ["queued", "downloading", "paused", "completed"].contains(&i.status.as_str())
            });
            if let Some(existing) = duplicate {
                let mut info = existing.snapshot();
                info.duplicate = true;
                return Ok(info);
            }
            let taken: std::collections::HashSet<String> = downloads
                .values()
                .filter(|other| same_dir(&other.info.lock().unwrap().dest_dir, &dir))
                .map(|other| other.info.lock().unwrap().filename.clone())
                .collect();
            reserve_filename(&dir, &wanted_name, &url, &taken)
        };
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let dl = Arc::new(Download {
            info: Mutex::new(DownloadInfo {
                id: format!("dl{}-{}", created, n),
                url: url.clone(),
                filename,
                category,
                dest_dir: dir.to_string_lossy().into_owned(),
                total,
                downloaded: 0,
                percent: 0.0,
                status: "queued".into(),
                error: String::new(),
                connections,
                speed: 0,
                eta: None,
                created,
                finished_path: String::new(),
                expected_sha256,
                sha256: String::new(),
                duplicate: false,
                priority: options.priority,
                segments: Vec::new(),
                scheduled_at: options.scheduled_at,
                has_headers: !headers.is_empty(),
            }),
            segments: Mutex::new(Vec::new()),
            single_done: AtomicU64::new(0),
            range_ok: AtomicBool::new(range_ok),
            pause: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            running: AtomicBool::new(false),
            last_emit: Mutex::new(None),
            speed_state: Mutex::new((0, Instant::now(), 0.0)),
            bucket: Mutex::new((0.0, Instant::now())),
            etag: Mutex::new(etag),
            last_modified: Mutex::new(last_modified),
            removed: AtomicBool::new(false),
            restart: AtomicBool::new(false),
            range_broken: AtomicBool::new(false),
            headers: Mutex::new(headers),
        });
        {
            let mut downloads = self.downloads.lock().unwrap();
            let id = dl.info.lock().unwrap().id.clone();
            downloads.insert(id, dl.clone());
        }
        let id = dl.info.lock().unwrap().id.clone();
        let scheduled = options
            .scheduled_at
            .map(|t| t > unix_now_secs())
            .unwrap_or(false);
        if scheduled {
            dl.set_status("scheduled", "");
            self.emit_force(&dl);
            self.ensure_scheduler();
        } else {
            dl.info.lock().unwrap().scheduled_at = None;
            self.enqueue(&id);
            self.emit_force(&dl); // "queued" (or pump flips it to downloading)
            self.pump();
        }
        Ok(dl.snapshot())
    }

    fn get(&self, id: &str) -> Result<Arc<Download>, String> {
        self.downloads
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| "download not found".to_string())
    }

    pub fn info(&self, id: &str) -> Option<DownloadInfo> {
        self.downloads.lock().unwrap().get(id).map(|d| d.snapshot())
    }

    pub async fn pause(&self, id: &str) -> Result<DownloadInfo, String> {
        let dl = self.get(id)?;
        let status = dl.info.lock().unwrap().status.clone();
        match status.as_str() {
            "queued" | "scheduled" => {
                self.dequeue(id);
                dl.info.lock().unwrap().scheduled_at = None;
                dl.set_status("paused", "");
            }
            "downloading" => {
                dl.pause.store(true, Ordering::Relaxed);
                for _ in 0..100 {
                    if dl.info.lock().unwrap().status != "downloading" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            _ => {}
        }
        self.emit_force(&dl);
        Ok(dl.snapshot())
    }

    /// Pause every queued or downloading download.
    pub async fn pause_all(self: &Arc<Self>) -> Vec<DownloadInfo> {
        let all: Vec<Arc<Download>> = self.downloads.lock().unwrap().values().cloned().collect();
        for dl in &all {
            let (status, id) = {
                let i = dl.info.lock().unwrap();
                (i.status.clone(), i.id.clone())
            };
            match status.as_str() {
                "queued" => {
                    self.dequeue(&id);
                    dl.set_status("paused", "");
                }
                "downloading" => dl.pause.store(true, Ordering::Relaxed),
                _ => {}
            }
        }
        for _ in 0..100 {
            if all
                .iter()
                .all(|dl| dl.info.lock().unwrap().status != "downloading")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for dl in &all {
            self.emit_force(dl);
        }
        self.list()
    }

    /// Re-queue a paused / error / cancelled download. It starts as
    /// soon as a concurrency slot is free (status may stay "queued").
    pub fn resume(self: &Arc<Self>, id: &str) -> Result<DownloadInfo, String> {
        let dl = self.get(id)?;
        let status = dl.info.lock().unwrap().status.clone();
        if status == "checksum_failed" {
            // Retry means download it again from scratch: drop the
            // failed file and all progress, then re-queue.
            let finished = dl.info.lock().unwrap().finished_path.clone();
            if !finished.is_empty() {
                let _ = std::fs::remove_file(&finished);
            }
            let _ = std::fs::remove_file(dl.part_path());
            let _ = std::fs::remove_file(dl.sidecar_path());
            dl.segments.lock().unwrap().clear();
            dl.single_done.store(0, Ordering::Relaxed);
            {
                let mut i = dl.info.lock().unwrap();
                i.finished_path = String::new();
                i.sha256 = String::new();
            }
        }
        if [
            "paused",
            "error",
            "cancelled",
            "queued",
            "scheduled",
            "checksum_failed",
        ]
        .contains(&status.as_str())
        {
            dl.info.lock().unwrap().scheduled_at = None;
            dl.pause.store(false, Ordering::Relaxed);
            dl.cancel.store(false, Ordering::Relaxed);
            dl.set_status("queued", "");
            self.enqueue(id);
            self.emit_force(&dl);
            self.pump();
        }
        Ok(dl.snapshot())
    }

    /// Re-queue every paused or errored download (oldest first).
    pub fn resume_all(self: &Arc<Self>) -> Vec<DownloadInfo> {
        let mut items: Vec<DownloadInfo> = self
            .list()
            .into_iter()
            .filter(|d| ["paused", "error", "checksum_failed"].contains(&d.status.as_str()))
            .collect();
        items.sort_by_key(|d| d.created);
        for item in &items {
            let _ = self.resume(&item.id);
        }
        self.list()
    }

    pub async fn cancel(&self, id: &str) -> Result<DownloadInfo, String> {
        let dl = self.get(id)?;
        let status = dl.info.lock().unwrap().status.clone();
        if ["completed", "checksum_failed"].contains(&status.as_str()) {
            return Ok(dl.snapshot());
        }
        self.dequeue(id);
        dl.cancel.store(true, Ordering::Relaxed);
        dl.pause.store(true, Ordering::Relaxed);
        for _ in 0..100 {
            if dl.info.lock().unwrap().status != "downloading" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if dl.info.lock().unwrap().status != "completed" {
            dl.set_status("cancelled", "");
        }
        self.emit_force(&dl);
        Ok(dl.snapshot())
    }

    pub fn remove(&self, id: &str, delete_files: bool) {
        self.dequeue(id);
        if let Some(dl) = self.downloads.lock().unwrap().remove(id) {
            // Mark removed first: a winding-down worker must not
            // recreate the sidecar or rename the .part back.
            dl.removed.store(true, Ordering::Relaxed);
            dl.cancel.store(true, Ordering::Relaxed);
            dl.pause.store(true, Ordering::Relaxed);
            if delete_files {
                let _ = std::fs::remove_file(dl.part_path());
                let _ = std::fs::remove_file(dl.sidecar_path());
                let finished = dl.info.lock().unwrap().finished_path.clone();
                if !finished.is_empty() {
                    let _ = std::fs::remove_file(&finished);
                }
            }
        }
        self.persist_list();
    }

    pub fn list(&self) -> Vec<DownloadInfo> {
        let mut items: Vec<DownloadInfo> = self
            .downloads
            .lock()
            .unwrap()
            .values()
            .map(|d| d.snapshot())
            .collect();
        items.sort_by(|a, b| b.created.cmp(&a.created));
        items
    }

    // ---------------- core ----------------

    fn reset_progress(&self, dl: &Download) {
        dl.segments.lock().unwrap().clear();
        dl.single_done.store(0, Ordering::Relaxed);
        let _ = std::fs::remove_file(dl.part_path());
        let _ = std::fs::remove_file(dl.sidecar_path());
    }

    async fn run(self: &Arc<Self>, dl: Arc<Download>) {
        let total = dl.info.lock().unwrap().total;
        let mut result = Err("not started".to_string());
        for _ in 0..4 {
            dl.restart.store(false, Ordering::Relaxed);
            dl.range_broken.store(false, Ordering::Relaxed);
            result = if dl.range_ok.load(Ordering::Relaxed) && total > 0 {
                self.run_segmented(dl.clone()).await
            } else {
                self.run_single(dl.clone()).await
            };
            match &result {
                Err(e) if e == "__restart__" => {
                    // Server file changed under our partial progress:
                    // throw the partial away and start cleanly rather
                    // than delivering a mix of two versions.
                    self.reset_progress(&dl);
                    continue;
                }
                Err(e) if e == "__range_broken__" => {
                    // Server claimed Range support but answers 200:
                    // fall back to a single connection.
                    dl.range_ok.store(false, Ordering::Relaxed);
                    self.reset_progress(&dl);
                    continue;
                }
                _ => break,
            }
        }
        let result = result.map_err(|e| {
            if e.starts_with("__") {
                "server file kept changing during download".to_string()
            } else {
                e
            }
        });
        match result {
            Ok(()) => {
                if dl.cancel.load(Ordering::Relaxed) {
                    dl.set_status("cancelled", "");
                    dl.save_state();
                } else if dl.pause.load(Ordering::Relaxed) && dl.downloaded() < total.max(1) {
                    dl.set_status("paused", "");
                    dl.save_state();
                } else {
                    self.finish(&dl).await;
                }
            }
            Err(e) => {
                if dl.cancel.load(Ordering::Relaxed) {
                    dl.set_status("cancelled", "");
                } else if dl.pause.load(Ordering::Relaxed) {
                    dl.set_status("paused", "");
                } else {
                    dl.set_status("error", &e);
                }
                dl.save_state();
            }
        }
    }

    async fn run_segmented(self: &Arc<Self>, dl: Arc<Download>) -> Result<(), String> {
        let (total, connections, url) = {
            let i = dl.info.lock().unwrap();
            (
                i.total,
                effective_connections(i.connections, i.priority),
                i.url.clone(),
            )
        };
        let resumed = dl.load_state();
        if !resumed || dl.segments.lock().unwrap().is_empty() {
            *dl.segments.lock().unwrap() = split_segments(total, connections);
            let f = std::fs::File::create(dl.part_path()).map_err(|e| e.to_string())?;
            f.set_len(total).map_err(|e| e.to_string())?;
        } else if !dl.part_path().exists() {
            let f = std::fs::File::create(dl.part_path()).map_err(|e| e.to_string())?;
            f.set_len(total).map_err(|e| e.to_string())?;
            for s in dl.segments.lock().unwrap().iter_mut() {
                s.done = 0;
            }
        }
        dl.save_state();

        let file = Arc::new(Mutex::new(
            OpenOptions::new()
                .write(true)
                .open(dl.part_path())
                .map_err(|e| e.to_string())?,
        ));
        let seg_count = dl.segments.lock().unwrap().len();
        let mut handles = Vec::new();
        for idx in 0..seg_count {
            let (mgr, dl2, file2, url2) = (self.clone(), dl.clone(), file.clone(), url.clone());
            handles.push(tokio::spawn(async move {
                mgr.segment_worker(dl2, idx, file2, &url2).await
            }));
        }
        // progress ticker while workers run
        let mut last_save = Instant::now();
        loop {
            if handles.iter().all(|h| h.is_finished()) {
                break;
            }
            tokio::time::sleep(EMIT_INTERVAL).await;
            self.emit(&dl);
            if last_save.elapsed() > Duration::from_secs(2) {
                dl.save_state();
                last_save = Instant::now();
            }
        }
        let mut first_err: Option<String> = None;
        for h in handles {
            match h.await {
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e.to_string());
                    }
                }
                _ => {}
            }
        }
        if dl.restart.load(Ordering::Relaxed) {
            return Err("__restart__".into());
        }
        if dl.range_broken.load(Ordering::Relaxed) {
            return Err("__range_broken__".into());
        }
        dl.save_state();
        let all_done = dl.segments.lock().unwrap().iter().all(|s| s.complete());
        if !all_done && !dl.cancel.load(Ordering::Relaxed) && !dl.pause.load(Ordering::Relaxed) {
            return Err(first_err.unwrap_or_else(|| "download incomplete".into()));
        }
        Ok(())
    }

    async fn segment_worker(
        &self,
        dl: Arc<Download>,
        idx: usize,
        file: Arc<Mutex<std::fs::File>>,
        url: &str,
    ) -> Result<(), String> {
        let mut failures = 0;
        loop {
            let seg = dl.segments.lock().unwrap()[idx];
            if seg.complete()
                || dl.cancel.load(Ordering::Relaxed)
                || dl.pause.load(Ordering::Relaxed)
                || dl.restart.load(Ordering::Relaxed)
                || dl.range_broken.load(Ordering::Relaxed)
            {
                return Ok(());
            }
            let start = seg.start + seg.done;
            let headers = dl.headers.lock().unwrap().clone();
            let mut req = headers.apply(self.client().get(url)).header(
                reqwest::header::RANGE,
                format!("bytes={}-{}", start, seg.end),
            );
            if let Some(validator) = dl.validator() {
                req = req.header(reqwest::header::IF_RANGE, validator);
            }
            // Send with a pause/cancel poll so Pause is prompt even
            // while the server is stalling before responding.
            let mut send_fut = Box::pin(req.send());
            let resp = loop {
                tokio::select! {
                    r = &mut send_fut => break r,
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {
                        if dl.cancel.load(Ordering::Relaxed)
                            || dl.pause.load(Ordering::Relaxed)
                        {
                            return Ok(());
                        }
                    }
                }
            };
            let resp = match resp {
                Ok(r) if r.status() == reqwest::StatusCode::PARTIAL_CONTENT => {
                    if dl.check_validators(&r) && dl.downloaded() > 0 {
                        dl.restart.store(true, Ordering::Relaxed);
                        return Err("__restart__".into());
                    }
                    r
                }
                Ok(r) if r.status().is_success() => {
                    // 200 to a Range request: either the file changed
                    // (If-Range mismatch) or the server never really
                    // supported ranges. Only accept it when this one
                    // segment is the whole file and nothing is done.
                    let total = dl.info.lock().unwrap().total;
                    let whole_file = seg.start == 0 && seg.end + 1 == total;
                    if whole_file && dl.downloaded() == 0 {
                        dl.check_validators(&r);
                        r
                    } else if dl.check_validators(&r) {
                        dl.restart.store(true, Ordering::Relaxed);
                        return Err("__restart__".into());
                    } else {
                        dl.range_broken.store(true, Ordering::Relaxed);
                        return Err("__range_broken__".into());
                    }
                }
                Ok(r) => {
                    failures += 1;
                    if failures > 10 {
                        return Err(format!("HTTP {}", r.status()));
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
                Err(e) => {
                    failures += 1;
                    if failures > 10 {
                        return Err(e.to_string());
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
            };
            let mut stream = resp.bytes_stream();
            let mut stream_err: Option<String> = None;
            let mut last_chunk = Instant::now();
            loop {
                let chunk =
                    match tokio::time::timeout(Duration::from_millis(200), stream.next()).await {
                        Err(_) => {
                            if dl.cancel.load(Ordering::Relaxed)
                                || dl.pause.load(Ordering::Relaxed)
                                || dl.restart.load(Ordering::Relaxed)
                                || dl.range_broken.load(Ordering::Relaxed)
                            {
                                return Ok(());
                            }
                            if last_chunk.elapsed() > self.read_timeout() {
                                stream_err = Some("connection stalled (read timeout)".into());
                                break;
                            }
                            continue;
                        }
                        Ok(None) => break,
                        Ok(Some(c)) => c,
                    };
                last_chunk = Instant::now();
                if dl.cancel.load(Ordering::Relaxed) || dl.pause.load(Ordering::Relaxed) {
                    return Ok(());
                }
                match chunk {
                    Ok(bytes) => {
                        // Bounded slices: rate-limit accounting and
                        // pause/cancel stay responsive even when the
                        // network hands us one huge chunk.
                        let mut offset = 0;
                        while offset < bytes.len() {
                            if dl.cancel.load(Ordering::Relaxed) || dl.pause.load(Ordering::Relaxed)
                            {
                                return Ok(());
                            }
                            let (pos, room) = {
                                let s = dl.segments.lock().unwrap()[idx];
                                (s.start + s.done, (s.size() - s.done) as usize)
                            };
                            if room == 0 {
                                break;
                            }
                            let take = (bytes.len() - offset)
                                .min(room)
                                .min(self.limiter.slice_size(self.share_rate(&dl)));
                            if !self.limiter.acquire(take, &dl, self.share_rate(&dl)).await {
                                return Ok(()); // paused/cancelled mid-wait
                            }
                            {
                                let mut f = file.lock().unwrap();
                                f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
                                f.write_all(&bytes[offset..offset + take])
                                    .map_err(|e| e.to_string())?;
                            }
                            dl.segments.lock().unwrap()[idx].done += take as u64;
                            offset += take;
                        }
                    }
                    Err(e) => {
                        stream_err = Some(e.to_string());
                        break;
                    }
                }
            }
            if dl.segments.lock().unwrap()[idx].complete() {
                return Ok(());
            }
            if let Some(e) = stream_err {
                failures += 1;
                if failures > 10 {
                    return Err(e);
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            // stream ended early: loop retries the remainder
        }
    }

    async fn run_single(self: &Arc<Self>, dl: Arc<Download>) -> Result<(), String> {
        dl.load_state();
        let url = dl.info.lock().unwrap().url.clone();
        let mut done = dl.single_done.load(Ordering::Relaxed);
        if !dl.part_path().exists() {
            done = 0;
            dl.single_done.store(0, Ordering::Relaxed);
        }
        let headers = dl.headers.lock().unwrap().clone();
        let mut req = headers.apply(self.client().get(&url));
        if done > 0 && dl.range_ok.load(Ordering::Relaxed) {
            req = req.header(reqwest::header::RANGE, format!("bytes={done}-"));
            if let Some(validator) = dl.validator() {
                req = req.header(reqwest::header::IF_RANGE, validator);
            }
        }
        let mut send_fut = Box::pin(req.send());
        let resp = loop {
            tokio::select! {
                r = &mut send_fut => break r.map_err(|e| e.to_string())?,
                _ = tokio::time::sleep(Duration::from_millis(200)) => {
                    if dl.cancel.load(Ordering::Relaxed)
                        || dl.pause.load(Ordering::Relaxed)
                    {
                        dl.save_state();
                        return Ok(());
                    }
                }
            }
        };
        if !resp.status().is_success() && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(format!("HTTP {}", resp.status()));
        }
        let changed = dl.check_validators(&resp);
        if changed && done > 0 && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            // 206 body starts mid-file of the NEW version: unusable.
            dl.restart.store(true, Ordering::Relaxed);
            return Err("__restart__".into());
        }
        // A 200 (incl. If-Range mismatch) carries the whole current
        // file: truncate and take it from the start.
        let append = done > 0 && !changed && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        if !append {
            done = 0;
            dl.single_done.store(0, Ordering::Relaxed);
        }
        {
            let mut i = dl.info.lock().unwrap();
            if i.total == 0 {
                i.total = content_length(&resp) + done;
            }
        }
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .append(append)
            .truncate(!append)
            .open(dl.part_path())
            .map_err(|e| e.to_string())?;
        let mut stream = resp.bytes_stream();
        let mut last_emit = Instant::now();
        let mut last_chunk = Instant::now();
        loop {
            let chunk = match tokio::time::timeout(Duration::from_millis(200), stream.next()).await
            {
                Err(_) => {
                    if dl.cancel.load(Ordering::Relaxed) || dl.pause.load(Ordering::Relaxed) {
                        dl.save_state();
                        return Ok(());
                    }
                    if last_chunk.elapsed() > self.read_timeout() {
                        dl.save_state();
                        return Err("connection stalled (read timeout)".into());
                    }
                    continue;
                }
                Ok(None) => break,
                Ok(Some(c)) => c,
            };
            last_chunk = Instant::now();
            if dl.cancel.load(Ordering::Relaxed) || dl.pause.load(Ordering::Relaxed) {
                dl.save_state();
                return Ok(());
            }
            let bytes = chunk.map_err(|e| e.to_string())?;
            let mut offset = 0;
            while offset < bytes.len() {
                if dl.cancel.load(Ordering::Relaxed) || dl.pause.load(Ordering::Relaxed) {
                    dl.save_state();
                    return Ok(());
                }
                let take =
                    (bytes.len() - offset).min(self.limiter.slice_size(self.share_rate(&dl)));
                if !self.limiter.acquire(take, &dl, self.share_rate(&dl)).await {
                    dl.save_state();
                    return Ok(());
                }
                file.write_all(&bytes[offset..offset + take])
                    .map_err(|e| e.to_string())?;
                dl.single_done.fetch_add(take as u64, Ordering::Relaxed);
                offset += take;
            }
            if last_emit.elapsed() >= EMIT_INTERVAL {
                self.emit(&dl);
                last_emit = Instant::now();
            }
        }
        dl.save_state();
        Ok(())
    }

    async fn finish(&self, dl: &Arc<Download>) {
        if dl.removed.load(Ordering::Relaxed) {
            return;
        }
        let (dir, filename, expected) = {
            let i = dl.info.lock().unwrap();
            (
                i.dest_dir.clone(),
                i.filename.clone(),
                i.expected_sha256.clone(),
            )
        };
        let final_path = unique_path(&Path::new(&dir).join(&filename));
        if let Err(e) = std::fs::rename(dl.part_path(), &final_path) {
            dl.set_status("error", &e.to_string());
            return;
        }
        let _ = std::fs::remove_file(dl.sidecar_path());
        {
            let mut i = dl.info.lock().unwrap();
            i.finished_path = final_path.to_string_lossy().into_owned();
            if let Some(name) = final_path.file_name().and_then(|n| n.to_str()) {
                i.filename = name.to_string();
            }
            if i.total == 0 {
                i.total = dl.downloaded();
            }
        }
        if expected.is_empty() {
            dl.set_status("completed", "");
            return;
        }
        // Verify off the async runtime; hashing a big file must not
        // stall other downloads. The file stays in place either way so
        // the user can inspect or delete it.
        let path = final_path.clone();
        let actual = tokio::task::spawn_blocking(move || sha256_file(&path)).await;
        match actual {
            Ok(Ok(actual)) => {
                dl.info.lock().unwrap().sha256 = actual.clone();
                if actual == expected {
                    dl.set_status("completed", "");
                } else {
                    dl.set_status(
                        "checksum_failed",
                        &format!("SHA-256 mismatch: expected {expected}, got {actual}"),
                    );
                }
            }
            Ok(Err(e)) => dl.set_status("error", &format!("checksum check failed: {e}")),
            Err(e) => dl.set_status("error", &format!("checksum check failed: {e}")),
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_cover_total_exactly() {
        for (total, conns) in [
            (1_000_000u64, 8u32),
            (10, 8),
            (256 * 1024, 4),
            (5_000_001, 32),
        ] {
            let segs = split_segments(total, conns);
            assert_eq!(segs.first().unwrap().start, 0);
            assert_eq!(segs.last().unwrap().end, total - 1);
            assert_eq!(segs.iter().map(|s| s.size()).sum::<u64>(), total);
            for w in segs.windows(2) {
                assert_eq!(w[0].end + 1, w[1].start);
            }
        }
        assert!(split_segments(0, 8).is_empty());
    }

    #[test]
    fn sha256_vectors() {
        // FIPS 180-4 examples.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            normalize_checksum(
                "sha256:BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
            )
            .unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(normalize_checksum("not-a-checksum").is_err());
        assert!(normalize_checksum(&"z".repeat(64)).is_err());
    }

    #[test]
    fn priority_weights_shares_and_connections() {
        assert_eq!(Priority::High.weight(), 4);
        assert_eq!(Priority::Normal.weight(), 2);
        assert_eq!(Priority::Low.weight(), 1);
        assert_eq!(Priority::parse("HIGH").unwrap(), Priority::High);
        assert!(Priority::parse("urgent").is_err());
        // 800 B/s split High+Low = 640 / 160 (4:1).
        let total = Priority::High.weight() + Priority::Low.weight();
        assert_eq!(share_bps(800, Priority::High, total), 640.0);
        assert_eq!(share_bps(800, Priority::Low, total), 160.0);
        // High+Normal+Low = 4:2:1 of 700.
        let total = 7;
        assert_eq!(share_bps(700, Priority::High, total), 400.0);
        assert_eq!(share_bps(700, Priority::Normal, total), 200.0);
        assert_eq!(share_bps(700, Priority::Low, total), 100.0);
        // No limit = unlimited for everyone; a lone download gets all.
        assert_eq!(share_bps(0, Priority::Low, 1), 0.0);
        assert_eq!(share_bps(500, Priority::Low, 1), 500.0);
        // Connection scaling.
        assert_eq!(effective_connections(8, Priority::High), 16);
        assert_eq!(effective_connections(24, Priority::High), 32);
        assert_eq!(effective_connections(8, Priority::Normal), 8);
        assert_eq!(effective_connections(8, Priority::Low), 2);
        assert_eq!(effective_connections(2, Priority::Low), 1);
    }

    #[test]
    fn categories() {
        assert_eq!(category_for("movie.MKV"), "Video");
        assert_eq!(category_for("song.flac"), "Music");
        assert_eq!(category_for("book.pdf"), "Documents");
        assert_eq!(category_for("a.zip"), "Archives");
        assert_eq!(category_for("p.png"), "Images");
        assert_eq!(category_for("x.dmg"), "Archives");
        assert_eq!(category_for("noext"), "Other");
    }

    #[test]
    fn filenames() {
        assert_eq!(
            filename_from(
                Some("attachment; filename=\"report final.pdf\""),
                "https://x.com/dl?id=3"
            ),
            "report final.pdf"
        );
        assert_eq!(
            filename_from(
                Some("attachment; filename*=UTF-8''%D9%81%D8%A7%DB%8C%D9%84.zip"),
                "https://x.com/"
            ),
            "فایل.zip"
        );
        assert_eq!(
            filename_from(None, "https://x.com/a/b/My%20Song.mp3?token=1"),
            "My Song.mp3"
        );
        assert_eq!(filename_from(None, "https://x.com/"), "download");
    }

    #[test]
    fn windows_filenames_and_malformed_percent() {
        assert_eq!(safe_name("a:b?c*d<e>f|g\"h.zip"), "a_b_c_d_e_f_g_h.zip");
        assert_eq!(safe_name("CON"), "_CON");
        assert_eq!(safe_name("con.txt"), "_con.txt");
        assert_eq!(safe_name("COM1.log"), "_COM1.log");
        assert_eq!(safe_name("lpt9"), "_lpt9");
        assert_eq!(safe_name("COM10.log"), "COM10.log");
        assert_eq!(safe_name("name...  "), "name");
        assert_eq!(safe_name("..."), "download");
        // Malformed percent escape before a multibyte char: no panic.
        assert_eq!(percent_decode("100%a\u{633}.zip"), "100%a\u{633}.zip");
        assert_eq!(percent_decode("%zz%2"), "%zz%2");
        assert_eq!(
            filename_from(None, "https://x.com/100%a\u{633}.zip"),
            "100%a\u{633}.zip"
        );
    }

    #[test]
    fn smart_paste_extracts_urls() {
        let text = "سلام! اینو ببین https://example.com/file.zip و اینم \
                    (https://cdn.site.ir/a/b.mp4). تکراری: https://example.com/file.zip";
        assert_eq!(
            extract_urls(text),
            vec![
                "https://example.com/file.zip",
                "https://cdn.site.ir/a/b.mp4"
            ]
        );
        assert!(extract_urls("no links here").is_empty());
    }
}
