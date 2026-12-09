//! 真实本地 TCP HTTP 服务器集成测试：验证多连接分段下载、Win32 seek_write 完整性与代理故障切换。
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use vdl_core::downloader::{DownloadCandidate, DownloadManager, EnqueueRequest};
use vdl_core::http_pool::HttpPool;
use vdl_core::media_proxy::MediaProxyServer;
use vdl_core::models::{DownloadedIndex, TaskStatus, VideoInfo};
use vdl_core::proxy::{ProxyManager, ProxyMode};
use vdl_core::transport::{download_to_file, probe_total, TransportError, SEGMENT_MIN_SIZE};

#[tokio::test]
async fn segmented_download_reassembles_exact_bytes() {
    let payload_len = (SEGMENT_MIN_SIZE as usize) + 512 * 1024; // ~2.5 MB 触发分段并发下载
    let payload: Vec<u8> = (0..payload_len).map(|i| ((i * 31 + 7) % 251) as u8).collect();
    let payload_arc = Arc::new(payload.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let data = payload_arc.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let range_line = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    .unwrap_or("");
                if let Some(spec) = range_line.split_once("bytes=").map(|x| x.1.trim()) {
                    if let Some((s_str, e_str)) = spec.split_once('-') {
                        let start: usize = s_str.parse().unwrap_or(0);
                        let end: usize = e_str
                            .parse()
                            .unwrap_or(data.len() - 1)
                            .min(data.len() - 1);
                        let slice = &data[start..=end];
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            data.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                        return;
                    }
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&data).await;
            });
        }
    });

    let dir = std::env::temp_dir().join(format!("vdl_e2e_seg_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let out_file = dir.join("test_video.mp4");

    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let url = format!("http://127.0.0.1:{}/video.mp4", addr.port());
    let cancel = Arc::new(AtomicBool::new(false));
    let written = download_to_file(&pool, &url, "", &out_file, 8, true, cancel, |_, _, _| {})
        .await
        .unwrap();

    assert_eq!(written as usize, payload.len());
    let disk_bytes = fs::read(&out_file).unwrap();
    assert_eq!(disk_bytes.len(), payload.len());
    assert_eq!(disk_bytes, payload);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn media_proxy_fails_over_from_bad_pcdn_to_backup() {
    // 坏节点直接返回 502；好节点返回真实内容
    let bad_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_port = bad_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = bad_listener.accept().await {
            let mut b = [0u8; 512];
            let _ = s.read(&mut b).await;
            let _ = s
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        }
    });

    let good_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let good_port = good_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = good_listener.accept().await {
            let mut b = [0u8; 512];
            let _ = s.read(&mut b).await;
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 9\r\nConnection: close\r\n\r\nMP4_BYTES")
                .await;
        }
    });

    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let proxy_srv = MediaProxyServer::start(pool).await.unwrap();
    let media_url = proxy_srv.register(
        vec![
            format!("http://127.0.0.1:{bad_port}/bad.mp4"),
            format!("http://127.0.0.1:{good_port}/good.mp4"),
        ],
        "",
        "video/mp4",
    );

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let resp = client.get(&media_url).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.text().await.unwrap(), "MP4_BYTES");
}

#[test]
fn downloaded_index_o1_respects_boundaries() {
    let mut stems = std::collections::HashSet::new();
    stems.insert("x_12345_clip".to_string());
    stems.insert("douyin_999".to_string());
    let idx = DownloadedIndex::from_stems(&stems);

    let a = VideoInfo {
        aweme_id: "1234".into(),
        source: "x".into(),
        ..Default::default()
    };
    let b = VideoInfo {
        aweme_id: "12345".into(),
        source: "x".into(),
        ..Default::default()
    };
    let c = VideoInfo {
        aweme_id: "999".into(),
        source: "douyin".into(),
        ..Default::default()
    };
    assert!(!idx.contains(&a));
    assert!(idx.contains(&b));
    assert!(idx.contains(&c));
}

