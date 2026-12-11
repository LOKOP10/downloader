//! 本地零拷贝异步 HTTP Range 媒体代理（远程 PCDN 自动故障转移 + 本地视频/漫画文件 Range 极速直读）。
use crate::http_pool::HttpPool;
use bytes::Bytes;
use futures_util::StreamExt;
use http::{header, Method, Request, Response, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use reqwest::header::RANGE;
use std::collections::HashMap;
use std::convert::Infallible;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

type RespBody = BoxBody<Bytes, Infallible>;

mod stream_compat {
    use futures_util::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::sync::mpsc::Receiver;

    pub struct ReceiverStream<T>(pub Receiver<T>);

    impl<T> Stream for ReceiverStream<T> {
        type Item = T;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.0.poll_recv(cx)
        }
    }
}

#[derive(Clone)]
struct MediaEntry {
    candidates: Vec<String>,
    cookie: String,
    content_type: String,
}

#[derive(Clone)]
pub struct MediaProxyServer {
    addr: SocketAddr,
    pool: HttpPool,
    registry: Arc<RwLock<HashMap<String, MediaEntry>>>,
    local_registry: Arc<RwLock<HashMap<String, PathBuf>>>,
    next_id: Arc<std::sync::atomic::AtomicU64>,
}

fn empty_or_text(status: StatusCode, msg: &'static str) -> Response<RespBody> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Full::new(Bytes::from_static(msg.as_bytes())).boxed())
        .unwrap()
}

impl MediaProxyServer {
    pub async fn start(pool: HttpPool) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = Self {
            addr,
            pool,
            registry: Arc::new(RwLock::new(HashMap::new())),
            local_registry: Arc::new(RwLock::new(HashMap::new())),
            next_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        };

