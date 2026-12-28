use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;
use zzodown_engine::{
    extract_urls as engine_extract_urls, AddOptions, DownloadInfo, DownloadManager, Priority,
};

fn default_connections() -> u32 {
    8
}
fn default_max_concurrent() -> u32 {
    3
}
fn default_theme() -> String {
    "auto".into()
}
fn default_lang() -> String {
    "en".into()
}

/// Persisted settings. Every field has a serde default so a settings
/// file written by an older version still loads.
#[derive(Clone, Serialize, Deserialize)]
struct Settings {
    #[serde(default)]
    download_dir: String,
    #[serde(default = "default_connections")]
    connections: u32,
    #[serde(default)]
    auto_sort: bool,
    #[serde(default)]
    clipboard_watch: bool,
    #[serde(default = "default_theme")]
    theme: String, // auto | light | dark
    #[serde(default = "default_lang")]
    lang: String, // en | fa
    /// Max simultaneous downloads (1–10); the rest wait as "queued".
    #[serde(default = "default_max_concurrent")]
    max_concurrent: u32,
    /// Global speed limit in bytes/sec; 0 = unlimited.
    #[serde(default)]
    speed_limit_bps: u64,
}

struct AppState {
    manager: Arc<DownloadManager>,
    settings: Mutex<Settings>,
    settings_path: PathBuf,
}

impl AppState {
    fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }
    fn save_settings(&self) {
        if let Some(parent) = self.settings_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(&self.settings()) {
            let _ = std::fs::write(&self.settings_path, text);
        }
    }
    fn apply_limits(&self, settings: &Settings) {
        self.manager.set_max_concurrent(settings.max_concurrent);
        self.manager.set_speed_limit_bps(settings.speed_limit_bps);
    }
}

#[derive(Serialize)]
struct AddResult {
    added: Vec<DownloadInfo>,
    errors: Vec<AddError>,
}

#[derive(Serialize)]
struct AddError {
    url: String,
    error: String,
}

/// Add one download (`url`) or several (`urls`). Optional per-download
/// `connections`, `filename` rename, and SHA-256 `checksum`
/// (or `expectedSha256`); the rename/checksum are meant for a single
/// URL and are applied to every URL if several are passed.
/// A duplicate (same URL + folder already queued/downloading/paused/
/// completed) comes back in `added` with `duplicate: true` and the
/// existing download's id — nothing new is started.
#[tauri::command]
async fn add_download(
    state: State<'_, AppState>,
    url: Option<String>,
    urls: Option<Vec<String>>,
    connections: Option<u32>,
    filename: Option<String>,
    checksum: Option<String>,
    expected_sha256: Option<String>,
    dest_dir: Option<String>,
) -> Result<AddResult, String> {
    let s = state.settings();
    let mut all_urls: Vec<String> = Vec::new();
    if let Some(url) = url {
        all_urls.push(url);
    }
    if let Some(urls) = urls {
        all_urls.extend(urls);
    }
    if all_urls.is_empty() {
        return Err("no URL provided".into());
    }
    let dir = PathBuf::from(dest_dir.unwrap_or(s.download_dir));
    let options = AddOptions {
        connections: connections.unwrap_or(s.connections),
        auto_sort: s.auto_sort,
        expected_sha256: checksum.or(expected_sha256),
        filename,
        priority: Default::default(),
    };
    let mut added = Vec::new();
    let mut errors = Vec::new();
    for url in all_urls {
        match state
            .manager
            .add_with_options(&url, &dir, options.clone())
            .await
        {
            Ok(info) => added.push(info),
            Err(error) => errors.push(AddError { url, error }),
        }
    }
    Ok(AddResult { added, errors })
}

#[tauri::command]
fn list_downloads(state: State<'_, AppState>) -> Vec<DownloadInfo> {
    state.manager.list()
}

#[tauri::command]
async fn pause_download(state: State<'_, AppState>, id: String) -> Result<DownloadInfo, String> {
    state.manager.pause(&id).await
}

#[tauri::command]
fn resume_download(state: State<'_, AppState>, id: String) -> Result<DownloadInfo, String> {
    state.manager.resume(&id)
}

