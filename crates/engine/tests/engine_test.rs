//! Integration tests against a local HTTP server (range + no-range + slow).
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use zzodown_engine::{sha256_hex, AddOptions, DownloadManager, Priority};

fn payload(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8).collect()
}

/// mode: "range" | "norange" | "slow" (range, throttled chunks)
async fn serve(data: Vec<u8>, mode: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let data = data.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 65536 {
                                break;
                            }
                        }
                    }
                }
                let req = String::from_utf8_lossy(&buf).to_string();
                let is_head = req.starts_with("HEAD");
                let filename = req
                    .split_whitespace()
                    .nth(1)
                    .and_then(|path| path.rsplit('/').next())
                    .filter(|name| !name.is_empty())
                    .unwrap_or("testfile.bin")
                    .to_string();
                let range = req.lines().find_map(|l| {
                    let l = l.to_ascii_lowercase();
                    l.strip_prefix("range: bytes=")
                        .map(|s| s.trim().to_string())
                });
                if mode != "norange" {
                    if let Some(r) = range {
                        let mut it = r.split('-');
                        let start: usize = it.next().unwrap_or("0").parse().unwrap_or(0);
                        let end: usize = it
                            .next()
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(data.len() - 1)
                            .min(data.len() - 1);
                        let body = &data[start..=end];
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\n\
                             Content-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\n\
                             Content-Disposition: attachment; filename=\"{filename}\"\r\n\
                             Connection: close\r\n\r\n",
                            body.len(),
                            start,
                            end,
                            data.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        if !is_head {
                            if mode == "slow" {
                                for chunk in body.chunks(16 * 1024) {
                                    if sock.write_all(chunk).await.is_err() {
                                        return;
                                    }
                                    tokio::time::sleep(Duration::from_millis(60)).await;
                                }
                            } else {
                                let _ = sock.write_all(body).await;
                            }
                        }
                        return;
                    }
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{}Content-Disposition: attachment; filename=\"{filename}\"\r\n\
                     Connection: close\r\n\r\n",
                    data.len(),
                    if mode == "norange" { "" } else { "Accept-Ranges: bytes\r\n" }
                );
                let _ = sock.write_all(head.as_bytes()).await;
                if !is_head {
                    let _ = sock.write_all(&data).await;
                }
            });
        }
    });
    format!("http://{addr}/testfile.bin")
}

