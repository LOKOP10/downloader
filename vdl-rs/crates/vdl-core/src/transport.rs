//! 高性能无锁并发分段传输引擎（Win32 `seek_write` + Range 探测 + 慢块重排 + 签名校验）。
use crate::http_pool::{AccessRestriction, HttpPool};
use chrono::NaiveDateTime;
use futures_util::StreamExt;
use reqwest::header::{
    HeaderMap, ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE,
    RANGE,
};
use reqwest::{Client, StatusCode};
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::task::JoinSet;

pub const CHUNK_BUF: usize = 256 * 1024;
pub const SEGMENT_MIN_SIZE: u64 = 2 * 1024 * 1024;
pub const SEGMENT_CHUNK_MIN: u64 = 1024 * 1024;
pub const SEGMENT_CHUNK_MAX: u64 = 4 * 1024 * 1024;
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
pub const READ_TIMEOUT: Duration = Duration::from_secs(20);
pub const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(12);
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
pub const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(120);
pub const SIGNED_URL_TTL_SECS: i64 = 30 * 60;
pub const CHUNK_SLOW_AFTER: f64 = 8.0;
pub const CHUNK_SLOW_RATIO: f64 = 0.30;
pub const CHUNK_MIN_REMAINING_TIME: f64 = 4.0;
pub const CHUNK_MAX_ATTEMPTS: u32 = 4;

pub const TEMP_PATH_SUFFIXES: &[&str] = &[
    "",
    ".part",
    ".vpart",
    ".apart",
    ".mpart",
    ".vpart.part",
    ".apart.part",
    ".mpart.part",
    ".part.meta",
    ".vpart.meta",
    ".apart.meta",
    ".mpart.meta",
];

/// 为合并阶段的临时文件构造保留目标容器扩展名的路径（如 `foo.mp4` -> `foo.mp4.mpart.mp4`），
/// 保持临时文件扩展名一致，并与最终成品分离，方便在取消后清理。
pub fn temp_mux_path(dst: &Path) -> PathBuf {
    match dst
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
    {
        Some(ext) => PathBuf::from(format!("{}.mpart.{ext}", dst.display())),
        None => PathBuf::from(format!("{}.mpart", dst.display())),
    }
}

/// 清理目标文件同前缀的旧版下载碎片与合并临时文件。
/// 单次传输的独占 `.part` 文件由持有者在退出时清理。
pub fn cleanup_temp_artifacts(target: &Path) {
    let base = target.to_string_lossy();
    for suffix in TEMP_PATH_SUFFIXES.iter().skip(1) {
        let p = PathBuf::from(format!("{base}{suffix}"));
        let _ = fs::remove_file(p);
    }
    let mux = temp_mux_path(target);
    let _ = fs::remove_file(&mux);
    let _ = fs::remove_file(PathBuf::from(format!("{}.part", mux.display())));
}

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("下载已取消")]
    Cancelled,
    #[error("链接时效签名已过期，请重新解析")]
    SignedUrlExpired,
    #[error("上游请求受限（HTTP 429），请稍后再试")]
    RateLimited,
    #[error("上游拒绝或暂停服务（HTTP {0}），已停止自动重试")]
    UpstreamDeclined(u16),
    #[error("上游要求身份验证或安全验证: {0}")]
    VerificationRequired(String),
    #[error("路径被同名文件夹占用: {0}")]
    PathOccupiedByDir(String),
    #[error("权限或路径错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("网络请求失败: {0}")]
    Http(#[from] reqwest::Error),
    #[error("上游返回无效内容: {0}")]
    InvalidContent(String),
    #[error("下载未完整 ({got}/{expected} 字节)")]
    Incomplete { got: u64, expected: u64 },
}

impl TransportError {
    pub fn stops_automatic_retries(&self) -> bool {
        matches!(self, Self::RateLimited | Self::VerificationRequired(_) | Self::UpstreamDeclined(_))
    }
}

