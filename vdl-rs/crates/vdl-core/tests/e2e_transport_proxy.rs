//! 真实本地 TCP HTTP 服务器集成测试：验证多连接分段下载、Win32 seek_write 完整性与代理故障切换。
#[cfg(windows)]
mod media_samples;

use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use vdl_core::downloader::{DownloadCandidate, DownloadManager, EnqueueRequest};
use vdl_core::http_pool::HttpPool;
use vdl_core::media_proxy::MediaProxyServer;
use vdl_core::models::{DownloadedIndex, TaskStatus, VideoInfo};
use vdl_core::proxy::{ProxyManager, ProxyMode};
use vdl_core::transport::{
    cleanup_temp_artifacts, download_to_file, probe_total, temp_mux_path, TransportError,
    SEGMENT_CHUNK_MIN, SEGMENT_MIN_SIZE,
};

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

struct TransportTestDir(std::path::PathBuf);

impl TransportTestDir {
    fn new() -> Self {
        static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let pid = std::process::id();
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("_tmp_vdl_transport_{pid}_{timestamp}_{id}"));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TransportTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn read_test_range(socket: &mut tokio::net::TcpStream) -> std::io::Result<Option<(usize, usize)>> {
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    let mut range = None;
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            // 兄弟分片取消时可能只完成了握手。只有收到完整请求头才计入请求数。
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if line == "\r\n" {
            return Ok(range);
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("range") {
                let (start, end) = value.trim().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                range = Some((start.parse().unwrap(), end.parse().unwrap()));
            }
        }
    }
}

async fn transport_test_server<F>(respond: F) -> String
where
    F: Fn(Option<(usize, usize)>) -> (String, Vec<u8>) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let respond = Arc::new(respond);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let respond = respond.clone();
            tokio::spawn(async move {
                let Ok(range) = read_test_range(&mut socket).await else { return };
                let (head, body) = respond(range);
                if socket.write_all(head.as_bytes()).await.is_ok() {
                    let _ = socket.write_all(&body).await;
                }
            });
        }
    });
    format!("http://{addr}/media.mp4")
}

fn transport_test_response(status: &str, headers: &str, body: &[u8]) -> (String, Vec<u8>) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n",
        body.len()
    );
    (head, body.to_vec())
}

fn transport_test_partial(start: usize, end: usize, total: usize, body: &[u8]) -> (String, Vec<u8>) {
    transport_test_response(
        "206 Partial Content",
        &format!("Content-Range: bytes {start}-{end}/{total}\r\n"),
        body,
    )
}

#[tokio::test]
async fn closing_a_segment_socket_without_headers_is_not_a_full_get() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut socket, _) = listener.accept().await.unwrap();
    client.write_all(b"GET /media.mp4 HTTP/1.1\r\n").await.unwrap();
    client.shutdown().await.unwrap();
    let error = read_test_range(&mut socket).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
}