async fn wait_status(mgr: &Arc<DownloadManager>, id: &str, want: &[&str]) -> String {
    for _ in 0..400 {
        let info = mgr.list().into_iter().find(|d| d.id == id).unwrap();
        if want.contains(&info.status.as_str()) {
            return info.status;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timeout waiting for {want:?}");
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("zzodown-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[tokio::test]
async fn segmented_download_is_correct() {
    let data = payload(3_000_000);
    let url = serve(data.clone(), "range").await;
    let dir = tmpdir("seg");
    let mgr = Arc::new(DownloadManager::new());
    let info = mgr.add(&url, &dir, 8, false).await.unwrap();
    assert_eq!(info.filename, "testfile.bin");
    assert_eq!(
        wait_status(&mgr, &info.id, &["completed", "error"]).await,
        "completed"
    );
    let got = std::fs::read(dir.join("testfile.bin")).unwrap();
    assert_eq!(got, data);
}

#[tokio::test]
async fn single_connection_fallback() {
    let data = payload(500_000);
    let url = serve(data.clone(), "norange").await;
    let dir = tmpdir("single");
    let mgr = Arc::new(DownloadManager::new());
    let info = mgr.add(&url, &dir, 8, false).await.unwrap();
    assert_eq!(
        wait_status(&mgr, &info.id, &["completed", "error"]).await,
        "completed"
    );
    assert_eq!(std::fs::read(dir.join("testfile.bin")).unwrap(), data);
}

#[tokio::test]
async fn pause_then_resume_completes() {
    let data = payload(4_000_000);
    let url = serve(data.clone(), "slow").await;
    let dir = tmpdir("pause");
    let mgr = Arc::new(DownloadManager::new());
    let info = mgr.add(&url, &dir, 4, false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    let paused = mgr.pause(&info.id).await.unwrap();
    assert_eq!(paused.status, "paused");
    assert!(paused.downloaded > 0 && paused.downloaded < paused.total);
    assert!(dir.join("testfile.bin.part").exists());
    assert!(dir.join("testfile.bin.part.zzodown.json").exists());
    mgr.resume(&info.id).unwrap();
    assert_eq!(
        wait_status(&mgr, &info.id, &["completed", "error"]).await,
        "completed"
    );
    assert_eq!(std::fs::read(dir.join("testfile.bin")).unwrap(), data);
    assert!(!dir.join("testfile.bin.part.zzodown.json").exists());
}

#[tokio::test]
async fn queue_limits_concurrency() {
    // Slow server: 512 KiB at 16 KiB/60ms per connection ≈ 2 s each.
    let data = payload(512 * 1024);
    let base = serve(data.clone(), "slow").await;
    let dir = tmpdir("queue");
    let mgr = Arc::new(DownloadManager::new());
    mgr.set_max_concurrent(1);
    assert_eq!(mgr.max_concurrent(), 1);
    let a = mgr
        .add(&base.replace("testfile.bin", "a.bin"), &dir, 1, false)
        .await
        .unwrap();
    let b = mgr
        .add(&base.replace("testfile.bin", "b.bin"), &dir, 1, false)
        .await
        .unwrap();
    // Only one slot: a runs, b waits as queued.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let list = mgr.list();
    let status = |id: &str| list.iter().find(|d| d.id == id).unwrap().status.clone();
    assert_eq!(status(&a.id), "downloading");
    assert_eq!(status(&b.id), "queued");
    // b auto-starts when a finishes; both complete correctly.
    assert_eq!(
        wait_status(&mgr, &a.id, &["completed", "error"]).await,
        "completed"
    );
    assert_eq!(
        wait_status(&mgr, &b.id, &["completed", "error"]).await,
        "completed"
    );
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), data);
    assert_eq!(std::fs::read(dir.join("b.bin")).unwrap(), data);
}

#[tokio::test]
async fn global_speed_limit_is_respected() {
    let data = payload(512 * 1024);
    let url = serve(data.clone(), "range").await;
    let dir = tmpdir("speed");
    let mgr = Arc::new(DownloadManager::new());
    mgr.set_speed_limit_bps(256 * 1024); // 256 KiB/s
    assert_eq!(mgr.speed_limit_bps(), 256 * 1024);
    let started = std::time::Instant::now();
    let info = mgr.add(&url, &dir, 1, false).await.unwrap();
    assert_eq!(
        wait_status(&mgr, &info.id, &["completed", "error"]).await,
        "completed"
    );
    let elapsed = started.elapsed();
    // 512 KiB at 256 KiB/s ≈ 2 s (minus a small burst allowance);
    // unlimited this is well under 200 ms on loopback.
    assert!(
        elapsed >= Duration::from_millis(1200),
        "too fast for the limit: {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(8), "too slow: {elapsed:?}");
    assert_eq!(std::fs::read(dir.join("testfile.bin")).unwrap(), data);
}

#[tokio::test]
async fn checksum_ok_and_mismatch() {
    let data = payload(300_000);
    let base = serve(data.clone(), "range").await;
    let dir = tmpdir("checksum");
    let mgr = Arc::new(DownloadManager::new());
    let good = sha256_hex(&data);
    let info = mgr
        .add_with_options(
            &base.replace("testfile.bin", "good.bin"),
            &dir,
            AddOptions {
                connections: 4,
                expected_sha256: Some(format!("sha256:{good}")),
                ..AddOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        wait_status(&mgr, &info.id, &["completed", "checksum_failed", "error"]).await,
        "completed"
    );
    let done = mgr.info(&info.id).unwrap();
    assert_eq!(done.sha256, good);
    assert_eq!(done.expected_sha256, good);

    let bad = mgr
        .add_with_options(
            &base.replace("testfile.bin", "bad.bin"),
            &dir,
            AddOptions {
                connections: 4,
                expected_sha256: Some("0".repeat(64)),
                ..AddOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        wait_status(&mgr, &bad.id, &["completed", "checksum_failed", "error"]).await,
        "checksum_failed"
    );
    let failed = mgr.info(&bad.id).unwrap();
    assert_eq!(failed.sha256, good);
    assert!(
        failed.error.contains("SHA-256 mismatch"),
        "{}",
        failed.error
    );
    // File is kept for inspection.
    assert!(dir.join("bad.bin").exists());

    // Malformed checksum is rejected up front.
    assert!(mgr
        .add_with_options(
            &base.replace("testfile.bin", "x.bin"),
            &dir,
            AddOptions {
                expected_sha256: Some("nope".into()),
                ..AddOptions::default()
            },
        )
        .await
        .is_err());
}

#[tokio::test]
async fn duplicate_url_and_folder_returns_existing() {
    let data = payload(512 * 1024);
    let url = serve(data, "slow").await;
    let dir = tmpdir("dup");
    let mgr = Arc::new(DownloadManager::new());
    let first = mgr.add(&url, &dir, 1, false).await.unwrap();
    assert!(!first.duplicate);
    let again = mgr.add(&url, &dir, 1, false).await.unwrap();
    assert!(again.duplicate);
    assert_eq!(again.id, first.id);
    assert_eq!(mgr.list().len(), 1);
    // Same URL, different folder: a real second download.
    let other_dir = tmpdir("dup2");
    let second = mgr.add(&url, &other_dir, 1, false).await.unwrap();
    assert!(!second.duplicate);
    assert_ne!(second.id, first.id);
    mgr.cancel(&first.id).await.unwrap();
    mgr.cancel(&second.id).await.unwrap();
}

#[tokio::test]
async fn pause_all_and_resume_all() {
    let data = payload(512 * 1024);
    let base = serve(data.clone(), "slow").await;
    let dir = tmpdir("pauseall");
    let mgr = Arc::new(DownloadManager::new());
    let a = mgr
        .add(&base.replace("testfile.bin", "a.bin"), &dir, 1, false)
        .await
        .unwrap();
    let b = mgr
        .add(&base.replace("testfile.bin", "b.bin"), &dir, 1, false)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let paused = mgr.pause_all().await;
    assert!(paused.iter().all(|d| d.status == "paused"), "{paused:?}");
    mgr.resume_all();
    assert_eq!(
        wait_status(&mgr, &a.id, &["completed", "error"]).await,
        "completed"
    );
    assert_eq!(
        wait_status(&mgr, &b.id, &["completed", "error"]).await,
        "completed"
    );
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), data);
    assert_eq!(std::fs::read(dir.join("b.bin")).unwrap(), data);
}

#[tokio::test]
async fn progress_callbacks_are_throttled() {
    let data = payload(512 * 1024);
    let url = serve(data, "range").await;
    let dir = tmpdir("throttle");
    let mgr = Arc::new(DownloadManager::new());
    mgr.set_speed_limit_bps(256 * 1024); // ~2 s download
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = count.clone();
    mgr.set_progress_callback(Arc::new(move |_info| {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }));
    let info = mgr.add(&url, &dir, 4, false).await.unwrap();
    assert_eq!(
        wait_status(&mgr, &info.id, &["completed", "error"]).await,
        "completed"
    );
    // ~2 s at <=4/sec + queued/downloading/final transitions.
    let n = count.load(std::sync::atomic::Ordering::Relaxed);
    assert!(n >= 3, "expected progress callbacks, got {n}");
    assert!(n <= 14, "callbacks not throttled: {n} in ~2s");
}

#[tokio::test]
async fn high_priority_gets_more_bandwidth() {
    // 8 MiB each, global limit 512 KiB/s: weights 4:1, so after the
    // pair has moved ~1 MiB together, High should hold roughly 4x
    // the bytes of Low (assert > 2x to stay timing-robust).
    let data = payload(8 * 1024 * 1024);
    let base = serve(data, "range").await;
    let dir = tmpdir("priority");
    let mgr = Arc::new(DownloadManager::new());
    mgr.set_speed_limit_bps(512 * 1024);
    let opts = |priority| AddOptions {
        connections: 4,
        priority,
        ..AddOptions::default()
    };
    let high = mgr
        .add_with_options(
            &base.replace("testfile.bin", "high.bin"),
            &dir,
            opts(Priority::High),
        )
        .await
        .unwrap();
    let low = mgr
        .add_with_options(
            &base.replace("testfile.bin", "low.bin"),
            &dir,
            opts(Priority::Low),
        )
        .await
        .unwrap();
    assert_eq!(high.priority, Priority::High);
    assert_eq!(low.priority, Priority::Low);
    // set_priority round-trips through the manager.
    let bumped = mgr.set_priority(&low.id, Priority::Normal).unwrap();
    assert_eq!(bumped.priority, Priority::Normal);
    mgr.set_priority(&low.id, Priority::Low).unwrap();
    assert!(mgr.set_priority("nope", Priority::High).is_err());

    let mut high_done = 0;
    let mut low_done = 0;
    for _ in 0..200 {
        let list = mgr.list();
        high_done = list.iter().find(|d| d.id == high.id).unwrap().downloaded;
        low_done = list.iter().find(|d| d.id == low.id).unwrap().downloaded;
        if high_done + low_done >= 1024 * 1024 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        high_done + low_done >= 1024 * 1024,
        "too slow: high={high_done} low={low_done}"
    );
    assert!(
        high_done > low_done * 2,
        "high should get ~4x low: high={high_done} low={low_done}"
    );
    mgr.pause_all().await;
}

#[tokio::test]
async fn high_priority_jumps_the_queue() {
    // One slot, a slow first download, then Low queued before High:
    // when the slot frees, High must start before Low.
    let data = payload(512 * 1024);
    let base = serve(data, "slow").await;
    let dir = tmpdir("prioqueue");
    let mgr = Arc::new(DownloadManager::new());
    mgr.set_max_concurrent(1);
    let opts = |priority| AddOptions {
        connections: 1,
        priority,
        ..AddOptions::default()
    };
    let first = mgr
        .add_with_options(
            &base.replace("testfile.bin", "first.bin"),
            &dir,
            opts(Priority::Normal),
        )
        .await
        .unwrap();
    let low = mgr
        .add_with_options(
            &base.replace("testfile.bin", "low.bin"),
            &dir,
            opts(Priority::Low),
        )
        .await
        .unwrap();
    let high = mgr
        .add_with_options(
            &base.replace("testfile.bin", "high.bin"),
            &dir,
            opts(Priority::High),
        )
        .await
        .unwrap();
    assert_eq!(
        wait_status(&mgr, &first.id, &["completed", "error"]).await,
        "completed"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let list = mgr.list();
    let status = |id: &str| list.iter().find(|d| d.id == id).unwrap().status.clone();
    assert_eq!(status(&high.id), "downloading");
    assert_eq!(status(&low.id), "queued");
    mgr.pause_all().await;
}

// ---------------------------------------------------------------------------
// Regression tests from the 2026-12-28 audit
// ---------------------------------------------------------------------------

type SharedFile = Arc<std::sync::Mutex<(Vec<u8>, String)>>;

/// Server with mutable content+ETag, optional lying Range support,
/// optional stall-after-headers, optional slow chunks. Honors If-Range.
async fn serve_dynamic(file: SharedFile, lie_range: bool, stall: bool, slow: bool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let file = file.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 65536 {
                                break;
                            }
                        }
                    }
                }
                let req = String::from_utf8_lossy(&buf).to_string();
                let is_head = req.starts_with("HEAD");
                let filename = req
                    .split_whitespace()
                    .nth(1)
                    .and_then(|path| path.rsplit('/').next())
                    .filter(|name| !name.is_empty())
                    .unwrap_or("f.bin")
                    .to_string();
                let header = |name: &str| {
                    req.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case(name)
                            .then(|| v.trim().to_string())
                    })
                };
                let range =
                    header("range").and_then(|r| r.strip_prefix("bytes=").map(|s| s.to_string()));
                let if_range = header("if-range");
                let (data, etag) = file.lock().unwrap().clone();
                async fn send_body(
                    mut sock: tokio::net::TcpStream,
                    body: Vec<u8>,
                    stall: bool,
                    slow: bool,
                ) {
                    if stall && body.len() > 1 {
                        // Headers + a taste, then silence.
                        let _ = sock.write_all(&body[..16 * 1024.min(body.len())]).await;
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        return;
                    }
                    if slow {
                        for chunk in body.chunks(16 * 1024) {
                            if sock.write_all(chunk).await.is_err() {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(40)).await;
                        }
                    } else {
                        let _ = sock.write_all(&body).await;
                    }
                }
                if !lie_range {
                    if let Some(r) = range {
                        let validator_ok = if_range.as_deref().map(|v| v == etag).unwrap_or(true);
                        if validator_ok {
                            let mut it = r.split('-');
                            let start: usize = it.next().unwrap_or("0").parse().unwrap_or(0);
                            let end: usize = it
                                .next()
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(data.len() - 1)
                                .min(data.len() - 1);
                            let body = data[start..=end].to_vec();
                            let head = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\n\
                                 Content-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\n\
                                 ETag: {etag}\r\n\
                                 Content-Disposition: attachment; filename=\"{filename}\"\r\n\
                                 Connection: close\r\n\r\n",
                                body.len(),
                                start,
                                end,
                                data.len()
                            );
                            let _ = sock.write_all(head.as_bytes()).await;
                            if !is_head {
                                send_body(sock, body, stall, slow).await;
                            }
                            return;
                        }
                        // If-Range mismatch: fall through to 200 full body.
                    }
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n\
                     ETag: {etag}\r\n\
                     Content-Disposition: attachment; filename=\"{filename}\"\r\n\
                     Connection: close\r\n\r\n",
                    data.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                if !is_head {
                    send_body(sock, data, stall, slow).await;
                }
            });
        }
    });
    format!("http://{addr}/f.bin")
}