pub fn prepare_target_path(save_path: &Path) -> Result<PathBuf, TransportError> {
    let abs = if save_path.is_absolute() {
        save_path.to_path_buf()
    } else {
        std::env::current_dir()?.join(save_path)
    };
    if let Some(parent) = abs.parent() {
        if !parent.as_os_str().is_empty() && !parent.is_dir() {
            fs::create_dir_all(parent)?;
        }
    }
    let abs_str = abs.to_string_lossy();
    for suffix in TEMP_PATH_SUFFIXES {
        let probe = PathBuf::from(format!("{abs_str}{suffix}"));
        if probe.is_dir() {
            return Err(TransportError::PathOccupiedByDir(
                probe.to_string_lossy().into_owned(),
            ));
        }
    }
    let mux_probe = temp_mux_path(&abs);
    if mux_probe.is_dir() {
        return Err(TransportError::PathOccupiedByDir(
            mux_probe.to_string_lossy().into_owned(),
        ));
    }
    Ok(abs)
}

pub fn signed_url_issued_at(raw_url: &str) -> Option<i64> {
    for sep in ["?l=", "&l="] {
        if let Some(pos) = raw_url.find(sep) {
            let tail = &raw_url[pos + sep.len()..];
            if tail.len() >= 14 && tail[..14].chars().all(|c| c.is_ascii_digit()) {
                if let Ok(dt) = NaiveDateTime::parse_from_str(&tail[..14], "%Y%m%d%H%M%S") {
                    // 签发字段通常为本地墙上时钟，这里按 UTC 与本地偏移保守对齐仅比较差值或跳过极端偏差
                    let now_secs = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    let parsed = dt.and_utc().timestamp() - 8 * 3600;
                    // 若时间接近当前时代才采用
                    if (now_secs - parsed).abs() < 365 * 86400 {
                        return Some(parsed);
                    }
                }
            }
        }
    }
    None
}

pub fn signed_url_expired(raw_url: &str) -> bool {
    let Some(issued) = signed_url_issued_at(raw_url) else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (now - issued) > SIGNED_URL_TTL_SECS
}

pub fn content_range_total(header_val: &str) -> u64 {
    let Some((_, tail)) = header_val.rsplit_once('/') else {
        return 0;
    };
    tail.trim().parse::<u64>().unwrap_or(0)
}

fn parse_http_decimal(text: &str) -> Option<u64> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn response_range_total(headers: &HeaderMap, start: u64, end: u64) -> Option<u64> {
    let mut values = headers.get_all(CONTENT_RANGE).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let (unit, rest) = value.trim().split_once(' ')?;
    let (range, total) = rest.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let total = parse_http_decimal(total)?;
    if !unit.eq_ignore_ascii_case("bytes")
        || parse_http_decimal(first)? != start
        || parse_http_decimal(last)? != end
        || end >= total
    {
        return None;
    }
    if headers.get_all(CONTENT_ENCODING).iter().any(|value| {
        !value.to_str().is_ok_and(|encoding| encoding.eq_ignore_ascii_case("identity"))
    }) || headers.get(CONTENT_TYPE).and_then(|value| value.to_str().ok()).is_some_and(|value| {
        value.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("multipart/byteranges")
    }) {
        return None;
    }
    if let Some(length) = headers.get(CONTENT_LENGTH) {
        if parse_http_decimal(length.to_str().ok()?)? != end - start + 1 {
            return None;
        }
    }
    Some(total)
}

fn check_upstream_access(status: StatusCode, headers: &HeaderMap) -> Result<(), TransportError> {
    match AccessRestriction::from_http(status, headers) {
        None => Ok(()),
        Some(AccessRestriction::RateLimited) if status == StatusCode::TOO_MANY_REQUESTS => {
            Err(TransportError::RateLimited)
        }
        Some(AccessRestriction::LoginRequired) => {
            Err(TransportError::VerificationRequired(format!("HTTP {}", status.as_u16())))
        }
        Some(AccessRestriction::VerificationRequired) => {
            Err(TransportError::VerificationRequired("安全验证页".into()))
        }
        Some(AccessRestriction::AccessDenied | AccessRestriction::RateLimited) => {
            Err(TransportError::UpstreamDeclined(status.as_u16()))
        }
    }
}