        let srv_clone = server.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let srv = srv_clone.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req| {
                        let srv = srv.clone();
                        async move { Ok::<_, Infallible>(srv.handle_request(req).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, svc)
                        .await;
                });
            }
        });

        Ok(server)
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }

    pub fn register(
        &self,
        candidates: Vec<String>,
        cookie: &str,
        content_type: &str,
    ) -> String {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .to_string();
        let entry = MediaEntry {
            candidates: candidates.into_iter().filter(|u| !u.is_empty()).collect(),
            cookie: cookie.to_string(),
            content_type: content_type.to_string(),
        };
        self.registry
            .write()
            .expect("proxy registry lock")
            .insert(id.clone(), entry);
        format!("{}/media/{id}", self.base_url())
    }

    /// 登记允许通过本地 HTTP Range 访问的已授权本地视频/封面/漫画文件，返回回环 URL。
    pub fn register_local_file(&self, path: PathBuf) -> String {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .to_string();
        self.local_registry
            .write()
            .expect("local registry lock")
            .insert(id.clone(), path);
        format!("{}/local/{id}", self.base_url())
    }

    async fn handle_request(&self, req: Request<Incoming>) -> Response<RespBody> {
        if req.method() == Method::OPTIONS {
            return Response::builder()
                .status(StatusCode::NO_CONTENT)
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .header(header::ACCESS_CONTROL_ALLOW_METHODS, "GET, HEAD, OPTIONS")
                .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "Range")
                .body(Full::new(Bytes::new()).boxed())
                .unwrap();
        }
        let is_head = req.method() == Method::HEAD;
        let path = req.uri().path();
        if let Some(id) = path.strip_prefix("/media/") {
            let entry = self
                .registry
                .read()
                .expect("proxy registry lock")
                .get(id)
                .cloned();
            let Some(entry) = entry else {
                return empty_or_text(StatusCode::NOT_FOUND, "Not Found");
            };
            return self.serve_remote(req, entry, is_head).await;
        }
        if let Some(id) = path.strip_prefix("/local/") {
            let local_path = self
                .local_registry
                .read()
                .expect("local registry lock")
                .get(id)
                .cloned();
            let Some(local_path) = local_path else {
                return empty_or_text(StatusCode::NOT_FOUND, "Not Found");
            };
            return serve_local_file(req, local_path, is_head).await;
        }
        empty_or_text(StatusCode::NOT_FOUND, "Not Found")
    }

    async fn serve_remote(
        &self,
        req: Request<Incoming>,
        entry: MediaEntry,
        is_head: bool,
    ) -> Response<RespBody> {
        let range_hdr = req
            .headers()
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let ordered = self.pool.health.sort_candidates(entry.candidates);
        if ordered.is_empty() {
            return empty_or_text(StatusCode::BAD_GATEWAY, "No upstream candidate");
        }

        for cand in ordered {
            let host = crate::domain::host_of(&cand);
            let mut connected_upstream = None;
            let mut fail_reason: Option<String> = None;
            for attempt in 0..2 {
                let Ok(client) = self.pool.client_for(&cand) else {
                    fail_reason = Some("创建 HTTP 客户端失败".into());
                    break;
                };
                let mut headers = HttpPool::media_headers(&cand, &entry.cookie);
                if let Some(r) = &range_hdr {
                    if let Ok(v) = r.parse() {
                        headers.insert(RANGE, v);
                    }
                }
                let req_fut = if is_head {
                    client.head(&cand).headers(headers.clone()).send()
                } else {
                    client.get(&cand).headers(headers.clone()).send()
                };
                let mut resp = match tokio::time::timeout(std::time::Duration::from_secs(6), req_fut)
                    .await
                {
                    Ok(Ok(r)) => r,
                    Ok(Err(e)) => {
                        fail_reason = Some(format!("连接异常: {e}"));
                        if attempt == 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                            continue;
                        }
                        break;
                    }
                    Err(_) => {
                        // 超时不重复重试同一挂起节点，立即切下一备选源
                        fail_reason = Some("首包响应超时 (>6s)".into());
                        break;
                    }
                };

                if is_head
                    && matches!(
                        resp.status(),
                        StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
                    )
                {
                    if let Ok(Ok(get_resp)) = tokio::time::timeout(
                        std::time::Duration::from_secs(6),
                        client.get(&cand).headers(headers).send(),
                    )
                    .await
                    {
                        resp = get_resp;
                    }
                }

                let status = resp.status();
                if status.as_u16() >= 500 && attempt == 0 {
                    fail_reason = Some(format!("HTTP {}", status.as_u16()));
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    continue;
                }
                if status.as_u16() >= 400 {
                    fail_reason = Some(format!("HTTP {}", status.as_u16()));
                    break;
                }
                if let Some(ct) = resp
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                {
                    if ct.to_ascii_lowercase().contains("text/html") {
                        fail_reason = Some(format!("异常响应类型 {ct}"));
                        break;
                    }
                }
                connected_upstream = Some(resp);
                break;
            }

            let Some(upstream) = connected_upstream else {
                crate::applog::warn(
                    "proxy",
                    format!(
                        "预览节点不可用 ({host})，切换备选源: {}",
                        fail_reason.as_deref().unwrap_or("未知错误")
                    ),
                );
                self.pool.health.report_bad(&cand);
                continue;
            };

            let status = upstream.status();
            self.pool.health.report_good(&cand);

            let mut builder = Response::builder()
                .status(StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK))
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .header(header::ACCEPT_RANGES, "bytes");

            if let Some(cl) = upstream.headers().get(header::CONTENT_LENGTH) {
                builder = builder.header(header::CONTENT_LENGTH, cl.as_bytes());
            }
            if let Some(cr) = upstream.headers().get(header::CONTENT_RANGE) {
                builder = builder.header(header::CONTENT_RANGE, cr.as_bytes());
            }
            let ct = upstream
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if entry.content_type.is_empty() {
                        "video/mp4"
                    } else {
                        &entry.content_type
                    }
                });
            builder = builder.header(header::CONTENT_TYPE, ct);

            if is_head {
                return builder.body(Full::new(Bytes::new()).boxed()).unwrap();
            }

            let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, Infallible>>(16);
            let pool = self.pool.clone();
            let cand_ok = cand.clone();
            tokio::spawn(async move {
                let mut stream = upstream.bytes_stream();
                loop {
                    tokio::select! {
                        _ = tx.closed() => break,
                        item = stream.next() => {
                            let Some(item) = item else {
                                break;
                            };
                            match item {
                                Ok(bytes) => {
                                    if tx.send(Ok(Frame::data(bytes))).await.is_err() {
                                        break;
                                    }
                                }
                                Err(_) => {
                                    pool.health.report_bad(&cand_ok);
                                    break;
                                }
                            }
                        }
                    }
                }
            });

            return builder
                .body(BodyExt::boxed(StreamBody::new(
                    stream_compat::ReceiverStream(rx),
                )))
                .unwrap();
        }

        crate::applog::error("proxy", "预览所有候选上游均不可用，返回 502");
        empty_or_text(StatusCode::BAD_GATEWAY, "Upstream unavailable")
    }
}