#[tokio::test]
async fn same_filename_downloads_do_not_corrupt_each_other() {
    let data_a = payload(1024 * 1024);
    let data_b: Vec<u8> = (0..1024 * 1024).map(|i| 255 - (i % 251) as u8).collect();
    let url_a = serve(data_a.clone(), "slow").await;
    let url_b = serve(data_b.clone(), "slow").await;
    let dir = tmpdir("samename");
    let mgr = Arc::new(DownloadManager::new());
    let a = mgr
        .add(&url_a.replace("testfile.bin", "f.bin"), &dir, 2, false)
        .await
        .unwrap();
    let b = mgr
        .add(&url_b.replace("testfile.bin", "f.bin"), &dir, 2, false)
        .await
        .unwrap();
    assert_ne!(
        a.filename, b.filename,
        "filenames must be reserved uniquely"
    );
    assert_eq!(
        wait_status(&mgr, &a.id, &["completed", "error"]).await,
        "completed"
    );
    assert_eq!(
        wait_status(&mgr, &b.id, &["completed", "error"]).await,
        "completed"
    );
    assert_eq!(std::fs::read(dir.join(&a.filename)).unwrap(), data_a);
    assert_eq!(std::fs::read(dir.join(&b.filename)).unwrap(), data_b);
    // Real per-segment progress is exposed.
    let done = mgr.info(&a.id).unwrap();
    assert!(!done.segments.is_empty());
    assert!(done.segments.iter().all(|s| s.done == s.end - s.start + 1));
}

