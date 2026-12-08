//! 真实本地 TCP HTTP 服务器集成测试：验证多连接分段下载、Win32 seek_write 完整性与代理故障切换。
use std::fs;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use vdl_core::http_pool::HttpPool;
use vdl_core::media_proxy::MediaProxyServer;
use vdl_core::models::{DownloadedIndex, VideoInfo};
use vdl_core::proxy::{ProxyManager, ProxyMode};
use vdl_core::transport::{download_to_file, SEGMENT_MIN_SIZE};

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