#[tokio::test]
async fn transport_segment_protocol_mismatch_restarts_as_full_download() {
    #[derive(Clone, Copy, Debug)]
    enum Fault {
        ProbeRange,
        Ignored,
        MissingRange,
        Start,
        End,
        Total,
        Length,
        ExtraChunk,
        Unsatisfiable,
    }

    let len = SEGMENT_MIN_SIZE as usize + 1024;
    let payload = Arc::new((0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>());
    for fault in [
        Fault::ProbeRange,
        Fault::Ignored,
        Fault::MissingRange,
        Fault::Start,
        Fault::End,
        Fault::Total,
        Fault::Length,
        Fault::ExtraChunk,
        Fault::Unsatisfiable,
    ] {
        let segment_hits = Arc::new(AtomicUsize::new(0));
        let full_hits = Arc::new(AtomicUsize::new(0));
        let segments = segment_hits.clone();
        let full = full_hits.clone();
        let data = payload.clone();
        let url = transport_test_server(move |range| {
            let Some((start, end)) = range else {
                full.fetch_add(1, Ordering::Relaxed);
                // 模拟完整 GET 取得较短的新版本，同时检查旧暂存尾部被截断。
                return transport_test_response("200 OK", "", &data[..len - 17]);
            };
            if (start, end) == (0, 0) {
                let offset = usize::from(matches!(fault, Fault::ProbeRange));
                return transport_test_partial(offset, offset, len, &data[offset..=offset]);
            }
            segments.fetch_add(1, Ordering::Relaxed);
            let body = &data[start..=end];
            match fault {
                Fault::Ignored => transport_test_response("200 OK", "", &data),
                Fault::MissingRange => transport_test_response("206 Partial Content", "", body),
                Fault::Start => transport_test_partial(start + 1, end, len, body),
                Fault::End => transport_test_partial(start, end - 1, len, body),
                Fault::Total => transport_test_partial(start, end, len + 1, body),
                Fault::Length => transport_test_partial(start, end, len, &body[..body.len() - 1]),
                Fault::ExtraChunk => {
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes {start}-{end}/{len}\r\nConnection: close\r\n\r\n"
                    );
                    let mut wire = format!("{:x}\r\n", body.len()).into_bytes();
                    wire.extend_from_slice(body);
                    wire.extend_from_slice(b"\r\n1\r\nX\r\n0\r\n\r\n");
                    (head, wire)
                }
                Fault::Unsatisfiable => transport_test_response("416 Range Not Satisfiable", "", b""),
                Fault::ProbeRange => transport_test_partial(start, end, len, body),
            }
        })
        .await;
        let dir = TransportTestDir::new();
        let out = dir.0.join("video.mp4");
        fs::write(&out, b"previous output").unwrap();
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        let cancel = Arc::new(AtomicBool::new(false));
        let n = download_to_file(&pool, &url, "", &out, 4, true, cancel, |_, _, _| {})
            .await
            .unwrap_or_else(|err| panic!("{fault:?}: {err}"));

        assert_eq!(segment_hits.load(Ordering::Relaxed) > 0, !matches!(fault, Fault::ProbeRange), "{fault:?}");
        assert_eq!(full_hits.load(Ordering::Relaxed), 1, "{fault:?}");
        assert_eq!(n as usize, len - 17, "{fault:?}");
        assert!(fs::read(&out).unwrap() == payload[..len - 17], "{fault:?}");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1, "{fault:?}");
    }
}