#[tokio::test]
async fn media_proxy_retries_transient_reset_and_handles_head_without_body() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = hits.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let n = hits_srv.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut b = [0u8; 512];
                let r = s.read(&mut b).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&b[..r]);
                if req.starts_with("HEAD ") {
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 9\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                if n == 0 {
                    // 首次连接直接返回 502 模拟瞬时抖动，第二次重试应恢复
                    let _ = s
                        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 9\r\nConnection: close\r\n\r\nMP4_RETRY")
                    .await;
            });
        }
    });

    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let proxy_srv = MediaProxyServer::start(pool).await.unwrap();
    let media_url = proxy_srv.register(
        vec![format!("http://127.0.0.1:{port}/video.mp4")],
        "",
        "video/mp4",
    );

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let get_resp = client.get(&media_url).send().await.unwrap();
    assert_eq!(get_resp.status().as_u16(), 200);
    assert_eq!(get_resp.text().await.unwrap(), "MP4_RETRY");

    let head_resp = client.head(&media_url).send().await.unwrap();
    assert_eq!(head_resp.status().as_u16(), 200);
    assert_eq!(head_resp.headers()["content-length"], "9");
    assert!(head_resp.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn probe_total_recovers_via_http1_fallback_after_first_eof() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = hits.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let n = hits_srv.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut b = [0u8; 512];
                let _ = s.read(&mut b).await;
                if n == 0 {
                    // 首次模拟连接突然 EOF / 重置
                    drop(s);
                    return;
                }
                let _ = s
                    .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/3145728\r\nConnection: close\r\n\r\nA")
                    .await;
            });
        }
    });

    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let url = format!("http://127.0.0.1:{port}/video.mp4");
    let res = probe_total(&pool, &url, "").await.unwrap();
    assert_eq!(res.total, 3_145_728);
    assert!(res.supports_range);
    assert!(hits.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn download_reports_content_length_early_and_cancels_promptly_on_hung_body() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let _hold_guard = Arc::new(tokio::sync::Notify::new());

    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut b = [0u8; 512];
                let _ = s.read(&mut b).await;
                // 只回 200 头与 Content-Length，然后挂起 30s 不吐任何主体字节
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 524288\r\nConnection: close\r\n\r\n")
                    .await;
                tokio::time::sleep(Duration::from_secs(30)).await;
            });
        }
    });

    let dir = std::env::temp_dir().join(format!("vdl_e2e_cancel_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let out_file = dir.join("hung.mp4");

    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let url = format!("http://127.0.0.1:{port}/hung.mp4");
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_trig = cancel.clone();
    let seen_total = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let seen_total_cb = seen_total.clone();

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel_trig.store(true, Ordering::Relaxed);
    });

    let t0 = Instant::now();
    let err = download_to_file(
        &pool,
        &url,
        "",
        &out_file,
        1,
        false,
        cancel,
        move |_, total, _| {
            if total > 0 {
                seen_total_cb.store(total, Ordering::Relaxed);
            }
        },
    )
    .await
    .unwrap_err();

    assert!(matches!(err, TransportError::Cancelled), "expected Cancelled, got {err:?}");
    assert!(t0.elapsed() < Duration::from_secs(2), "cancel took too long: {:?}", t0.elapsed());
    assert_eq!(seen_total.load(Ordering::Relaxed), 524_288);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn downloader_retry_generation_prevents_stale_cancel_override() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let conn_seq = Arc::new(AtomicUsize::new(0));
    let conn_seq_srv = conn_seq.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let seq = conn_seq_srv.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut b = [0u8; 512];
                let _ = s.read(&mut b).await;
                if seq == 0 {
                    // 第 1 次挂起等待取消
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    return;
                }
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 12\r\nConnection: close\r\n\r\nRECOVERED_OK")
                    .await;
            });
        }
    });

    let dir = std::env::temp_dir().join(format!("vdl_e2e_retry_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let save_path = dir.join("retry.mp4");

    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let dm = DownloadManager::new(pool.clone(), dir.clone(), 2, false, 1);
    let mut rx = dm.subscribe();

    let url = format!("http://127.0.0.1:{port}/retry.mp4");
    let task = dm.enqueue(EnqueueRequest {
        name: "retry_gen_test".into(),
        quality: "720p".into(),
        save_path: save_path.clone(),
        cookie: String::new(),
        cover_url: String::new(),
        convert_to_gif: false,
        gif_path: None,
        plans: vec![DownloadCandidate {
            video_urls: vec![url.clone()],
            ..Default::default()
        }],
    });

    tokio::time::sleep(Duration::from_millis(200)).await;
    dm.cancel(&task.task_id);
    assert!(dm.retry(&task.task_id));

    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    let mut completed = false;
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            ev = rx.recv() => {
                if let Ok(t) = ev {
                    if t.task_id == task.task_id && matches!(t.status, TaskStatus::Completed) {
                        completed = true;
                        break;
                    }
                }
            }
        }
    }
    assert!(completed);
    assert_eq!(fs::read(&save_path).unwrap(), b"RECOVERED_OK");

    // 等待足够久确保第 1 代被取消 worker 已完全退场且没有覆盖状态
    tokio::time::sleep(Duration::from_millis(300)).await;
    let final_state = dm.all_tasks().into_iter().find(|t| t.task_id == task.task_id).unwrap();
    assert!(matches!(final_state.status, TaskStatus::Completed));

    // 同时验证 isolated_fork 共享节点健康度追踪
    let fork = pool.isolated_fork();
    fork.health.report_bad("https://bad.example.com/a.mp4");
    assert!(pool.health.bad_score("https://bad.example.com/a.mp4") > 0);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn remove_task_aborts_transfer_without_emitting_resurrection_event() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut b = [0u8; 512];
                let _ = s.read(&mut b).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 100000\r\nConnection: close\r\n\r\n")
                    .await;
                tokio::time::sleep(Duration::from_secs(10)).await;
            });
        }
    });

    let dir = std::env::temp_dir().join(format!("vdl_e2e_remove_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let dm = DownloadManager::new(pool, dir.clone(), 2, false, 1);
    let mut rx = dm.subscribe();
    let task = dm.enqueue(EnqueueRequest {
        name: "remove_test".into(),
        quality: "720p".into(),
        save_path: dir.join("rem.mp4"),
        cookie: String::new(),
        cover_url: String::new(),
        convert_to_gif: false,
        gif_path: None,
        plans: vec![DownloadCandidate {
            video_urls: vec![format!("http://127.0.0.1:{port}/rem.mp4")],
            ..Default::default()
        }],
    });

    tokio::time::sleep(Duration::from_millis(250)).await;
    while rx.try_recv().is_ok() {}
    dm.remove_task(&task.task_id);
    tokio::time::sleep(Duration::from_millis(350)).await;

    let mut stray_events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if ev.task_id == task.task_id {
            stray_events.push(ev.status);
        }
    }
    assert!(
        stray_events.is_empty(),
        "remove_task 不应继续发回状态事件导致前端行复活: {stray_events:?}"
    );
    assert!(dm.all_tasks().is_empty());
    let _ = fs::remove_dir_all(&dir);
}