#[tokio::test]
async fn resume_detects_changed_server_file() {
    let data_v1 = payload(2_000_000);
    let data_v2: Vec<u8> = (0..2_000_000).map(|i| 200 - (i % 199) as u8).collect();
    let file: SharedFile = Arc::new(std::sync::Mutex::new((data_v1, "\"v1\"".into())));
    let url = serve_dynamic(file.clone(), false, false, true).await;
    let dir = tmpdir("changed");
    let mgr = Arc::new(DownloadManager::new());
    let info = mgr.add(&url, &dir, 2, false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let paused = mgr.pause(&info.id).await.unwrap();
    assert_eq!(paused.status, "paused");
    assert!(paused.downloaded > 0 && paused.downloaded < paused.total);
    // Same size, different content, new ETag.
    *file.lock().unwrap() = (data_v2.clone(), "\"v2\"".into());
    mgr.resume(&info.id).unwrap();
    assert_eq!(
        wait_status(&mgr, &info.id, &["completed", "error"]).await,
        "completed"
    );
    assert_eq!(
        std::fs::read(dir.join("f.bin")).unwrap(),
        data_v2,
        "must be purely the new version, not a mix"
    );
}

#[tokio::test]
async fn lying_range_server_falls_back_to_single() {
    let data = payload(600_000);
    let file: SharedFile = Arc::new(std::sync::Mutex::new((data.clone(), "\"v1\"".into())));
    let url = serve_dynamic(file, true, false, false).await;
    let dir = tmpdir("lyingrange");
    let mgr = Arc::new(DownloadManager::new());
    let info = mgr.add(&url, &dir, 8, false).await.unwrap();
    assert_eq!(
        wait_status(&mgr, &info.id, &["completed", "error"]).await,
        "completed"
    );
    assert_eq!(std::fs::read(dir.join("f.bin")).unwrap(), data);
}

#[tokio::test]
async fn stalled_connection_pause_is_prompt_and_read_times_out() {
    let data = payload(512 * 1024);
    let file: SharedFile = Arc::new(std::sync::Mutex::new((data, "\"v1\"".into())));
    let url = serve_dynamic(file, false, true, false).await;
    let dir = tmpdir("stall");
    let mgr = Arc::new(DownloadManager::new());
    mgr.set_read_timeout(Duration::from_millis(400));
    let info = mgr.add(&url, &dir, 1, false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = std::time::Instant::now();
    let paused = mgr.pause(&info.id).await.unwrap();
    assert_eq!(paused.status, "paused");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "pause must be prompt during a stall: {:?}",
        started.elapsed()
    );
    // Resume against the still-stalling server: read timeouts must
    // surface as an error instead of hanging forever.
    mgr.resume(&info.id).unwrap();
    assert_eq!(
        wait_status(&mgr, &info.id, &["error", "completed"]).await,
        "error"
    );
}

#[tokio::test]
async fn download_list_persists_and_restores() {
    let data = payload(1024 * 1024);
    let url = serve(data.clone(), "slow").await;
    let dir = tmpdir("persist");
    let list_path = dir.join("downloads.json");
    let mgr = Arc::new(DownloadManager::new());
    mgr.set_persistence_path(list_path.clone());
    let info = mgr.add(&url, &dir, 2, false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    mgr.pause(&info.id).await.unwrap();
    drop(mgr);

    let mgr2 = Arc::new(DownloadManager::new());
    mgr2.set_persistence_path(list_path);
    assert_eq!(mgr2.restore_list(), 1);
    let restored = mgr2.list();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].id, info.id);
    assert_eq!(restored[0].status, "paused");
    assert!(restored[0].downloaded > 0);
    mgr2.resume(&info.id).unwrap();
    assert_eq!(
        wait_status(&mgr2, &info.id, &["completed", "error"]).await,
        "completed"
    );
    assert_eq!(std::fs::read(dir.join("testfile.bin")).unwrap(), data);
}