#[tokio::test]
async fn transport_segment_retries_only_unwritten_bytes_after_disconnect() {
    let len = SEGMENT_MIN_SIZE as usize + 1024;
    let first_end = SEGMENT_CHUNK_MIN as usize - 1;
    let half = (first_end + 1) / 2;
    let payload = Arc::new((0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>());
    let data = payload.clone();
    let resumed = Arc::new(AtomicBool::new(false));
    let saw_resume = resumed.clone();
    let url = transport_test_server(move |range| {
        let Some((start, end)) = range else {
            return transport_test_response("500 Unexpected Single Download", "", b"");
        };
        let mut reply = transport_test_partial(start, end, len, &data[start..=end]);
        if (start, end) == (0, first_end) {
            reply.1.truncate(half);
        }
        if (start, end) == (half, first_end) {
            saw_resume.store(true, Ordering::Relaxed);
        }
        reply
    })
    .await;
    let dir = TransportTestDir::new();
    let out = dir.0.join("video.mp4");
    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let cancel = Arc::new(AtomicBool::new(false));
    let n = download_to_file(&pool, &url, "", &out, 4, true, cancel, |_, _, _| {})
        .await
        .unwrap();

    assert!(resumed.load(Ordering::Relaxed));
    assert_eq!(n as usize, len);
    assert!(fs::read(&out).unwrap() == *payload);
}

#[tokio::test]
async fn transport_single_fallback_rejects_an_unsolicited_partial_response() {
    let len = SEGMENT_MIN_SIZE as usize + 1024;
    let url = transport_test_server(move |range| match range {
        Some((0, 0)) => transport_test_partial(0, 0, len, b"x"),
        Some(_) => transport_test_response("200 OK", "", b"ignored range"),
        None => transport_test_partial(0, 0, len, b"x"),
    })
    .await;
    let dir = TransportTestDir::new();
    let out = dir.0.join("video.mp4");
    fs::write(&out, b"previous output").unwrap();
    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let cancel = Arc::new(AtomicBool::new(false));
    let err = download_to_file(&pool, &url, "", &out, 4, true, cancel, |_, _, _| {})
        .await
        .unwrap_err();

    assert!(matches!(err, TransportError::InvalidContent(_)));
    assert_eq!(fs::read(&out).unwrap(), b"previous output");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

#[tokio::test]
async fn transport_access_limits_stop_probe_retry_and_range_fallback() {
    for (connections, accept_probe, challenge) in [(1, false, false), (2, false, false), (2, true, false), (2, true, true)] {
        let hits = Arc::new(AtomicUsize::new(0));
        let full_requests = Arc::new(AtomicUsize::new(0));
        let hits_server = hits.clone();
        let full_server = full_requests.clone();
        let url = transport_test_server(move |range| {
            hits_server.fetch_add(1, Ordering::Relaxed);
            if range.is_none() {
                full_server.fetch_add(1, Ordering::Relaxed);
            }
            if accept_probe && range == Some((0, 0)) {
                return transport_test_partial(0, 0, SEGMENT_MIN_SIZE as usize, b"a");
            }
            if challenge {
                transport_test_response("403 Forbidden", "cf-mitigated: challenge\r\n", b"")
            } else {
                transport_test_response("429 Too Many Requests", "", b"")
            }
        })
        .await;
        let dir = TransportTestDir::new();
        let out = dir.0.join("video.mp4");
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        let cancel = Arc::new(AtomicBool::new(false));
        let err = download_to_file(&pool, &url, "", &out, connections, true, cancel, |_, _, _| {})
            .await
            .unwrap_err();

        assert!(err.stops_automatic_retries());
        if challenge {
            assert!(matches!(err, TransportError::VerificationRequired(_)));
        } else {
            assert!(matches!(err, TransportError::RateLimited));
        }
        let count = hits.load(Ordering::Relaxed);
        if accept_probe {
            assert!((2..=3).contains(&count));
        } else {
            assert_eq!(count, 1);
        }
        assert_eq!(full_requests.load(Ordering::Relaxed), usize::from(connections == 1));
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn explicit_restrictions_stop_download_and_preview_without_failover() {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for (status, headers) in [
        ("403 Forbidden", ""),
        ("401 Unauthorized", ""),
        ("429 Too Many Requests", ""),
        ("503 Service Unavailable", "Retry-After: 20\r\n"),
        ("405 Method Not Allowed", "cf-mitigated: challenge\r\n"),
    ] {
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let url = transport_test_server(move |_| {
            count.fetch_add(1, Ordering::Relaxed);
            transport_test_response(status, headers, b"")
        }).await;
        let backup_hits = Arc::new(AtomicUsize::new(0));
        let backup_count = backup_hits.clone();
        let backup = transport_test_server(move |_| {
            backup_count.fetch_add(1, Ordering::Relaxed);
            transport_test_response("200 OK", "Content-Type: video/mp4\r\n", b"unused")
        }).await;
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        let dir = TransportTestDir::new();
        let out = dir.0.join("result.mp4");
        let cancel = Arc::new(AtomicBool::new(false));
        let err = download_to_file(&pool, &url, "", &out, 2, true, cancel, |_, _, _| {}).await.unwrap_err();
        assert!(err.stops_automatic_retries(), "{status}: {err}");
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert!(!out.exists());

        let proxy = MediaProxyServer::start(pool).await.unwrap();
        let local = proxy.register(vec![url, backup], "", "video/mp4");
        let res = client.head(local).send().await.unwrap();
        assert!(res.status().is_client_error() || res.status().is_server_error());
        assert_eq!(hits.load(Ordering::Relaxed), 2, "{status}");
        assert_eq!(backup_hits.load(Ordering::Relaxed), 0, "{status}");
    }
}

#[tokio::test]
async fn transport_concurrent_downloads_keep_distinct_staging_files() {
    use tokio::sync::Notify;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_url = format!("http://{}/slow.mp4", listener.local_addr().unwrap());
    let release = Arc::new(Notify::new());
    let release_body = release.clone();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        assert!(read_test_range(&mut socket).await.unwrap().is_none());
        let (head, body) = transport_test_response("200 OK", "", b"slow output");
        socket.write_all(head.as_bytes()).await.unwrap();
        release_body.notified().await;
        socket.write_all(&body).await.unwrap();
    });
    let dir = TransportTestDir::new();
    let out = dir.0.join("video.mp4");
    let legacy_part = dir.0.join("video.mp4.part");
    fs::write(&out, b"previous output").unwrap();
    fs::write(&legacy_part, b"legacy staging").unwrap();
    let started = Arc::new(Notify::new());
    let progress = started.clone();
    let slow_out = out.clone();
    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let slow_pool = pool.clone();
    let slow = tokio::spawn(async move {
        let cancel = Arc::new(AtomicBool::new(false));
        download_to_file(&slow_pool, &slow_url, "", &slow_out, 1, false, cancel, move |got, _, _| {
            if got == 0 {
                progress.notify_one();
            }
        })
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), started.notified()).await.unwrap();

    let failing_url = transport_test_server(|_| transport_test_response("503 Service Unavailable", "", b"")).await;
    let cancel = Arc::new(AtomicBool::new(false));
    assert!(download_to_file(&pool, &failing_url, "", &out, 1, false, cancel.clone(), |_, _, _| {})
        .await
        .is_err());
    assert_eq!(fs::read(&out).unwrap(), b"previous output");
    assert_eq!(fs::read(&legacy_part).unwrap(), b"legacy staging");
    cleanup_temp_artifacts(&out);
    assert!(!legacy_part.exists());
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);

    let fast_url = transport_test_server(|_| transport_test_response("200 OK", "", b"fast output")).await;
    download_to_file(&pool, &fast_url, "", &out, 1, false, cancel, |_, _, _| {}).await.unwrap();
    assert_eq!(fs::read(&out).unwrap(), b"fast output");
    release.notify_one();
    server.await.unwrap();
    assert_eq!(slow.await.unwrap().unwrap(), b"slow output".len() as u64);
    assert_eq!(fs::read(&out).unwrap(), b"slow output");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

#[cfg(windows)]
#[tokio::test]
async fn transport_failed_atomic_replace_keeps_old_output() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = TransportTestDir::new();
    let out = dir.0.join("video.mp4");
    fs::write(&out, b"previous output").unwrap();
    let locked = fs::OpenOptions::new().read(true).share_mode(0).open(&out).unwrap();
    let url = transport_test_server(|_| transport_test_response("200 OK", "", b"replacement")).await;
    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let cancel = Arc::new(AtomicBool::new(false));
    let err = download_to_file(&pool, &url, "", &out, 1, false, cancel, |_, _, _| {})
        .await
        .unwrap_err();
    drop(locked);

    assert!(matches!(err, TransportError::Io(_)));
    assert_eq!(fs::read(&out).unwrap(), b"previous output");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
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
    let dm = DownloadManager::new(pool.clone(), 2, false, 1);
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
    let dm = DownloadManager::new(pool, 2, false, 1);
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
    let dm = DownloadManager::new(pool, 2, false, 1);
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

#[cfg(windows)]
#[tokio::test]
async fn audio_upgrade_muxes_higher_quality_audio_without_reencoding() {
    use vdl_core::media_tools::{mux_video_audio, probe_video};
    let dir = TransportTestDir::new();
    let dir = &dir.0;
    let video = dir.join("clip.mp4");
    let low = dir.join("low.m4a");
    let high = dir.join("high.m4a");
    let main = dir.join("main.mp4");
    let comp = dir.join("comp.mp4");
    let alternate = dir.join("alternate.mp4");
    media_samples::video(&video, &[40; 30]);
    media_samples::video(&alternate, &[40; 15]);
    media_samples::audio(&low, 440.0, 12000);
    media_samples::audio(&high, 880.0, 24000);
    mux_video_audio(&video, &low, &main).unwrap();
    mux_video_audio(&alternate, &high, &comp).unwrap();
    let original = media_samples::packets(&main, false);
    let upgraded = media_samples::packets(&comp, false);
    let bytes = |packets: &[Vec<u8>]| packets.iter().map(Vec::len).sum::<usize>();
    assert!(bytes(&upgraded) > bytes(&original));
    let mut routes = std::collections::HashMap::new();
    routes.insert("/main.mp4".to_string(), fs::read(&main).unwrap());
    routes.insert("/comp.mp4".to_string(), fs::read(&comp).unwrap());
    let port = serve_bytes_map(Arc::new(routes)).await;

    let save_path = dir.join("upgraded.mp4");
    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let dm = DownloadManager::new(pool, 2, false, 1);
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

    let meta = probe_video(&save_path).unwrap();
    assert_eq!(
        (meta.width, meta.height, meta.nb_frames, meta.duration_ms),
        (160, 90, 30, 1200)
    );
    let actual = media_samples::packets(&save_path, false);
    assert!(actual == upgraded, "输出必须逐包保留高码率音轨");
    assert!(actual != original, "不得保留旧音轨或静默降级");
}

#[tokio::test]
async fn segmented_failure_never_poisons_caller_cancel_flag() {
    // 复现此前镜像 1 分段失败将共享 cancel 置 true 导致镜像 2 瞬间误报「下载已取消」的缺陷
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let total_len = (SEGMENT_MIN_SIZE as usize) + 256 * 1024;
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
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
                if range_line.contains("bytes=0-0") {
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/{total_len}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(b"x").await;
                    return;
                }
                // 分段体直接返回 503 触发分段失败
                let _ = sock
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            });
        }
    });

    let dir = std::env::temp_dir().join(format!("vdl_e2e_cancel_poison_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let out = dir.join("fail.bin");

    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let url = format!("http://127.0.0.1:{}/pkg.zip", addr.port());
    let caller_cancel = Arc::new(AtomicBool::new(false));
    let err = download_to_file(&pool, &url, "", &out, 4, true, caller_cancel.clone(), |_, _, _| {})
        .await
        .unwrap_err();
    assert!(!matches!(err, TransportError::Cancelled), "不应返回 Cancelled: {err}");
    assert!(
        !caller_cancel.load(Ordering::Relaxed),
        "stream_segmented 内部中止子协程绝不能污染调用方的 cancel 标志"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn segmented_cancel_leaves_zero_part_residue() {
    let total_len = (SEGMENT_MIN_SIZE as usize) + 512 * 1024;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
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
                if range_line.contains("bytes=0-0") {
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/{total_len}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(b"x").await;
                    return;
                }
                if let Some(spec) = range_line.split_once("bytes=").map(|x| x.1.trim()) {
                    if let Some((s_str, e_str)) = spec.split_once('-') {
                        let start: usize = s_str.parse().unwrap_or(0);
                        let end: usize = e_str.parse().unwrap_or(total_len - 1).min(total_len - 1);
                        let slice_len = end - start + 1;
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {slice_len}\r\nContent-Range: bytes {start}-{end}/{total_len}\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&vec![0x5a; 8192.min(slice_len)]).await;
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                }
            });
        }
    });

    let dir = std::env::temp_dir().join(format!("vdl_e2e_seg_cancel_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let out = dir.join("seg_cancel.mp4");
    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let url = format!("http://127.0.0.1:{}/video.mp4", addr.port());
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_cb = cancel.clone();

    let res = download_to_file(&pool, &url, "", &out, 4, true, cancel, move |got, _, _| {
        if got > 0 {
            cancel_cb.store(true, Ordering::Relaxed);
        }
    })
    .await;

    assert!(matches!(res, Err(TransportError::Cancelled)), "期望 Cancelled，实际: {res:?}");
    assert!(!out.exists(), "取消后不应残留目标文件");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "取消后不应残留 .part 文件");
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn single_stream_cancel_leaves_zero_part_residue() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 4194304\r\nConnection: close\r\n\r\n";
                if sock.write_all(hdr.as_bytes()).await.is_err() {
                    return;
                }
                for _ in 0..100 {
                    if sock.write_all(&vec![0xab; 16 * 1024]).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(60)).await;
                }
            });
        }
    });

    let dir = std::env::temp_dir().join(format!("vdl_e2e_single_cancel_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let out = dir.join("single_cancel.mp4");
    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let url = format!("http://127.0.0.1:{}/single.mp4", addr.port());
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_cb = cancel.clone();

    let res = download_to_file(&pool, &url, "", &out, 1, false, cancel, move |got, _, _| {
        if got > 0 {
            cancel_cb.store(true, Ordering::Relaxed);
        }
    })
    .await;

    assert!(matches!(res, Err(TransportError::Cancelled)), "期望 Cancelled，实际: {res:?}");
    assert!(!out.exists());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "取消后不应残留 .part 文件");
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dash_cancel_during_audio_download_leaves_zero_residue() {
    let audio_started = Arc::new(tokio::sync::Notify::new());
    let audio_started_srv = audio_started.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let notify = audio_started_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/video.mp4" {
                    let body = b"FAKE_DASH_VIDEO_STREAM";
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                } else {
                    let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 2097152\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&[0xcd; 2048]).await;
                    notify.notify_one();
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            });
        }
    });

    let dir = std::env::temp_dir().join(format!("vdl_e2e_dash_cancel_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let save_path = dir.join("dash_cancel.mp4");
    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let dm = DownloadManager::new(pool, 2, false, 1);
    let mut rx = dm.subscribe();
    let task = dm.enqueue(EnqueueRequest {
        name: "dash_cancel_test".into(),
        quality: "1080p".into(),
        save_path: save_path.clone(),
        cookie: String::new(),
        cover_url: String::new(),
        convert_to_gif: false,
        gif_path: None,
        plans: vec![DownloadCandidate {
            video_urls: vec![format!("http://127.0.0.1:{}/video.mp4", addr.port())],
            audio_urls: vec![format!("http://127.0.0.1:{}/audio.m4a", addr.port())],
            audio_upgrade_urls: vec![],
        }],
    });

    tokio::time::timeout(Duration::from_secs(5), audio_started.notified())
        .await
        .expect("应已进入伴随音频轨下载");
    tokio::time::sleep(Duration::from_millis(80)).await;
    dm.cancel(&task.task_id);

    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    let mut cancelled = false;
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            ev = rx.recv() => {
                if let Ok(t) = ev {
                    if t.task_id == task.task_id && matches!(t.status, TaskStatus::Cancelled) {
                        cancelled = true;
                        break;
                    }
                }
            }
        }
    }
    assert!(cancelled, "DASH 伴音阶段取消后任务应变为 Cancelled");
    let wait_clean = Instant::now();
    while wait_clean.elapsed() < Duration::from_secs(2) {
        let any_left = save_path.exists()
            || dir.join("dash_cancel.mp4.part").exists()
            || dir.join("dash_cancel.mp4.vpart").exists()
            || dir.join("dash_cancel.mp4.vpart.part").exists()
            || dir.join("dash_cancel.mp4.apart").exists()
            || dir.join("dash_cancel.mp4.apart.part").exists()
            || temp_mux_path(&save_path).exists();
        if !any_left {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!save_path.exists());
    assert!(!dir.join("dash_cancel.mp4.part").exists());
    assert!(!dir.join("dash_cancel.mp4.vpart").exists());
    assert!(!dir.join("dash_cancel.mp4.vpart.part").exists());
    assert!(!dir.join("dash_cancel.mp4.apart").exists());
    assert!(!dir.join("dash_cancel.mp4.apart.part").exists());
    assert!(!temp_mux_path(&save_path).exists());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cross_port_redirect_preserves_explicit_referer_without_403() {
    // 复现 B 站 upos-* 302 跳转第三方边缘域名后，reqwest 默认 referer(true) 覆盖 Referer 引发 HTTP 403 的缺陷
    let edge_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let edge_port = edge_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = edge_listener.accept().await {
            tokio::spawn(async move {
                let mut b = [0u8; 2048];
                let Ok(n) = s.read(&mut b).await else {
                    return;
                };
                let req = String::from_utf8_lossy(&b[..n]);
                let referer = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("referer:"))
                    .and_then(|l| l.split_once(':').map(|x| x.1.trim()))
                    .unwrap_or("");
                if !referer.starts_with("https://") || referer.contains("127.0.0.1") {
                    let _ = s
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                let body = b"REDIRECT_REFERER_OK";
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(hdr.as_bytes()).await;
                let _ = s.write_all(body).await;
            });
        }
    });

    let cdn_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cdn_port = cdn_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = cdn_listener.accept().await {
            tokio::spawn(async move {
                let mut b = [0u8; 1024];
                let _ = s.read(&mut b).await;
                let hdr = format!(
                    "HTTP/1.1 302 Moved Temporarily\r\nLocation: http://127.0.0.1:{edge_port}/stream.mp4\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(hdr.as_bytes()).await;
            });
        }
    });

    let origin_url = format!("http://127.0.0.1:{cdn_port}/upgcxcode/demo.m4s");
    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));

    // 1. 验证 MediaProxyServer 预览代理路径保留原始 Referer
    let proxy_srv = MediaProxyServer::start(pool.isolated_fork()).await.unwrap();
    let media_url = proxy_srv.register(vec![origin_url.clone()], "", "video/mp4");
    let cli = reqwest::Client::builder().no_proxy().build().unwrap();
    let resp = cli.get(&media_url).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.text().await.unwrap(), "REDIRECT_REFERER_OK");

    // 2. 验证 download_to_file 下载路径保留原始 Referer
    let dir = std::env::temp_dir().join(format!("vdl_e2e_302_ref_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let out = dir.join("ok.mp4");
    let cancel = Arc::new(AtomicBool::new(false));
    let n = download_to_file(&pool, &origin_url, "", &out, 2, false, cancel, |_, _, _| {})
        .await
        .expect("跨源 302 重定向不应丢弃显式 Referer 导致 403");
    assert_eq!(n, 19);
    assert_eq!(fs::read(&out).unwrap(), b"REDIRECT_REFERER_OK");
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn media_proxy_switches_promptly_after_upstream_timeout() {
    let hung_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hung_port = hung_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = hung_listener.accept().await {
            tokio::spawn(async move {
                let mut b = [0u8; 512];
                let _ = s.read(&mut b).await;
                tokio::time::sleep(Duration::from_secs(15)).await;
            });
        }
    });

    let ok_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ok_port = ok_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = ok_listener.accept().await {
            tokio::spawn(async move {
                let mut b = [0u8; 512];
                let _ = s.read(&mut b).await;
                let hdr = "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 14\r\nConnection: close\r\n\r\nFAST_BACKUP_OK";
                let _ = s.write_all(hdr.as_bytes()).await;
            });
        }
    });

    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let proxy_srv = MediaProxyServer::start(pool).await.unwrap();
    let media_url = proxy_srv.register(
        vec![
            format!("http://127.0.0.1:{hung_port}/hung.mp4"),
            format!("http://127.0.0.1:{ok_port}/ok.mp4"),
        ],
        "",
        "video/mp4",
    );

    let t0 = Instant::now();
    let cli = reqwest::Client::builder().no_proxy().build().unwrap();
    let resp = cli.get(&media_url).send().await.unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.text().await.unwrap(), "FAST_BACKUP_OK");
    assert!(
        elapsed < Duration::from_secs(9),
        "挂起节点超时后应立即切换备选源，不应耗时 {elapsed:?}"
    );
}

#[tokio::test]
async fn media_proxy_requires_per_process_token() {
    let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
    let proxy = MediaProxyServer::start(pool).await.unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for path in ["/media/1", "/local/1"] {
        let resp = client
            .get(format!("{}{path}", proxy.base_url()))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 403);
    }
}