pub fn should_reconnect_slow_chunk(
    got: u64,
    length: u64,
    elapsed_secs: f64,
    best_bps: f64,
    budget_available: bool,
) -> bool {
    if !budget_available || got == 0 || got >= length || elapsed_secs < CHUNK_SLOW_AFTER || best_bps <= 0.0 {
        return false;
    }
    let rate = got as f64 / elapsed_secs;
    let remaining = (length - got) as f64 / rate;
    rate < best_bps * CHUNK_SLOW_RATIO && remaining > CHUNK_MIN_REMAINING_TIME
}

#[derive(Debug, Clone, Copy)]
pub struct ProbeResult {
    pub total: u64,
    pub supports_range: bool,
}

enum WaitOutcome<T> {
    Ready(T),
    TimedOut,
}

/// 带超时与高频取消检查的统一异步等待器，防止阻塞在代理/CDN 等待时无法秒级中断。
async fn await_with_cancel<T, F>(
    timeout: Duration,
    cancel: &AtomicBool,
    fut: F,
) -> Result<WaitOutcome<T>, TransportError>
where
    F: std::future::Future<Output = T>,
{
    if cancel.load(Ordering::Relaxed) {
        return Err(TransportError::Cancelled);
    }
    let deadline = tokio::time::Instant::now() + timeout;
    tokio::pin!(fut);
    let mut ticker = tokio::time::interval(CANCEL_POLL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    loop {
        tokio::select! {
            biased;
            res = &mut fut => return Ok(WaitOutcome::Ready(res)),
            _ = tokio::time::sleep_until(deadline) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(TransportError::Cancelled);
                }
                return Ok(WaitOutcome::TimedOut);
            }
            _ = ticker.tick() => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(TransportError::Cancelled);
                }
            }
        }
    }
}