#[tokio::test]
async fn checksum_retry_redownloads() {
    let data = payload(300_000);
    let url = serve(data.clone(), "range").await;
    let dir = tmpdir("checksumretry");
    let mgr = Arc::new(DownloadManager::new());
    let info = mgr
        .add_with_options(
            &url,
            &dir,
            AddOptions {
                connections: 2,
                expected_sha256: Some("0".repeat(64)),
                ..AddOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        wait_status(&mgr, &info.id, &["checksum_failed", "error"]).await,
        "checksum_failed"
    );
    std::fs::remove_file(dir.join("testfile.bin")).unwrap();
    mgr.resume(&info.id).unwrap(); // Retry button path
    assert_eq!(
        wait_status(&mgr, &info.id, &["checksum_failed", "error", "completed"]).await,
        "checksum_failed"
    );
    assert_eq!(
        std::fs::read(dir.join("testfile.bin")).unwrap(),
        data,
        "retry must actually re-download the file"
    );
}

#[tokio::test]
async fn remove_with_delete_files_leaves_nothing() {
    let data = payload(1024 * 1024);
    let url = serve(data, "slow").await;
    let dir = tmpdir("removefiles");
    let mgr = Arc::new(DownloadManager::new());
    let info = mgr.add(&url, &dir, 2, false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    mgr.remove(&info.id, true);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(!dir.join("testfile.bin").exists());
    assert!(!dir.join("testfile.bin.part").exists());
    assert!(
        !dir.join("testfile.bin.part.zzodown.json").exists(),
        "sidecar must not be recreated after remove"
    );
    assert!(mgr.list().is_empty());
}

#[tokio::test]
async fn queued_download_can_pause_and_resume() {
    let data = payload(512 * 1024);
    let base = serve(data.clone(), "slow").await;
    let dir = tmpdir("queuedpause");
    let mgr = Arc::new(DownloadManager::new());
    mgr.set_max_concurrent(1);
    let a = mgr
        .add(&base.replace("testfile.bin", "a.bin"), &dir, 1, false)
        .await
        .unwrap();
    let b = mgr
        .add(&base.replace("testfile.bin", "b.bin"), &dir, 1, false)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(mgr.info(&b.id).unwrap().status, "queued");
    let paused = mgr.pause(&b.id).await.unwrap();
    assert_eq!(paused.status, "paused");
    let resumed = mgr.resume(&b.id).unwrap();
    assert!(
        ["queued", "downloading"].contains(&resumed.status.as_str()),
        "resume must re-queue: {}",
        resumed.status
    );
    assert_eq!(
        wait_status(&mgr, &a.id, &["completed", "error"]).await,
        "completed"
    );
    assert_eq!(
        wait_status(&mgr, &b.id, &["completed", "error"]).await,
        "completed"
    );
    assert_eq!(std::fs::read(dir.join("b.bin")).unwrap(), data);
}

// ---- headers / curl / batch / proxy / schedule (0.9) ----

#[test]
fn curl_command_parsing() {
    use zzodown_engine::parse_curl;
    let cmd = parse_curl(
        "curl 'https://cdn.example.com/f.zip?x=1' \\\n  -H 'Cookie: session=abc; theme=dark' \\\n  -H 'Referer: https://example.com/page' \\\n  -H 'User-Agent: Mozilla/5.0' \\\n  -H 'Accept: */*' --compressed",
    )
    .unwrap();
    assert_eq!(cmd.url, "https://cdn.example.com/f.zip?x=1");
    assert_eq!(cmd.headers.cookie, "session=abc; theme=dark");
    assert_eq!(cmd.headers.referer, "https://example.com/page");
    assert_eq!(cmd.headers.user_agent, "Mozilla/5.0");
    assert_eq!(cmd.headers.extra, vec![("Accept".into(), "*/*".into())]);

    let cmd2 = parse_curl(
        "curl -b \"a=1\" -e https://ref.example/ -A \"MyAgent/2\" -o out.bin https://x.example/dl",
    )
    .unwrap();
    assert_eq!(cmd2.headers.cookie, "a=1");
    assert_eq!(cmd2.headers.referer, "https://ref.example/");
    assert_eq!(cmd2.headers.user_agent, "MyAgent/2");
    assert_eq!(cmd2.filename.as_deref(), Some("out.bin"));

    assert!(parse_curl("https://example.com/file.zip").is_none());
    assert!(parse_curl("wget https://example.com/file.zip").is_none());
}

#[test]
fn batch_pattern_expansion() {
    use zzodown_engine::expand_batch_pattern;
    assert_eq!(
        expand_batch_pattern("https://x/f[001-003].zip"),
        vec![
            "https://x/f001.zip",
            "https://x/f002.zip",
            "https://x/f003.zip"
        ]
    );
    assert_eq!(
        expand_batch_pattern("https://x/f[1-6:2].zip"),
        vec!["https://x/f1.zip", "https://x/f3.zip", "https://x/f5.zip"]
    );
    assert_eq!(
        expand_batch_pattern("https://x/f[3-1].zip"),
        vec!["https://x/f3.zip", "https://x/f2.zip", "https://x/f1.zip"]
    );
    assert_eq!(
        expand_batch_pattern("https://x/plain.zip"),
        vec!["https://x/plain.zip"]
    );
    assert_eq!(expand_batch_pattern("https://x/f[1-9999].zip").len(), 500);
}

/// Server that 403s unless the request carries the right cookie.
async fn serve_cookie_gated(data: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let data = data.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let req = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                if !req.contains("cookie: session=secret") {
                    let _ = sock
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Disposition: attachment; filename=\"gated.bin\"\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                if !req.starts_with("head") {
                    let _ = sock.write_all(&data).await;
                }
            });
        }
    });
    format!("http://{addr}/gated.bin")
}