#[tauri::command]
async fn cancel_download(state: State<'_, AppState>, id: String) -> Result<DownloadInfo, String> {
    state.manager.cancel(&id).await
}

#[tauri::command]
fn remove_download(state: State<'_, AppState>, id: String, delete_files: Option<bool>) {
    state.manager.remove(&id, delete_files.unwrap_or(false));
}

/// Pause every queued/downloading download; returns the full list.
#[tauri::command]
async fn pause_all(state: State<'_, AppState>) -> Result<Vec<DownloadInfo>, String> {
    Ok(state.manager.pause_all().await)
}

/// Re-queue every paused/errored download; returns the full list.
#[tauri::command]
fn resume_all(state: State<'_, AppState>) -> Vec<DownloadInfo> {
    state.manager.resume_all()
}

/// Set a download's priority: "high" | "normal" | "low".
/// High gets a 4x bandwidth share vs Low (2x vs Normal) when a
/// global speed limit is set, more connections otherwise, and
/// jumps ahead in the queue.
#[tauri::command]
fn set_priority(
    state: State<'_, AppState>,
    id: String,
    priority: String,
) -> Result<DownloadInfo, String> {
    state.manager.set_priority(&id, Priority::parse(&priority)?)
}

#[tauri::command]
fn extract_urls(text: String) -> Vec<String> {
    engine_extract_urls(&text)
}

#[tauri::command]
fn get_settings(state: State<'_, AppState>) -> Settings {
    state.settings()
}

#[tauri::command]
fn set_settings(state: State<'_, AppState>, settings: Settings) -> Settings {
    let mut s = settings;
    s.connections = s.connections.clamp(1, 32);
    s.max_concurrent = s.max_concurrent.clamp(1, 10);
    *state.settings.lock().unwrap() = s.clone();
    state.save_settings();
    state.apply_limits(&s);
    state.settings()
}

/// Resolve the on-disk path for open/reveal: an explicit `path`, else
/// the finished file of download `id`, else (reveal only) its folder.
/// An explicit path is only honored inside a known download folder
/// (the configured download dir or a download's dest dir) — the
/// frontend must not be able to open arbitrary paths.
fn path_allowed(state: &State<'_, AppState>, path: &str) -> bool {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let target = canon(Path::new(path));
    let mut roots = vec![state.settings().download_dir];
    roots.extend(state.manager.list().into_iter().map(|d| d.dest_dir));
    roots
        .iter()
        .any(|root| target.starts_with(canon(Path::new(root))))
}

fn resolve_path(
    state: &State<'_, AppState>,
    id: Option<String>,
    path: Option<String>,
    allow_folder: bool,
) -> Result<String, String> {
    if let Some(path) = path.filter(|p| !p.is_empty()) {
        if path_allowed(state, &path) {
            return Ok(path);
        }
        return Err("path is outside the download folders".into());
    }
    let id = id.ok_or_else(|| "id or path is required".to_string())?;
    let info = state
        .manager
        .info(&id)
        .ok_or_else(|| "download not found".to_string())?;
    if !info.finished_path.is_empty() {
        return Ok(info.finished_path);
    }
    if allow_folder {
        let part = Path::new(&info.dest_dir).join(format!("{}.part", info.filename));
        if part.exists() {
            return Ok(part.to_string_lossy().into_owned());
        }
        return Ok(info.dest_dir);
    }
    Err("download has not finished yet".into())
}

/// Open a finished download (by `id`, or an explicit `path`) with the
/// system's default app.
#[tauri::command]
fn open_file(
    app: AppHandle,
    state: State<'_, AppState>,
    id: Option<String>,
    path: Option<String>,
) -> Result<(), String> {
    let path = resolve_path(&state, id, path, false)?;
    app.opener()
        .open_path(path, None::<&str>)
        .map_err(|e| e.to_string())
}