async fn probe_once(
    pool: &HttpPool,
    client: &Client,
    url: &str,
    cookie: &str,
    cancel: &AtomicBool,
) -> Result<ProbeResult, TransportError> {
    let mut headers = HttpPool::media_headers(url, cookie);
    headers.insert(ACCEPT_ENCODING, "identity".parse().unwrap());
    headers.insert(RANGE, "bytes=0-0".parse().unwrap());
    let resp = match await_with_cancel(PROBE_TIMEOUT, cancel, client.get(url).headers(headers).send()).await? {
        WaitOutcome::Ready(r) => r.map_err(|e| {
            pool.health.report_bad(url);
            TransportError::Http(e)
        })?,
        WaitOutcome::TimedOut => {
            pool.health.report_bad(url);
            return Err(TransportError::InvalidContent("探测响应超时".to_string()));
        }
    };

    check_upstream_access(resp.status(), resp.headers())?;
    if resp.status() == StatusCode::PARTIAL_CONTENT {
        let total = response_range_total(resp.headers(), 0, 0).unwrap_or(0);
        pool.health.report_good(url);
        return Ok(ProbeResult {
            total,
            supports_range: total > 0,
        });
    }
    if resp.status().is_success() {
        let total = resp
            .headers()
            .get("Content-Length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        pool.health.report_good(url);
        return Ok(ProbeResult {
            total,
            supports_range: false,
        });
    }
    if resp.status().is_server_error() {
        pool.health.report_bad(url);
    }
    Err(TransportError::InvalidContent(format!(
        "HTTP {}",
        resp.status().as_u16()
    )))
}

pub async fn probe_total_with_cancel(
    pool: &HttpPool,
    url: &str,
    cookie: &str,
    cancel: &AtomicBool,
) -> Result<ProbeResult, TransportError> {
    let client = pool.client_for(url)?;
    match probe_once(pool, &client, url, cookie, cancel).await {
        Ok(res) => Ok(res),
        Err(err) if matches!(&err, TransportError::Cancelled) || err.stops_automatic_retries() => Err(err),
        Err(first_err) => {
            // 默认池（可能复用 H2 预览/挂起通道）遇瞬时错/超时后，自动切换独立 HTTP/1.1 通道兜底探测一次。
            let h1_client = pool.http1_client_for(url)?;
            match probe_once(pool, &h1_client, url, cookie, cancel).await {
                Ok(res) => Ok(res),
                Err(err) if matches!(&err, TransportError::Cancelled) || err.stops_automatic_retries() => Err(err),
                Err(_) => Err(first_err),
            }
        }
    }
}

pub async fn probe_total(
    pool: &HttpPool,
    url: &str,
    cookie: &str,
) -> Result<ProbeResult, TransportError> {
    let no_cancel = AtomicBool::new(false);
    probe_total_with_cancel(pool, url, cookie, &no_cancel).await
}

#[derive(Debug, Clone, Copy)]
struct SegmentChunk {
    start: u64,
    end: u64, // inclusive
    attempts: u32,
}

enum SegmentOutcome {
    Complete,
    RangeMismatch,
}

struct PartFile {
    // 先关闭文件句柄，再运行路径清理守卫。
    file: File,
    guard: PartPathGuard,
}

struct PartPathGuard {
    path: PathBuf,
    committed: bool,
}

impl Drop for PartPathGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl PartFile {
    fn create(target: &Path) -> io::Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        loop {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = target.with_file_name(format!(".vdl-{pid:x}-{timestamp:x}-{id:x}.part"));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        file,
                        guard: PartPathGuard { path, committed: false },
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }

    fn commit(self, target: &Path) -> io::Result<()> {
        let Self { file, mut guard } = self;
        drop(file);
        fs::rename(&guard.path, target)?;
        guard.committed = true;
        Ok(())
    }
}

pub async fn download_to_file<F>(
    pool: &HttpPool,
    url: &str,
    cookie: &str,
    target_path: &Path,
    connections: usize,
    segment_enabled: bool,
    cancel: Arc<AtomicBool>,
    on_progress: F,
) -> Result<u64, TransportError>
where
    F: Fn(u64, u64, f64) + Send + Sync + 'static,
{
    if cancel.load(Ordering::Relaxed) {
        return Err(TransportError::Cancelled);
    }
    if signed_url_expired(url) {
        return Err(TransportError::SignedUrlExpired);
    }
    let clean_target = prepare_target_path(target_path)?;

    let conns = connections.clamp(1, 32);
    let probe = if segment_enabled && conns > 1 {
        match probe_total_with_cancel(pool, url, cookie, &cancel).await {
            Ok(p) => p,
            Err(err) if matches!(&err, TransportError::Cancelled) || err.stops_automatic_retries() => return Err(err),
            Err(_) => ProbeResult {
                total: 0,
                supports_range: false,
            },
        }
    } else {
        ProbeResult {
            total: 0,
            supports_range: false,
        }
    };

    let part = Arc::new(PartFile::create(&clean_target)?);
    let progress_cb: Arc<dyn Fn(u64, u64, f64) + Send + Sync> = Arc::new(on_progress);
    let use_segments = segment_enabled && conns > 1 && probe.supports_range && probe.total >= SEGMENT_MIN_SIZE;
    let total_written = if use_segments
        && matches!(
            stream_segmented(
                pool,
                url,
                cookie,
                &part,
                probe.total,
                conns,
                cancel.clone(),
                progress_cb.clone(),
            )
            .await?,
            SegmentOutcome::Complete
        )
    {
        probe.total
    } else {
        stream_single(
            pool,
            url,
            cookie,
            &part.file,
            probe.total,
            cancel.clone(),
            progress_cb,
        )
        .await?
    };

    if cancel.load(Ordering::Relaxed) {
        return Err(TransportError::Cancelled);
    }
    Arc::into_inner(part)
        .ok_or_else(|| io::Error::other("分段写盘尚未结束"))?
        .commit(&clean_target)?;
    Ok(total_written)
}

fn validate_media_headers(headers: &HeaderMap) -> Result<(), TransportError> {
    if let Some(ct) = headers.get("Content-Type").and_then(|v| v.to_str().ok()) {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("text/html") || lower.contains("application/json") {
            return Err(TransportError::InvalidContent(format!(
                "疑似风控/错误页 Content-Type: {ct}"
            )));
        }
    }
    Ok(())
}

async fn stream_single_once(
    pool: &HttpPool,
    client: &Client,
    url: &str,
    cookie: &str,
    file: &File,
    known_total: u64,
    cancel: &AtomicBool,
    progress_cb: &Arc<dyn Fn(u64, u64, f64) + Send + Sync>,
) -> Result<u64, TransportError> {
    let headers = HttpPool::media_headers(url, cookie);
    let resp = match await_with_cancel(
        CONNECT_TIMEOUT + FIRST_BYTE_TIMEOUT,
        cancel,
        client.get(url).headers(headers).send(),
    )
    .await?
    {
        WaitOutcome::Ready(r) => r.map_err(|e| {
            pool.health.report_bad(url);
            TransportError::Http(e)
        })?,
        WaitOutcome::TimedOut => {
            pool.health.report_bad(url);
            return Err(TransportError::InvalidContent("下载建连超时".to_string()));
        }
    };

    check_upstream_access(resp.status(), resp.headers())?;
    if !resp.status().is_success() || resp.status() == StatusCode::PARTIAL_CONTENT {
        pool.health.report_bad(url);
        return Err(TransportError::InvalidContent(format!(
            "HTTP {}",
            resp.status().as_u16()
        )));
    }
    if resp.headers().contains_key(CONTENT_RANGE) {
        return Err(TransportError::InvalidContent(format!(
            "HTTP {} 返回了未请求的 Content-Range",
            resp.status().as_u16()
        )));
    }
    validate_media_headers(resp.headers())?;
    let expected = resp
        .headers()
        .get("Content-Length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(known_total);

    if expected > 0 {
        progress_cb(0, expected, 0.0);
    }

    // 回退和单流重试都从本次传输的空文件开始。
    let mut file = file;
    file.set_len(0)?;
    file.rewind()?;
    let mut stream = resp.bytes_stream();
    let mut got: u64 = 0;
    let started = Instant::now();
    let mut last_tick = Instant::now();

    loop {
        let timeout = if got == 0 { FIRST_BYTE_TIMEOUT } else { READ_TIMEOUT };
        let next_item = match await_with_cancel(timeout, cancel, stream.next()).await? {
            WaitOutcome::Ready(item) => item,
            WaitOutcome::TimedOut => {
                pool.health.report_bad(url);
                return Err(TransportError::InvalidContent("读取流超时".to_string()));
            }
        };
        let Some(chunk_res) = next_item else {
            break;
        };
        if cancel.load(Ordering::Relaxed) {
            return Err(TransportError::Cancelled);
        }
        let chunk = chunk_res.map_err(|e| {
            if cancel.load(Ordering::Relaxed) {
                return TransportError::Cancelled;
            }
            pool.health.report_bad(url);
            TransportError::Http(e)
        })?;
        file.write_all(&chunk)?;
        got += chunk.len() as u64;
        if last_tick.elapsed() >= Duration::from_millis(80) {
            let secs = started.elapsed().as_secs_f64().max(0.001);
            progress_cb(got, expected, got as f64 / secs);
            last_tick = Instant::now();
        }
    }
    file.flush()?;
    if expected > 0 && got < expected {
        return Err(TransportError::Incomplete { got, expected });
    }
    let secs = started.elapsed().as_secs_f64().max(0.001);
    progress_cb(got, expected.max(got), got as f64 / secs);
    pool.health.report_good(url);
    Ok(got)
}

async fn stream_single(
    pool: &HttpPool,
    url: &str,
    cookie: &str,
    file: &File,
    known_total: u64,
    cancel: Arc<AtomicBool>,
    progress_cb: Arc<dyn Fn(u64, u64, f64) + Send + Sync>,
) -> Result<u64, TransportError> {
    let default_client = pool.client_for(url)?;
    match stream_single_once(
        pool,
        &default_client,
        url,
        cookie,
        file,
        known_total,
        &cancel,
        &progress_cb,
    )
    .await
    {
        Ok(got) => Ok(got),
        Err(err) if matches!(&err, TransportError::Cancelled) || err.stops_automatic_retries() => Err(err),
        Err(first_err) => {
            if cancel.load(Ordering::Relaxed) {
                return Err(TransportError::Cancelled);
            }
            // 非 HTTP 业务状态/风控错误时，自动切独立 HTTP/1.1 连接通道重试一次
            let is_non_retryable = matches!(
                &first_err,
                TransportError::InvalidContent(m)
                    if m.starts_with("HTTP ") || m.starts_with("疑似风控")
            ) || matches!(first_err, TransportError::Io(_));
            if is_non_retryable {
                return Err(first_err);
            }
            let h1_client = pool.http1_client_for(url)?;
            stream_single_once(
                pool,
                &h1_client,
                url,
                cookie,
                file,
                known_total,
                &cancel,
                &progress_cb,
            )
            .await
        }
    }
}

fn requeue_if_budget(
    queue: &Mutex<VecDeque<SegmentChunk>>,
    start: u64,
    end: u64,
    attempts: u32,
) -> bool {
    if attempts + 1 >= CHUNK_MAX_ATTEMPTS || start > end {
        return false;
    }
    queue.lock().unwrap().push_front(SegmentChunk {
        start,
        end,
        attempts: attempts + 1,
    });
    true
}

#[cfg(windows)]
fn write_at(file: &File, offset: u64, data: &[u8]) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut written = 0usize;
    while written < data.len() {
        let n = file.seek_write(&data[written..], offset + written as u64)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "seek_write returned 0",
            ));
        }
        written += n;
    }
    Ok(())
}