async fn serve_bytes_map(map: Arc<std::collections::HashMap<String, Vec<u8>>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let m = map.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                if let Some(body) = m.get(path) {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    if method != "HEAD" {
                        let _ = s.write_all(body).await;
                    }
                } else {
                    let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                }
            });
        }
    });
    port
}

#[tokio::test]
async fn audio_upgrade_fallback_keeps_original_video_when_companion_fails() {
    let mut routes = std::collections::HashMap::new();
    routes.insert("/main.mp4".to_string(), b"ORIGINAL_VIDEO_BYTES".to_vec());
    let port = serve_bytes_map(Arc::new(routes)).await;

    let dir = std::env::temp_dir().join(format!("vdl_e2e_upgrade_fb_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let save_path = dir.join("fb.mp4");

    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let dm = DownloadManager::new(pool, dir.clone(), 2, false, 1);
    let mut rx = dm.subscribe();
    let task = dm.enqueue(EnqueueRequest {
        name: "upgrade_fallback_test".into(),
        quality: "2160p".into(),
        save_path: save_path.clone(),
        cookie: String::new(),
        cover_url: String::new(),
        convert_to_gif: false,
        gif_path: None,
        plans: vec![DownloadCandidate {
            video_urls: vec![format!("http://127.0.0.1:{port}/main.mp4")],
            audio_urls: vec![],
            audio_upgrade_urls: vec![format!("http://127.0.0.1:{port}/missing_audio.mp4")],
        }],
    });

    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    let mut completed = false;
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            ev = rx.recv() => {
                if let Ok(t) = ev {
                    if t.task_id == task.task_id && matches!(t.status, TaskStatus::Completed) {
                        completed = true;
                        break;
                    }
                }
            }
        }
    }
    assert!(completed, "伴音失败应安全回退保留原视频而非使整单失败");
    assert_eq!(fs::read(&save_path).unwrap(), b"ORIGINAL_VIDEO_BYTES");
    assert!(!dir.join("fb.mp4.vpart").exists());
    assert!(!dir.join("fb.mp4.apart").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn audio_upgrade_muxes_higher_quality_audio_with_real_ffmpeg() {
    let dir = std::env::temp_dir().join(format!("vdl_e2e_upgrade_mux_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let Some(ffmpeg) = vdl_core::media_tools::find_ffmpeg(&dir) else {
        eprintln!("SKIP audio_upgrade_muxes_higher_quality_audio_with_real_ffmpeg: ffmpeg not found");
        let _ = fs::remove_dir_all(&dir);
        return;
    };

    // 生成两份真实 MP4：main = 640x360 + 440Hz@48k HE-AAC/AAC, companion = 160x120 + 880Hz@192k AAC-LC
    let main_src = dir.join("gen_main.mp4");
    let comp_src = dir.join("gen_comp.mp4");
    vdl_core::media_tools::run_ffmpeg(
        &ffmpeg,
        &[
            "-y", "-f", "lavfi", "-i", "color=c=black:s=640x360:d=0.6",
            "-f", "lavfi", "-i", "sine=frequency=440:duration=0.6",
            "-c:v", "mpeg4", "-c:a", "aac", "-b:a", "48k",
            &main_src.to_string_lossy(),
        ],
    )
    .unwrap();
    vdl_core::media_tools::run_ffmpeg(
        &ffmpeg,
        &[
            "-y", "-f", "lavfi", "-i", "color=c=blue:s=160x120:d=0.6",
            "-f", "lavfi", "-i", "sine=frequency=880:duration=0.6",
            "-c:v", "mpeg4", "-c:a", "aac", "-b:a", "192k",
            &comp_src.to_string_lossy(),
        ],
    )
    .unwrap();

    let mut routes = std::collections::HashMap::new();
    routes.insert("/main.mp4".to_string(), fs::read(&main_src).unwrap());
    routes.insert("/comp.mp4".to_string(), fs::read(&comp_src).unwrap());
    let port = serve_bytes_map(Arc::new(routes)).await;

    let save_path = dir.join("upgraded.mp4");
    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let dm = DownloadManager::new(pool, dir.clone(), 2, false, 1);
    let mut rx = dm.subscribe();
    let task = dm.enqueue(EnqueueRequest {
        name: "upgrade_mux_test".into(),
        quality: "2160p".into(),
        save_path: save_path.clone(),
        cookie: String::new(),
        cover_url: String::new(),
        convert_to_gif: false,
        gif_path: None,
        plans: vec![DownloadCandidate {
            video_urls: vec![format!("http://127.0.0.1:{port}/main.mp4")],
            audio_urls: vec![],
            audio_upgrade_urls: vec![format!("http://127.0.0.1:{port}/comp.mp4")],
        }],
    });

    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);
    let mut saw_merging = false;
    let mut completed = false;
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            ev = rx.recv() => {
                if let Ok(t) = ev {
                    if t.task_id == task.task_id {
                        if matches!(t.status, TaskStatus::Merging) {
                            saw_merging = true;
                        }
                        if matches!(t.status, TaskStatus::Completed) {
                            completed = true;
                            break;
                        }
                    }
                }
            }
        }
    }
    assert!(completed, "高音质重封装应成功完成");
    assert!(saw_merging, "应经过 Merging 状态");
    assert!(!dir.join("upgraded.mp4.vpart").exists());
    assert!(!dir.join("upgraded.mp4.apart").exists());

    // 若 ffprobe 存在，验证混流后保留了 640x360 视频与更高的 ~192k 伴音码率
    if let Some(ffprobe) = vdl_core::media_tools::find_ffprobe(&dir) {
        let out = std::process::Command::new(ffprobe)
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(&save_path)
            .output()
            .unwrap();
        assert!(out.status.success());
        let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let streams = val["streams"].as_array().unwrap();
        let v_stream = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
        let a_stream = streams.iter().find(|s| s["codec_type"] == "audio").unwrap();
        assert_eq!(v_stream["width"].as_u64(), Some(640));
        assert_eq!(v_stream["height"].as_u64(), Some(360));
        let abr: u64 = a_stream["bit_rate"].as_str().unwrap_or("0").parse().unwrap_or(0);
        assert!(abr > 100_000, "音轨码率应已替换为 companion 的高码率 (>100kbps), 实际={abr}");
    }
    let _ = fs::remove_dir_all(&dir);
}