#[tokio::test]
async fn custom_headers_unlock_cookie_gated_download() {
    use zzodown_engine::DownloadHeaders;
    let data = payload(300_000);
    let url = serve_cookie_gated(data.clone()).await;
    let mgr = Arc::new(DownloadManager::new());
    let dir = tmpdir("headers");
    // Without the cookie the probe is rejected.
    assert!(mgr.add(&url, &dir, 4, false).await.is_err());
    let info = mgr
        .add_with_options(
            &url,
            &dir,
            AddOptions {
                headers: DownloadHeaders {
                    cookie: "session=secret".into(),
                    referer: "https://example.com/".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(info.has_headers);
    wait_status(&mgr, &info.id, &["completed"]).await;
    let got = std::fs::read(dir.join("gated.bin")).unwrap();
    assert_eq!(got, data);
}

#[tokio::test]
async fn proxy_setting_validates_and_applies() {
    let mgr = DownloadManager::new();
    assert!(mgr.set_proxy(Some("ftp://127.0.0.1:21")).is_err());
    assert!(mgr.set_proxy(Some("socks5://127.0.0.1:1080")).is_ok());
    assert_eq!(mgr.proxy().as_deref(), Some("socks5://127.0.0.1:1080"));
    assert!(mgr
        .set_proxy(Some("http://user:pass@127.0.0.1:8080"))
        .is_ok());
    assert!(mgr.set_proxy(None).is_ok());
    assert_eq!(mgr.proxy(), None);
}

#[tokio::test]
async fn scheduled_download_starts_when_due() {
    let data = payload(200_000);
    let url = serve(data.clone(), "range").await;
    let mgr = Arc::new(DownloadManager::new());
    let dir = tmpdir("schedule");
    let at = zzodown_engine::unix_now_secs() + 2;
    let info = mgr
        .add_with_options(
            &url,
            &dir,
            AddOptions {
                scheduled_at: Some(at),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(info.status, "scheduled");
    assert_eq!(info.scheduled_at, Some(at));
    // Not started yet.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let now = mgr.info(&info.id).unwrap();
    assert_eq!(now.status, "scheduled");
    assert_eq!(now.downloaded, 0);
    // Starts on its own when due and completes.
    wait_status(&mgr, &info.id, &["completed"]).await;
    assert_eq!(std::fs::read(dir.join("testfile.bin")).unwrap(), data);
}

#[tokio::test]
async fn set_schedule_and_pause_scheduled() {
    let data = payload(100_000);
    let url = serve(data, "range").await;
    let mgr = Arc::new(DownloadManager::new());
    mgr.set_max_concurrent(1);
    let dir = tmpdir("schedule2");
    let info = mgr.add(&url, &dir, 2, false).await.unwrap();
    mgr.pause(&info.id).await.unwrap();
    let at = zzodown_engine::unix_now_secs() + 3600;
    let info = mgr.set_schedule(&info.id, at).unwrap();
    assert_eq!(info.status, "scheduled");
    let info = mgr.pause(&info.id).await.unwrap();
    assert_eq!(info.status, "paused");
    assert_eq!(info.scheduled_at, None);
    // Scheduling in the past starts it.
    let info = mgr
        .set_schedule(&info.id, zzodown_engine::unix_now_secs() - 5)
        .unwrap();
    assert!(["queued", "downloading", "completed"].contains(&info.status.as_str()));
    wait_status(&mgr, &info.id, &["completed"]).await;
}