/// Reveal a download (by `id`, or an explicit `path`) in the file manager.
#[tauri::command]
fn reveal_download(
    app: AppHandle,
    state: State<'_, AppState>,
    id: Option<String>,
    path: Option<String>,
) -> Result<(), String> {
    let path = resolve_path(&state, id, path, true)?;
    app.opener()
        .reveal_item_in_dir(path)
        .map_err(|e| e.to_string())
}

/// Copy a download's link (by `id`) or an explicit `url`/`text`.
#[tauri::command]
fn copy_link(
    app: AppHandle,
    state: State<'_, AppState>,
    id: Option<String>,
    url: Option<String>,
    text: Option<String>,
) -> Result<(), String> {
    let text = match url.or(text).filter(|t| !t.is_empty()) {
        Some(text) => text,
        None => {
            let id = id.ok_or_else(|| "id or url is required".to_string())?;
            state
                .manager
                .info(&id)
                .ok_or_else(|| "download not found".to_string())?
                .url
        }
    };
    app.clipboard().write_text(text).map_err(|e| e.to_string())
}

fn load_settings(app: &AppHandle) -> (Settings, PathBuf) {
    let config_dir = app
        .path()
        .app_config_dir()
        .unwrap_or_else(|_| PathBuf::from("."));
    let settings_path = config_dir.join("settings.json");
    let default_dir = app
        .path()
        .download_dir()
        .map(|d| d.join("zzodown"))
        .unwrap_or_else(|_| PathBuf::from("zzodown-downloads"));
    let mut settings = Settings {
        download_dir: default_dir.to_string_lossy().into_owned(),
        connections: default_connections(),
        auto_sort: false,
        clipboard_watch: false,
        theme: default_theme(),
        lang: default_lang(),
        max_concurrent: default_max_concurrent(),
        speed_limit_bps: 0,
    };
    if let Ok(text) = std::fs::read_to_string(&settings_path) {
        if let Ok(saved) = serde_json::from_str::<Settings>(&text) {
            settings = saved;
            if settings.download_dir.is_empty() {
                settings.download_dir = default_dir.to_string_lossy().into_owned();
            }
        }
    }
    settings.connections = settings.connections.clamp(1, 32);
    settings.max_concurrent = settings.max_concurrent.clamp(1, 10);
    (settings, settings_path)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            let handle = app.handle().clone();
            let (settings, settings_path) = load_settings(&handle);
            let manager = Arc::new(DownloadManager::new());
            // Persist + restore the download list across restarts.
            let data_dir = handle
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| PathBuf::from("."));
            manager.set_persistence_path(data_dir.join("downloads.json"));
            manager.restore_list();
            manager.set_max_concurrent(settings.max_concurrent);
            manager.set_speed_limit_bps(settings.speed_limit_bps);
            // Forward progress to the frontend and fire a system
            // notification once per finished download. Notification
            // failures (no permission, no daemon) are ignored.
            let emit_handle = handle.clone();
            let notified: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
            let permission_asked = Arc::new(Mutex::new(false));
            manager.set_progress_callback(Arc::new(move |info: DownloadInfo| {
                if info.status == "completed" || info.status == "checksum_failed" {
                    let first_time = notified.lock().unwrap().insert(info.id.clone());
                    if first_time {
                        let mut asked = permission_asked.lock().unwrap();
                        if !*asked {
                            *asked = true;
                            let _ = emit_handle.notification().request_permission();
                        }
                        drop(asked);
                        let (title, body) = if info.status == "completed" {
                            ("Download complete", info.filename.clone())
                        } else {
                            ("Checksum failed", info.filename.clone())
                        };
                        let _ = emit_handle
                            .notification()
                            .builder()
                            .title(title)
                            .body(body)
                            .show();
                    }
                }
                let _ = emit_handle.emit("download-updated", info);
            }));
            app.manage(AppState {
                manager,
                settings: Mutex::new(settings),
                settings_path,
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            add_download,
            list_downloads,
            pause_download,
            resume_download,
            cancel_download,
            remove_download,
            pause_all,
            resume_all,
            extract_urls,
            get_settings,
            set_settings,
            open_file,
            reveal_download,
            copy_link,
            set_priority
        ])
        .run(tauri::generate_context!())
        .expect("error while running zzodown");
}
