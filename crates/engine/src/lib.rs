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

const USER_AGENT: &str = "zzodown/1.0";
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
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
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
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || (c as u32) < 0x20 {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        "download".to_string()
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
}

impl Default for AddOptions {
    fn default() -> Self {
        Self {
            connections: 8,
            auto_sort: false,
            expected_sha256: None,
            filename: None,
            priority: Priority::Normal,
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
    fn save_state(&self) {
        let data = {
            let info = self.info.lock().unwrap();
            serde_json::json!({
                "url": info.url, "filename": info.filename, "total": info.total,
                "expected_sha256": info.expected_sha256,
                "priority": info.priority.as_str(),
                "segments": *self.segments.lock().unwrap(),
                "single_done": self.single_done.load(Ordering::Relaxed),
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
        if let Some(expected) = v["expected_sha256"].as_str() {
            let mut i = self.info.lock().unwrap();
            if i.expected_sha256.is_empty() {
                i.expected_sha256 = expected.to_string();
            }
        }
        true
    }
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
    /// (connection pooling is reused across downloads).
    client: reqwest::Client,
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
}

impl Default for DownloadManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadManager {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(20))
            // Bounded idle pool: enough to reuse connections across
            // segments/downloads without holding sockets forever.
            .pool_max_idle_per_host(32)
            .pool_idle_timeout(Duration::from_secs(30))
            .build()
            .expect("reqwest client");
        Self {
            client,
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
        }
    }

    pub fn set_progress_callback(&self, cb: ProgressCallback) {
        *self.on_progress.lock().unwrap() = Some(cb);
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
        *dl.last_emit.lock().unwrap() = Some(Instant::now());
        let cb = self.on_progress.lock().unwrap().clone();
        if let Some(cb) = cb {
            cb(dl.snapshot());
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

    async fn probe(&self, url: &str) -> Result<(u64, bool, String), String> {
        if let Ok(resp) = self.client.head(url).send().await {
            if resp.status().is_success() {
                let total = content_length(&resp);
                let range_ok = resp
                    .headers()
                    .get(reqwest::header::ACCEPT_RANGES)
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.to_ascii_lowercase().contains("bytes"))
                    .unwrap_or(false);
                let name = filename_from(
                    resp.headers()
                        .get(reqwest::header::CONTENT_DISPOSITION)
                        .and_then(|v| v.to_str().ok()),
                    url,
                );
                if total > 0 && range_ok {
                    return Ok((total, true, name));
                }
                if total > 0 {
                    // HEAD may omit Accept-Ranges; verify with one byte.
                    if let Ok((t2, ok2, _)) = self.probe_range(url).await {
                        return Ok((if t2 > 0 { t2 } else { total }, ok2, name));
                    }
                    return Ok((total, false, name));
                }
                return Ok((total, range_ok, name));
            }
        }
        self.probe_range(url).await
    }

    async fn probe_range(&self, url: &str) -> Result<(u64, bool, String), String> {
        let resp = self
            .client
            .get(url)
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
        if resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            let total = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit('/').next().and_then(|n| n.trim().parse().ok()))
                .unwrap_or(0);
            Ok((total, true, name))
        } else if resp.status().is_success() {
            Ok((content_length(&resp), false, name))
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
        let (total, range_ok, probed_name) = self.probe(&url).await?;
        let filename = match &options.filename {
            Some(name) if !name.trim().is_empty() => safe_name(name.trim()),
            _ => probed_name,
        };
        let category = category_for(&filename).to_string();
        let dir = if options.auto_sort {
            dest_dir.join(&category)
        } else {
            dest_dir.to_path_buf()
        };
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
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
        });
        // Duplicate check + insert atomically, so two simultaneous adds
        // of the same URL + folder cannot both slip through.
        {
            let mut downloads = self.downloads.lock().unwrap();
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
            let id = dl.info.lock().unwrap().id.clone();
            downloads.insert(id, dl.clone());
        }
        let id = dl.info.lock().unwrap().id.clone();
        self.enqueue(&id);
        self.emit_force(&dl); // "queued" (or pump flips it to downloading)
        self.pump();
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
            "queued" => {
                self.dequeue(id);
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
        if ["paused", "error", "cancelled", "queued"].contains(&status.as_str()) {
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
            .filter(|d| ["paused", "error"].contains(&d.status.as_str()))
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
            dl.cancel.store(true, Ordering::Relaxed);
            dl.pause.store(true, Ordering::Relaxed);
            if delete_files {
                let _ = std::fs::remove_file(dl.part_path());
                let _ = std::fs::remove_file(dl.sidecar_path());
            }
        }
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

    async fn run(self: &Arc<Self>, dl: Arc<Download>) {
        let total = dl.info.lock().unwrap().total;
        let result = if dl.range_ok.load(Ordering::Relaxed) && total > 0 {
            self.run_segmented(dl.clone()).await
        } else {
            self.run_single(dl.clone()).await
        };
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
            {
                return Ok(());
            }
            let start = seg.start + seg.done;
            let resp = self
                .client
                .get(url)
                .header(
                    reqwest::header::RANGE,
                    format!("bytes={}-{}", start, seg.end),
                )
                .send()
                .await;
            let resp = match resp {
                Ok(r) if r.status() == reqwest::StatusCode::PARTIAL_CONTENT => r,
                Ok(r) if r.status().is_success() && start == 0 => r,
                Ok(r) => {
                    failures += 1;
                    if failures > 20 {
                        return Err(format!("HTTP {}", r.status()));
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
                Err(e) => {
                    failures += 1;
                    if failures > 20 {
                        return Err(e.to_string());
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
            };
            let mut stream = resp.bytes_stream();
            let mut stream_err: Option<String> = None;
            while let Some(chunk) = stream.next().await {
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
                if failures > 20 {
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
        let mut req = self.client.get(&url);
        if done > 0 && dl.range_ok.load(Ordering::Relaxed) {
            req = req.header(reqwest::header::RANGE, format!("bytes={done}-"));
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(format!("HTTP {}", resp.status()));
        }
        let append = done > 0 && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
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
        while let Some(chunk) = stream.next().await {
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