fn guess_mime(path: &PathBuf) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => "application/octet-stream",
    }
}

async fn serve_local_file(
    req: Request<Incoming>,
    path: PathBuf,
    is_head: bool,
) -> Response<RespBody> {
    let Ok(meta) = fs::metadata(&path) else {
        return empty_or_text(StatusCode::NOT_FOUND, "File not found");
    };
    let len = meta.len();
    let mime = guess_mime(&path);
    let range_hdr = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let (start, end, is_partial) = match range_hdr.and_then(|r| parse_byte_range(&r, len)) {
        Some((s, e)) => (s, e, true),
        None => (0, len.saturating_sub(1), false),
    };

    let mut file = match File::open(&path) {
        Ok(f) => f,
        Err(_) => return empty_or_text(StatusCode::INTERNAL_SERVER_ERROR, "Open failed"),
    };
    if len == 0 {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::CONTENT_LENGTH, "0")
            .body(Full::new(Bytes::new()).boxed())
            .unwrap();
    }
    if file.seek(SeekFrom::Start(start)).is_err() {
        return empty_or_text(StatusCode::RANGE_NOT_SATISFIABLE, "Seek failed");
    }

    let total_to_send = end - start + 1;
    let status = if is_partial {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CONTENT_LENGTH, total_to_send.to_string());
    if is_partial {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
    }
    if is_head {
        return builder.body(Full::new(Bytes::new()).boxed()).unwrap();
    }

    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, Infallible>>(8);
    tokio::task::spawn_blocking(move || {
        let mut remaining = total_to_send;
        let mut buf = vec![0u8; 256 * 1024];
        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            let Ok(n) = file.read(&mut buf[..to_read]) else {
                break;
            };
            if n == 0 {
                break;
            }
            remaining -= n as u64;
            if tx
                .blocking_send(Ok(Frame::data(Bytes::copy_from_slice(&buf[..n]))))
                .is_err()
            {
                break;
            }
        }
    });

    builder
        .body(BodyExt::boxed(StreamBody::new(
            stream_compat::ReceiverStream(rx),
        )))
        .unwrap()
}

fn parse_byte_range(hdr: &str, total: u64) -> Option<(u64, u64)> {
    let spec = hdr.strip_prefix("bytes=")?.split(',').next()?.trim();
    let (s_str, e_str) = spec.split_once('-')?;
    if total == 0 {
        return None;
    }
    if s_str.is_empty() {
        let suffix = e_str.parse::<u64>().ok()?.min(total);
        return Some((total - suffix, total - 1));
    }
    let start = s_str.parse::<u64>().ok()?;
    if start >= total {
        return None;
    }
    let end = if e_str.is_empty() {
        total - 1
    } else {
        e_str.parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}