#[cfg(not(windows))]
fn write_at(file: &File, offset: u64, data: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(data, offset)
}

async fn stream_segmented(
    pool: &HttpPool,
    url: &str,
    cookie: &str,
    part: &Arc<PartFile>,
    total: u64,
    connections: usize,
    cancel: Arc<AtomicBool>,
    progress_cb: Arc<dyn Fn(u64, u64, f64) + Send + Sync>,
) -> Result<SegmentOutcome, TransportError> {
    // 预分配临时文件，之后每个工作线程凭 Win32 Overlapped seek_write 无锁直写偏移。
    part.file.set_len(total)?;
    progress_cb(0, total, 0.0);

    let chunk_size = (total / (connections as u64 * 2)).clamp(SEGMENT_CHUNK_MIN, SEGMENT_CHUNK_MAX);
    let mut initial_queue = VecDeque::new();
    let mut offset = 0u64;
    while offset < total {
        let end = offset.saturating_add(chunk_size - 1).min(total - 1);
        initial_queue.push_back(SegmentChunk {
            start: offset,
            end,
            attempts: 0,
        });
        offset = end + 1;
    }
    let queue = Arc::new(Mutex::new(initial_queue));
    let done_bytes = Arc::new(AtomicU64::new(0));
    let best_bps_bits = Arc::new(AtomicU64::new(0));
    let last_progress_ms = Arc::new(AtomicU64::new(0));
    let abandon_budget = Arc::new(AtomicUsize::new((connections * 2).max(8)));
    let started = Instant::now();

    let worker_cancel = Arc::new(AtomicBool::new(false));
    let worker_count = connections.min(queue.lock().unwrap().len()).max(1);
    let mut set: JoinSet<Result<SegmentOutcome, TransportError>> = JoinSet::new();

    for _ in 0..worker_count {
        let pool = pool.clone();
        let url = url.to_string();
        let cookie = cookie.to_string();
        let part = Arc::clone(part);
        let queue = queue.clone();
        let done_bytes = done_bytes.clone();
        let best_bps_bits = best_bps_bits.clone();
        let last_progress_ms = last_progress_ms.clone();
        let abandon_budget = abandon_budget.clone();
        let cancel = worker_cancel.clone();
        let progress_cb = progress_cb.clone();

        set.spawn(async move {
            let h1_client = pool.http1_client_for(&url)?;
            let fallback_client = pool.client_for(&url)?;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err(TransportError::Cancelled);
                }
                let next_chunk = { queue.lock().unwrap().pop_front() };
                let Some(seg) = next_chunk else {
                    return Ok(SegmentOutcome::Complete);
                };
                let client = if seg.attempts == 0 {
                    &h1_client
                } else {
                    &fallback_client
                };
                let length = seg.end - seg.start + 1;
                let mut headers = HttpPool::media_headers(&url, &cookie);
                headers.insert(ACCEPT_ENCODING, "identity".parse().unwrap());
                headers.insert(
                    RANGE,
                    format!("bytes={}-{}", seg.start, seg.end).parse().unwrap(),
                );

                let resp = match await_with_cancel(
                    CONNECT_TIMEOUT + FIRST_BYTE_TIMEOUT,
                    &cancel,
                    client.get(&url).headers(headers).send(),
                )
                .await?
                {
                    WaitOutcome::Ready(Ok(r)) => r,
                    WaitOutcome::Ready(Err(e)) => {
                        if requeue_if_budget(&queue, seg.start, seg.end, seg.attempts) {
                            continue;
                        }
                        return Err(TransportError::Http(e));
                    }
                    WaitOutcome::TimedOut => {
                        if requeue_if_budget(&queue, seg.start, seg.end, seg.attempts) {
                            continue;
                        }
                        return Err(TransportError::InvalidContent("分段建连超时".to_string()));
                    }
                };

                check_upstream_access(resp.status(), resp.headers())?;
                if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
                    return Ok(SegmentOutcome::RangeMismatch);
                }
                if !matches!(resp.status(), StatusCode::PARTIAL_CONTENT | StatusCode::OK) {
                    return Err(TransportError::InvalidContent(format!(
                        "分段 HTTP {}",
                        resp.status().as_u16()
                    )));
                }
                validate_media_headers(resp.headers())?;
                if resp.status() != StatusCode::PARTIAL_CONTENT
                    || response_range_total(resp.headers(), seg.start, seg.end) != Some(total)
                {
                    return Ok(SegmentOutcome::RangeMismatch);
                }

                let mut stream = resp.bytes_stream();
                let mut pos = seg.start;
                let mut chunk_got = 0u64;
                let seg_start = Instant::now();
                let mut requeued = false;

                loop {
                    let read_to = if chunk_got == 0 { FIRST_BYTE_TIMEOUT } else { READ_TIMEOUT };
                    let next_item = match await_with_cancel(read_to, &cancel, stream.next()).await? {
                        WaitOutcome::Ready(item) => item,
                        WaitOutcome::TimedOut => {
                            if requeue_if_budget(&queue, pos, seg.end, seg.attempts) {
                                requeued = true;
                                break;
                            }
                            return Err(TransportError::InvalidContent("分段读取超时".to_string()));
                        }
                    };
                    let Some(buf_res) = next_item else {
                        break;
                    };
                    if cancel.load(Ordering::Relaxed) {
                        return Err(TransportError::Cancelled);
                    }
                    let buf = match buf_res {
                        Ok(b) => b,
                        Err(e) => {
                            if requeue_if_budget(&queue, pos, seg.end, seg.attempts) {
                                requeued = true;
                                break;
                            }
                            return Err(TransportError::Http(e));
                        }
                    };
                    let received = buf.len() as u64;
                    if received > length - chunk_got {
                        return Ok(SegmentOutcome::RangeMismatch);
                    }
                    if received == 0 {
                        continue;
                    }
                    write_at(&part.file, pos, &buf)?;
                    pos += received;
                    chunk_got += received;
                    let total_got = done_bytes.fetch_add(received, Ordering::Relaxed) + received;

                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let prev_ms = last_progress_ms.load(Ordering::Relaxed);
                    if elapsed_ms.saturating_sub(prev_ms) >= 80
                        && last_progress_ms
                            .compare_exchange(prev_ms, elapsed_ms, Ordering::Relaxed, Ordering::Relaxed)
                            .is_ok()
                    {
                        let elapsed = (elapsed_ms as f64 / 1000.0).max(0.001);
                        let overall_bps = total_got as f64 / elapsed;
                        progress_cb(total_got.min(total), total, overall_bps);
                    }

                    let seg_elapsed = seg_start.elapsed().as_secs_f64();
                    if seg_elapsed > 1.0 {
                        let seg_bps = chunk_got as f64 / seg_elapsed;
                        let cur_best = f64::from_bits(best_bps_bits.load(Ordering::Relaxed));
                        if seg_bps > cur_best {
                            best_bps_bits.store(seg_bps.to_bits(), Ordering::Relaxed);
                        }
                        let budget_ok = seg.attempts + 1 < CHUNK_MAX_ATTEMPTS
                            && abandon_budget.load(Ordering::Relaxed) > 0;
                        if should_reconnect_slow_chunk(chunk_got, length, seg_elapsed, cur_best, budget_ok) {
                            if requeue_if_budget(&queue, pos, seg.end, seg.attempts) {
                                abandon_budget.fetch_sub(1, Ordering::Relaxed);
                                requeued = true;
                                break;
                            }
                        }
                    }
                }
                if !requeued && pos <= seg.end {
                    if !requeue_if_budget(&queue, pos, seg.end, seg.attempts) {
                        return Err(TransportError::Incomplete {
                            got: pos - seg.start,
                            expected: length,
                        });
                    }
                }
            }
        });
    }

    let mut cancel_tick = tokio::time::interval(CANCEL_POLL_INTERVAL);
    cancel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    cancel_tick.tick().await;
    let mut outcome = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err(TransportError::Cancelled);
        }
        tokio::select! {
            biased;
            next = set.join_next() => {
                match next {
                    Some(Ok(Ok(SegmentOutcome::Complete))) => {}
                    Some(Ok(outcome)) => break outcome,
                    Some(Err(err)) => break Err(TransportError::InvalidContent(format!("任务线程异常: {err}"))),
                    None => break Ok(SegmentOutcome::Complete),
                }
            }
            _ = cancel_tick.tick() => {}
        }
    };

    if !matches!(&outcome, Ok(SegmentOutcome::Complete)) {
        worker_cancel.store(true, Ordering::Relaxed);
        set.abort_all();
        while let Some(result) = set.join_next().await {
            // 已收到的限流和验证信号优先于协议回退及其他候选切换。
            if let Ok(Err(err)) = result {
                if err.stops_automatic_retries() && !cancel.load(Ordering::Relaxed) {
                    outcome = Err(err);
                }
            }
        }
        return outcome;
    }

    part.file.sync_all()?;
    let final_got = done_bytes.load(Ordering::Relaxed);
    if final_got != total {
        return Err(TransportError::Incomplete {
            got: final_got,
            expected: total,
        });
    }
    let secs = started.elapsed().as_secs_f64().max(0.001);
    progress_cb(total, total, total as f64 / secs);
    pool.health.report_good(url);
    Ok(SegmentOutcome::Complete)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_parses_valid_and_wildcard() {
        assert_eq!(content_range_total("bytes 0-0/7339175"), 7339175);
        assert_eq!(content_range_total("bytes 0-99/*"), 0);
        assert_eq!(content_range_total("invalid"), 0);
    }

    #[test]
    fn slow_chunk_threshold_behaves_correctly() {
        assert!(should_reconnect_slow_chunk(
            100_000,
            4_000_000,
            10.0,
            1_000_000.0,
            true
        ));
        assert!(!should_reconnect_slow_chunk(
            3_900_000,
            4_000_000,
            10.0,
            1_000_000.0,
            true
        ));
    }
}
