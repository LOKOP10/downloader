//! 独立 yt-dlp 只负责读取单条公开链接的元数据，下载和合流由 Rust 处理。
use crate::{ParseBlockReason, SiteContext};
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use url::Url;
use vdl_core::domain::{host_is, platform_of_host, Platform};
use vdl_core::models::VideoInfo;
use vdl_core::proxy::{normalize_manual, read_windows_system_proxy, ProxyMode};

const MAX_JSON: usize = 8 * 1024 * 1024;
const MAX_DIAGNOSTICS: usize = 128 * 1024;
const MAX_URL: usize = 16 * 1024;
const NO_MP4: &str = "这个视频没有可直接下载的 MP4 格式或缺少可用伴音";

pub fn executable() -> Option<PathBuf> {
    find_executable(std::env::current_exe().ok()?.parent()?)
}

fn find_executable(root: &Path) -> Option<PathBuf> {
    // 解析后仍必须位于这两个目录，避免 tools 为指向其他位置的目录联接。
    let root = root.canonicalize().ok()?;
    [root.join("yt-dlp.exe"), root.join("tools/yt-dlp.exe")]
        .into_iter()
        .find(|path| path.canonicalize().as_ref().ok() == Some(path) && is_standalone(path))
}

/// 排除小型启动器、符号链接和非可执行文件。发布件完整性由更新器另行校验。
pub(crate) fn is_standalone(path: &Path) -> bool {
    if !fs::symlink_metadata(path)
        .is_ok_and(|m| m.is_file() && (1024 * 1024..=128 * 1024 * 1024).contains(&m.len()))
    {
        return false;
    }
    let mut magic = [0; 2];
    fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && magic == *b"MZ"
}

// 只接受有完整域名、无账户信息的普通网页和媒体链接。拒绝 IP 字面量和本地名称。
fn public_url(raw: &str) -> Option<Url> {
    if raw.len() > MAX_URL
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return None;
    }
    let (scheme, rest) = raw.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    let host = url.domain()?;
    if url.port() == Some(0)
        || !host.contains('.')
        || host.split('.').any(str::is_empty)
        || [".localhost", ".local", ".lan", ".internal", ".home.arpa"]
            .iter()
            .any(|s| host.ends_with(s))
    {
        return None;
    }
    Some(url)
}

fn youtube_id(url: &Url) -> Option<String> {
    let path = url.path().trim_matches('/');
    let mut ids = url.query_pairs().filter(|(key, _)| key == "v");
    let id = if host_is(url.domain()?, "youtu.be") {
        path.into()
    } else if path == "watch" {
        ids.next()?.1
    } else if let Some(("shorts" | "live" | "embed" | "v", id)) = path.split_once('/') {
        id.into()
    } else {
        return None;
    };
    // 路径和查询串合计只能指定一次 ID，避免与内核对重复参数的取值不同。
    (ids.next().is_none()
        && id.len() == 11
        && id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')))
    .then(|| id.into_owned())
}

pub(crate) fn watch_page(raw: &str) -> Option<String> {
    let url = public_url(raw)?;
    match url.domain()? {
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com"
        | "youtu.be" | "www.youtu.be" => {
            Some(format!("https://www.youtube.com/watch?v={}", youtube_id(&url)?))
        }
        _ => None,
    }
}

fn is_manifest(url: &Url) -> bool {
    let path = url
        .path()
        .trim_end_matches('/')
        .to_ascii_lowercase()
        .replace("%2e", ".");
    path.ends_with("/manifest")
        || path.contains("/manifest/dash/")
        || path.contains("/manifest/hls/")
        || [".m3u8", ".m3u", ".mpd", ".f4m", ".ism", ".isml"]
            .iter()
            .any(|ext| path.ends_with(ext))
        || url.query_pairs().any(|(k, v)| {
            matches!(k.as_ref(), "format" | "type" | "ext" | "mime")
                && matches!(
                    v.to_ascii_lowercase().as_str(),
                    "m3u8"
                        | "mpd"
                        | "hls"
                        | "dash"
                        | "application/dash+xml"
                        | "application/x-mpegurl"
                        | "application/vnd.apple.mpegurl"
                )
        })
}

fn target(raw: &str) -> Result<(Url, String), String> {
    let mut url = public_url(raw).ok_or("请提供单个公开的 HTTP 或 HTTPS 视频页面链接")?;
    url.set_fragment(None);
    if url.as_str().len() > MAX_URL
        || crate::is_direct_cdn_or_asset_url(url.as_str())
        || is_manifest(&url)
        || url.path().to_ascii_lowercase().ends_with(".mkv")
    {
        return Err("请提供视频网页链接，不能使用媒体文件或播放清单地址".into());
    }
    let host = url.domain().unwrap_or_default();
    if crate::is_retired_host(host) {
        return Err("该站点已停止支持".into());
    }
    let source = if platform_of_host(url.as_str()) == Some(Platform::Youtube) {
        let id = youtube_id(&url).ok_or("请提供单个 YouTube 视频链接，暂不支持频道、列表或搜索页")?;
        if url.path().trim_matches('/') == "watch" {
            // 只传单条视频和时间参数，避免 list、start_radio 等把分享链接变成列表。
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            query.append_pair("v", &id);
            for (key, value) in url.query_pairs() {
                if matches!(key.as_ref(), "t" | "start" | "end" | "time_continue") {
                    query.append_pair(&key, &value);
                }
            }
            url.set_query(Some(&query.finish()));
            if url.as_str().len() > MAX_URL {
                return Err("YouTube 视频链接过长".into());
            }
        }
        "youtube".to_string()
    } else {
        host.to_string()
    };
    Ok((url, source))
}

fn proxy_arg(ctx: &SiteContext) -> Result<String, String> {
    let proxy = match ProxyMode::parse(&ctx.proxy_mode).effective(&ctx.proxy_value) {
        ProxyMode::Off => return Ok(String::new()),
        ProxyMode::System => match read_windows_system_proxy() {
            Some(value) => value,
            None => return Ok(String::new()),
        },
        ProxyMode::Manual => {
            let raw = ctx.proxy_value.trim();
            let address = normalize_manual(raw);
            if address.is_empty() || raw.contains(char::is_whitespace) {
                return Err("手动代理地址无效，请检查主机名和端口".into());
            }
            format!("http://{address}")
        }
    };
    if proxy.len() > 512
        || proxy.contains('@')
        || !Url::parse(&proxy).is_ok_and(|u| {
            matches!(
                u.scheme(),
                "http" | "https" | "socks4" | "socks5" | "socks5h"
            ) && u.has_host()
                && u.path().trim_matches('/').is_empty()
                && u.query().is_none()
                && u.fragment().is_none()
        })
    {
        return Err("内核只支持不含账户信息的有效代理地址".into());
    }
    Ok(proxy)
}

fn command(path: &Path, proxy: &str) -> Command {
    let mut cmd = Command::new(path);
    // 仅保留独立内核运行所需的系统和临时目录。不继承应用密钥、代理环境和工具路径。
    cmd.env_clear().env("PATH", "").env("YTDLP_NO_PLUGINS", "1");
    for name in ["SystemRoot", "SystemDrive", "windir", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    #[cfg(windows)]
    cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    cmd.kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args([
            "--ignore-config",
            "--no-config-locations",
            "--no-plugin-dirs",
            "--no-js-runtimes",
            "--no-remote-components",
            "--no-cache-dir",
            "--no-cookies",
            "--no-cookies-from-browser",
            "--no-mark-watched",
            "--no-exec",
            "--xff",
            "never",
            "--simulate",
            "--dump-single-json",
            "--no-playlist",
            "--playlist-items",
            "1",
            "--lazy-playlist",
            "--abort-on-error",
            // 指定单一格式，避免默认格式选择探查外部合流器。JSON 仍有完整 formats。
            "--no-check-formats",
            "--format",
            "best*",
            // 单次慢连接可用的时间仍受外层 45 秒总超时限制，不增加重试次数。
            "--socket-timeout",
            "22",
            "--retries",
            "0",
            "--extractor-retries",
            "0",
            "--fragment-retries",
            "0",
            "--quiet",
            "--color",
            "never",
            "--encoding",
            "utf-8",
            "--proxy",
            proxy,
            "--batch-file",
            "-",
        ]);
    cmd
}

#[cfg(windows)]
fn bind_job(child: &tokio::process::Child) -> Result<std::os::windows::io::OwnedHandle, String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::*;
    const FAILED: &str = "无法管理 yt-dlp 子进程，已停止解析";
    let process = child.raw_handle().ok_or(FAILED)?;
    // 句柄归此任务独占。取消、超时或返回错误时，关闭作业也会终止内核派生的工作进程。
    unsafe {
        let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if raw.is_null() {
            return Err(FAILED.into());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        ) == 0
            || AssignProcessToJobObject(job.as_raw_handle(), process) == 0
        {
            return Err(FAILED.into());
        }
        Ok(job)
    }
}

// stderr 只在内存中逐行判因，连同站点回显的 URL、请求参数一起丢弃。
fn restriction(line: &str) -> Option<ParseBlockReason> {
    static BLOCK: LazyLock<regex::RegexSet> = LazyLock::new(|| {
        regex::RegexSetBuilder::new([
            r"\[rate_limited\]|\b(?:http(?: error| status)?[ :]+429|429 client error|too many requests|rate[ -]limit(?:ed| exceeded)?)\b|请求过于频繁",
            r"\[verification_required\]|\bcaptcha\b|not a bot|verify (?:that )?you(?: are|[’']re) (?:a )?human|cloudflare (?:security )?challenge|人机验证|安全验证",
            r"\[login_required\]|\b(?:http(?: error| status)?[ :]+(?:401|407)|(?:401|407) client error|sign in|log in|login required|requires? (?:a )?login|authentication required|confirm your age)\b|需要登录|请先登录",
            r"\[access_denied\]|\b(?:http(?: error| status)?[ :]+403|403 client error|access denied|forbidden|private video|members[ -]only|subscribers[ -]only|not available in your country)\b|拒绝访问",
        ]).case_insensitive(true).build().unwrap()
    });
    use ParseBlockReason::*;
    Some(match BLOCK.matches(line).iter().next()? {
        0 => RateLimited,
        1 => VerificationRequired,
        2 => LoginRequired,
        _ => AccessDenied,
    })
}

fn block_error(reason: ParseBlockReason, source: &str) -> String {
    use ParseBlockReason::*;
    reason.error(match reason {
        VerificationRequired if source == "youtube" => {
            "需要安全验证，已停止解析。请在 YouTube 官网确认访问权限"
        }
        LoginRequired if source == "youtube" => {
            "需要登录，请在 YouTube 官网确认访问权限。内核仅解析公开内容"
        }
        RateLimited => "站点限制了请求频率，已停止解析",
        VerificationRequired => "站点要求安全验证，已停止解析",
        LoginRequired => "站点要求登录，内核仅解析公开内容",
        AccessDenied => "站点拒绝访问该内容",
    })
}

fn pipe_error(_: std::io::Error) -> String {
    "无法与 yt-dlp 内核通信".into()
}

// 只保留诊断类别。内核可能在原始信息中回显完整媒体地址。
fn public_failure(line: &str) -> Option<&'static str> {
    let text = line.to_ascii_lowercase();
    if !text.starts_with("error:") { return None; }
    let has = |patterns: &[&str]| patterns.iter().any(|s| text.contains(s));
    if has(&["timed out", "timeout", "time-out"]) {
        Some("yt-dlp 连接站点超时，请检查网络和代理设置")
    } else if has(&["proxyerror", "proxy error", "unable to connect to proxy"]) {
        Some("yt-dlp 无法连接代理，请检查代理地址和端口")
    } else if has(&["certificate verify failed", "certificate_verify_failed"]) {
        Some("yt-dlp 无法验证站点证书，请检查系统时间和网络连接")
    } else if has(&[
        "connection reset", "connection refused", "connection aborted", "remote end closed",
        "failed to resolve", "name resolution", "network is unreachable", "unable to download webpage",
        "unable to download api page", "connectionreseterror",
    ]) {
        Some("yt-dlp 连接站点失败，请检查网络和代理设置")
    } else if has(&["requested format is not available", "no video formats found"]) {
        Some(NO_MP4)
    } else if has(&["video unavailable", "video is unavailable", "this video has been removed"]) {
        Some("视频目前不可用，请在官网确认作品状态")
    } else {
        None
    }
}

async fn diagnostics(stream: impl AsyncRead + Unpin, source: &str) -> Result<Option<&'static str>, String> {
    let mut input = BufReader::new(stream.take(MAX_DIAGNOSTICS as u64 + 1));
    let mut line = Vec::new();
    let mut total = 0;
    let mut hint = None;
    loop {
        line.clear();
        let n = input
            .read_until(b'\n', &mut line)
            .await
            .map_err(pipe_error)?;
        if n == 0 {
            return Ok(hint);
        }
        let text = String::from_utf8_lossy(&line);
        if let Some(reason) = restriction(&text) {
            return Err(block_error(reason, source));
        }
        hint = public_failure(&text).or(hint);
        total += n;
        if total > MAX_DIAGNOSTICS {
            return Err("yt-dlp 诊断信息过多，已停止解析".into());
        }
    }
}

async fn read_json(stream: impl AsyncRead + Unpin) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    stream
        .take(MAX_JSON as u64 + 1)
        .read_to_end(&mut data)
        .await
        .map_err(pipe_error)?;
    if data.len() > MAX_JSON {
        return Err("yt-dlp 元数据超过大小上限".into());
    }
    Ok(data)
}

async fn run(mut cmd: Command, url: &str, source: &str) -> Result<Vec<u8>, String> {
    let mut child = cmd.spawn().map_err(|_| "无法启动 yt-dlp 独立内核")?;
    #[cfg(windows)]
    let _job = bind_job(&child)?;
    let mut stdin = child.stdin.take().ok_or("内核输入管道不可用")?;
    let stdout = child.stdout.take().ok_or("内核输出管道不可用")?;
    let stderr = child.stderr.take().ok_or("内核诊断管道不可用")?;
    // 进程受管后才发送单条链接。并发收发，任一输出超限或出现明确拒绝即终止。
    let (_, hint, data, status) = tokio::try_join!(
        async move {
            stdin.write_all(url.as_bytes()).await.map_err(pipe_error)?;
            stdin.shutdown().await.map_err(pipe_error)
        },
        diagnostics(stderr, source),
        read_json(stdout),
        async { child.wait().await.map_err(pipe_error) },
    )?;
    if !status.success() {
        return Err(hint.unwrap_or("yt-dlp 无法解析该公开链接，请检查链接和内核版本").into());
    }
    Ok(data)
}

pub async fn parse(url: &str, ctx: &SiteContext) -> Result<VideoInfo, String> {
    let (url, source) = target(url)?;
    let path = executable().ok_or("未找到可用的独立 yt-dlp 内核，请先安装内核")?;
    let cmd = command(&path, &proxy_arg(ctx)?);
    let data = tokio::time::timeout(Duration::from_secs(45), run(cmd, url.as_str(), &source))
        .await
        .map_err(|_| "yt-dlp 解析超时，已停止")??;
    let json = serde_json::from_slice(&data).map_err(|_| "yt-dlp 返回了无效的视频信息")?;
    video_info(&json, &source)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default().trim()
}

fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .or_else(|| text(value).parse().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or_default()
}

fn integer(value: &Value) -> u64 {
    value.as_u64().unwrap_or_else(|| number(value) as u64)
}

fn direct_url(format: &Value) -> Option<&str> {
    let url = format["url"].as_str()?;
    if !matches!(text(&format["protocol"]), "http" | "https")
        || !matches!(format["has_drm"], Value::Null | Value::Bool(false))
        || !format["fragments"].is_null()
        || !text(&format["fragment_base_url"]).is_empty()
        || !text(&format["manifest_url"]).is_empty()
        || is_manifest(&public_url(url)?)
    {
        return None;
    }
    Some(url)
}

struct Video<'a> {
    url: &'a str,
    size: u64,
    height: u64,
    fps: u64,
    codec: (u8, &'static str),
    split: bool,
}

impl Video<'_> {
    fn label(&self) -> String {
        let mut label = if self.height == 0 {
            "视频".to_owned()
        } else {
            format!("{}p", self.height)
        };
        if self.fps != 0 {
            label.push_str(&format!(" · {}fps", self.fps));
        }
        if !self.codec.1.is_empty() {
            label.push_str(" · ");
            label.push_str(self.codec.1);
        }
        label
    }
}

fn fill_formats(info: &mut VideoInfo, data: &Value, generic: bool) -> Result<(), String> {
    // 单一文件有时直接在根对象上给出媒体字段。
    let formats = data["formats"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(data));
    if formats.len() > 2048 {
        return Err("内核返回的格式数量超过上限".into());
    }
    let (mut separate, mut combined) = (Vec::new(), Vec::new());
    let mut audio: Option<(&str, u64, f64)> = None;
    for fmt in formats {
        let ext = text(&fmt["ext"]);
        if !matches!(ext, "mp4" | "m4a") {
            continue;
        }
        let Some(url) = direct_url(fmt) else {
            continue;
        };
        let vcodec = text(&fmt["vcodec"]);
        let acodec = text(&fmt["acodec"]);
        let video_only = matches!(acodec, "" | "none");
        let mut size = integer(&fmt["filesize"]);
        if size == 0 {
            size = integer(&fmt["filesize_approx"]);
        }
        if matches!(vcodec, "" | "none") && !video_only {
            let abr = number(&fmt["abr"]);
            if audio.is_none_or(|a| abr > a.2) {
                audio = Some((url, size, abr));
            }
            continue;
        }
        let height = integer(&fmt["height"]);
        // 通用提取器可能只给出一个 MP4 链接，完全没有编码或分辨率信息。
        let unknown = generic && vcodec.is_empty() && acodec.is_empty();
        if ext != "mp4" || (!generic && height == 0) || (!unknown && matches!(vcodec, "" | "none"))
        {
            continue;
        }
        let codec = match vcodec
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "avc1" => (3, ""),
            "av01" => (2, "AV1"),
            "vp09" | "vp9" => (1, "VP9"),
            _ => (0, ""),
        };
        let video = Video {
            url,
            size,
            height,
            fps: number(&fmt["fps"]).round_ties_even() as u64,
            codec,
            split: video_only && !unknown,
        };
        if video.split {
            separate.push(video);
        } else {
            combined.push(video);
        }
    }
    // 含音轨的完整视频和可配对的分轨都参与排序，不能因存在分轨而丢弃更高画质。
    let mut videos = combined;
    if audio.is_some() {
        videos.extend(separate);
    }
    videos.sort_by_key(|v| {
        Reverse(if v.height == 0 {
            (0, v.size, 0)
        } else {
            (v.height, v.fps, v.codec.0)
        })
    });
    let mut seen = HashSet::new();
    for v in videos {
        if !seen.insert(v.url) { continue; }
        let mut size = v.size;
        if v.split {
            let Some((audio_url, audio_size, _)) = audio else { continue };
            info.audio_map.insert(v.url.into(), audio_url.into());
            size = size.saturating_add(audio_size);
        }
        if size > 0 {
            info.quality_sizes.insert(v.url.into(), size);
        }
        info.quality_options.push((v.label(), v.url.into()));
        info.play_url_candidates.push(v.url.into());
        if info.quality_options.len() == 128 {
            break;
        }
    }
    let (label, url) = info.quality_options.first().ok_or(NO_MP4)?;
    info.quality = label.clone();
    info.play_url = url.clone();
    info.raw_play_url = url.clone();
    Ok(())
}

fn check_availability(data: &Value, source: &str) -> Result<(), String> {
    match text(&data["availability"]) {
        "needs_auth" => return Err(block_error(ParseBlockReason::LoginRequired, source)),
        "private" | "subscriber_only" | "premium_only" => {
            return Err(ParseBlockReason::AccessDenied.error("视频未公开或需要订阅"))
        }
        _ => {}
    }
    if data["is_live"] == true || matches!(text(&data["live_status"]), "is_live" | "is_upcoming") {
        return Err("暂不支持直播或预告，请提供普通视频链接".into());
    }
    if data["has_drm"] == true {
        return Err(NO_MP4.into());
    }
    Ok(())
}

fn video_info(mut data: &Value, source: &str) -> Result<VideoInfo, String> {
    let generic = source != "youtube";
    check_availability(data, source)?;
    // 仅使用内核已展开的首条视频。列表与视频两层的访问限制都必须生效。
    if generic && matches!(text(&data["_type"]), "playlist" | "multi_video") {
        data = &data["entries"][0];
        check_availability(data, source)?;
    }
    if !matches!(text(&data["_type"]), "" | "video") {
        return Err("请提供单个视频链接".into());
    }
    let cover_url = data["thumbnails"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| public_url(text(&t["url"])).is_some())
        .max_by_key(|t| (integer(&t["width"]), integer(&t["height"])))
        .map(|t| text(&t["url"]))
        .or_else(|| {
            data["thumbnail"]
                .as_str()
                .filter(|u| public_url(u).is_some())
        })
        .unwrap_or_default();
    let mut info = VideoInfo {
        source: source.into(),
        aweme_id: match &data["id"] {
            Value::Number(n) => n.to_string(),
            id => text(id).into(),
        },
        title: text(&data["title"]).into(),
        author: text(&data["uploader"]).into(),
        author_uid: text(&data["channel_id"]).into(),
        cover_url: cover_url.into(),
        duration: (number(&data["duration"]) * 1000.0) as u64,
        share_count: integer(&data["view_count"]),
        digg_count: integer(&data["like_count"]),
        comment_count: integer(&data["comment_count"]),
        create_time: integer(&data["release_timestamp"]),
        ..Default::default()
    };
    if info.title.is_empty() {
        info.title = info.aweme_id.clone();
    }
    if info.author.is_empty() {
        info.author = text(&data["channel"]).into();
    }
    if info.create_time == 0 {
        info.create_time = integer(&data["timestamp"]);
    }
    fill_formats(&mut info, data, generic)?;
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_public_single_pages() {
        for url in [
            "--help",
            "file:///C:/foo",
            "https://",
            "http://127.1/a",
            "https://[::1]/v",
            "https://video.local/v",
            "https://user:pw@site.example/v",
            "https:user:pw@site.example/?next=https://host.example/",
            "https://site.example/v\nhttps://next.example/",
            "https://site.example/a.MPD?x=1",
            "https://site.example/a.mp4",
            "https://www.18comic.vip/album/123",
            "https://youtube.com/@channel",
            "https://youtube.com/playlist?list=1",
            "https://youtube.com/watch?v=bad",
        ] {
            assert!(target(url).is_err(), "{url}");
        }
        assert!(target(&format!("https://site.example/{}", "x".repeat(MAX_URL))).is_err());
        for url in [
            "https://youtu.be/1abc_def-GH",
            "https://www.youtube.com/watch?v=1abc_def-GH&list=aa",
            "https://m.youtube.com/shorts/1abc_def-GH",
            "https://www.youtube-nocookie.com/embed/1abc_def-GH",
        ] {
            assert_eq!(target(url).unwrap().1, "youtube");
        }
        let (url, source) = target("https://host.example/视频#fragment").unwrap();
        assert_eq!(source, "host.example");
        assert!(url.as_str().is_ascii() && url.fragment().is_none());
    }

    #[test]
    fn youtube_watch_keeps_one_id_and_time_only() {
        let share = "https://www.youtube.com/watch?list=RD&start_radio=1&index=2&v=Abc_def-123&t=1m2s&start=3&end=90&si=extra#fragment";
        let (url, source) = target(share).unwrap();
        assert_eq!(source, "youtube");
        assert_eq!(url.query(), Some("v=Abc_def-123&t=1m2s&start=3&end=90"));
        assert!(url.fragment().is_none());
        for link in [
            share,
            "http://youtu.be/Abc_def-123?t=2",
            "https://m.youtube.com/shorts/Abc_def-123?si=extra",
            "https://youtube.com/watch?%76=Abc%5Fdef-123",
        ] {
            assert_eq!(
                watch_page(link).as_deref(),
                Some("https://www.youtube.com/watch?v=Abc_def-123")
            );
        }
    }

    #[test]
    fn youtube_watch_rejects_ambiguous_ids_and_unrelated_hosts() {
        for link in [
            "https://youtube.com/watch?list=RD&start_radio=1",
            "https://youtube.com/watch?v=Abc_def-123&v=Abc_def-123",
            "https://youtube.com/watch?v=Abc_def-123&%76=Abc_def-456",
            "https://youtube.com/watch?v=bad&v=Abc_def-123",
            "https://youtube.com/watch?v=Abc_def-123%26list=RD",
            "https://youtu.be/Abc_def-123?v=Abc_def-456",
            "https://user@youtube.com/watch?v=Abc_def-123",
        ] {
            assert!(target(link).is_err());
            assert!(watch_page(link).is_none());
        }
        for host in ["youtube.com.example", "other.example", "googlevideo.com", "youtube-nocookie.com"] {
            assert!(watch_page(&format!("https://{host}/watch?v=Abc_def-123")).is_none());
        }
    }

    #[test]
    fn local_kernel_candidates_and_arguments() {
        let root = std::env::temp_dir().join(format!("_tmp_vdl_kernel_{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let tools = root.join("tools");
        fs::create_dir(&tools).unwrap();
        let primary = root.join("yt-dlp.exe");
        let other = tools.join("yt-dlp.exe");
        fs::write(&primary, b"MZ").unwrap();
        fs::File::create_new(&other)
            .unwrap()
            .set_len(1024 * 1024)
            .unwrap();
        assert_eq!(find_executable(&root), None);
        fs::write(&other, b"MZ").unwrap();
        let extend = |p: &Path| {
            fs::OpenOptions::new()
                .write(true)
                .open(p)
                .unwrap()
                .set_len(1024 * 1024)
                .unwrap()
        };
        extend(&other);
        assert_eq!(find_executable(&root), Some(other.canonicalize().unwrap()));
        extend(&primary);
        assert_eq!(
            find_executable(&root),
            Some(primary.canonicalize().unwrap())
        );
        let cmd = command(&primary, "");
        assert!(cmd.get_kill_on_drop());
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|v| v.to_str().unwrap())
            .collect();
        for flag in [
            "--ignore-config",
            "--no-plugin-dirs",
            "--no-js-runtimes",
            "--no-remote-components",
            "--no-cookies",
            "--no-cookies-from-browser",
            "--simulate",
            "--dump-single-json",
        ] {
            assert!(args.contains(&flag));
        }
        assert!(args.ends_with(&["--batch-file", "-"]));
        fs::remove_file(primary).unwrap();
        fs::remove_file(other).unwrap();
        fs::remove_dir(tools).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn proxy_uses_only_address() {
        let mut ctx = SiteContext {
            proxy_mode: "manual".into(),
            proxy_value: "7897".into(),
            ..Default::default()
        };
        assert_eq!(proxy_arg(&ctx).unwrap(), "http://127.0.0.1:7897");
        ctx.proxy_value = "http://user:pw@server.example:8080".into();
        assert!(proxy_arg(&ctx).is_err());
        let system = SiteContext { proxy_mode: "system".into(), ..Default::default() };
        for blank in ["", " \t\n "] {
            ctx.proxy_value = blank.into();
            assert_eq!(proxy_arg(&ctx), proxy_arg(&system));
        }
        for invalid in ["bad", "0", "localhost:65536", "bad host:7897"] {
            ctx.proxy_value = invalid.into();
            let error = proxy_arg(&ctx).unwrap_err();
            assert!(error.contains("代理地址无效") && !error.contains(invalid));
        }
        ctx.proxy_mode = "off".into();
        assert!(proxy_arg(&ctx).unwrap().is_empty());
    }

    #[test]
    fn youtube_rank_audio_size_and_metadata() {
        let data = json!({
            "id":"abc", "title":" 标题 ", "channel":"作者", "channel_id":"abc123",
            "duration":"12.25", "view_count":"4", "like_count":3, "comment_count":2, "timestamp":123,
            "thumbnails":[{"url":"file:///bad", "width":9999}, {"url":"https://i.example/s", "width":1}, {"url":"https://i.example/b", "width":2}],
            "formats":[
                {"url":"https://v.example/1", "protocol":"https", "ext":"mp4", "height":1080, "fps":60, "vcodec":"av01", "acodec":"none"},
                {"url":"https://v.example/2", "protocol":"https", "ext":"mp4", "height":1080, "fps":59.94, "vcodec":"avc1.2", "acodec":"none", "filesize":100},
                {"url":"https://v.example/3", "protocol":"https", "ext":"mp4", "height":2160, "fps":24, "vcodec":"avc1", "acodec":"none"},
                {"url":"https://v.example/4", "protocol":"https", "ext":"mp4", "height":2160, "fps":30, "vcodec":"av01", "acodec":"none", "filesize_approx":"200"},
                {"url":"https://a.example/1", "protocol":"https", "ext":"mp4", "vcodec":"none", "acodec":"mp4a", "abr":64},
                {"url":"https://a.example/2", "protocol":"https", "ext":"m4a", "vcodec":"none", "acodec":"mp4a", "abr":"129.5", "filesize":10},
                {"url":"https://a.example/3", "protocol":"m3u8", "ext":"m4a", "vcodec":"none", "acodec":"mp4a", "abr":256},
                {"url":"https://v.example/5", "protocol":"https", "ext":"mp4", "height":720, "vcodec":"avc1", "acodec":"mp4a"}
            ]
        });
        let info = video_info(&data, "youtube").unwrap();
        assert_eq!(
            info.quality_options,
            [
                ("2160p · 30fps · AV1".into(), "https://v.example/4".into()),
                ("2160p · 24fps".into(), "https://v.example/3".into()),
                ("1080p · 60fps".into(), "https://v.example/2".into()),
                ("1080p · 60fps · AV1".into(), "https://v.example/1".into()),
                ("720p".into(), "https://v.example/5".into()),
            ]
        );
        assert_eq!(
            info.play_url_candidates,
            ["https://v.example/4", "https://v.example/3", "https://v.example/2", "https://v.example/1", "https://v.example/5"]
        );
        assert_eq!(info.quality, info.quality_options[0].0);
        assert_eq!(info.play_url, info.raw_play_url);
        assert_eq!(info.play_url, info.play_url_candidates[0]);
        assert_eq!(info.size_of(&info.play_url), 210);
        assert_eq!(info.size_of(&info.play_url_candidates[2]), 110);
        assert_eq!(info.audio_map.len(), 4);
        assert!(!info.audio_map.contains_key("https://v.example/5"));
        assert!(info.audio_map.values().all(|u| u == "https://a.example/2"));
        assert_eq!(
            [info.title, info.author, info.author_uid, info.cover_url],
            ["标题", "作者", "abc123", "https://i.example/b"]
        );
        assert_eq!(
            [
                info.duration,
                info.share_count,
                info.digg_count,
                info.comment_count,
                info.create_time
            ],
            [12250, 4, 3, 2, 123]
        );
    }

    #[test]
    fn youtube_quality_preserves_mixed_audio_and_video_formats() {
        let data = json!({"formats":[
            {"url":"https://v.example/low", "protocol":"https", "ext":"mp4","height":720,"fps":30,"vcodec":"avc1", "acodec":"none"},
            {"url":"https://a.example/song", "protocol":"https", "ext":"m4a", "vcodec":"none", "acodec":"mp4a"},
            {"url":"https://v.example/high", "protocol":"https", "ext":"mp4","height":1080,"fps":30,"vcodec":"avc1", "acodec":"mp4a"}
        ]});
        let info = video_info(&data, "youtube").unwrap();
        assert_eq!(info.play_url_candidates, ["https://v.example/high", "https://v.example/low"]);
        assert!(!info.audio_map.contains_key(&info.play_url));
        assert_eq!(info.audio_map["https://v.example/low"], "https://a.example/song");
    }

    #[test]
    fn no_manifest_drm_or_silent_fallback() {
        let good = json!({"url":"https://cdn.example/ok.mp4", "protocol":"https", "ext":"mp4", "height":720, "vcodec":"avc1", "acodec":"aac"});
        for invalid in [
            json!({"url":"https://cdn.example/movie.M3U8?type=mp4"}),
            json!({"url":"https://cdn.example/s.mpd#x"}),
            json!({"url":"https://cdn.example/x%2Em3u8"}),
            json!({"url":"https://cdn.example/video?format=hls"}),
            json!({"protocol":"http_dash_segments"}),
            json!({"protocol":"m3u8_native"}),
            json!({"has_drm":true}),
            json!({"fragments":[{}]}),
            json!({"manifest_url":"https://cdn.example/x"}),
            json!({"ext":"webm"}),
            json!({"url":"http://127.0.0.1/blocked"}),
            json!({"acodec":"none"}),
        ] {
            let mut bad = good.clone();
            bad.as_object_mut()
                .unwrap()
                .extend(invalid.as_object().unwrap().clone());
            let data = json!({"formats":[bad]});
            assert!(video_info(&data, "youtube").is_err());
            assert!(video_info(&data, "example.org").is_err());
        }
        let data = json!({"formats":[{"url":"https://cdn.example/mute", "protocol":"https", "ext":"mp4", "height":1080, "vcodec":"av01", "acodec":"none"},good]});
        let info = video_info(&data, "youtube").unwrap();
        assert_eq!(info.play_url, "https://cdn.example/ok.mp4");
        assert!(info.audio_map.is_empty());
    }

    #[test]
    fn generic_first_entry_keeps_unknown_heights_last() {
        let data = json!({"_type":"playlist", "entries":[{"id":42, "formats":[
            {"url":"http://cdn.example/s", "protocol":"http", "ext":"mp4", "filesize":50},
            {"url":"http://cdn.example/l", "protocol":"http", "ext":"mp4", "filesize":99},
            {"url":"http://cdn.example/l", "protocol":"http", "ext":"mp4"},
            {"url":"http://cdn.example/k", "protocol":"http", "ext":"mp4", "height":"480"}
        ]}, {"url":"https://cdn.example/ignored", "protocol":"https", "ext":"mp4"}]});
        let info = video_info(&data, "site.example").unwrap();
        assert_eq!(info.title, "42");
        assert_eq!(
            info.play_url_candidates,
            [
                "http://cdn.example/k",
                "http://cdn.example/l",
                "http://cdn.example/s"
            ]
        );
        assert!(video_info(&data, "youtube").is_err());
        assert!(video_info(&data["entries"][0], "youtube").is_err());
        assert!(video_info(&data["entries"][1], "site.example").is_ok());
        let mut private = data.clone();
        private["availability"] = "private".into();
        let error = video_info(&private, "site.example").unwrap_err();
        assert_eq!(
            crate::parse_block_reason(&error),
            Some(ParseBlockReason::AccessDenied)
        );
        for status in ["is_live", "is_upcoming"] {
            let mut v = data["entries"][1].clone();
            v["live_status"] = status.into();
            assert!(video_info(&v, "site.example").is_err());
        }
    }

    #[tokio::test]
    async fn diagnostics_stop_immediately_without_echo() {
        use ParseBlockReason::*;
        for (msg, expected) in [
            ("HTTP Error 429: Too Many Requests", RateLimited),
            ("HTTP status 401", LoginRequired),
            ("Sign in to confirm your age", LoginRequired),
            ("Sign in to confirm you’re not a bot", VerificationRequired),
            ("HTTP Error 403: Forbidden", AccessDenied),
        ] {
            let input = format!("WARNING: {msg} https://secret.example/hidden\n");
            let (mut writer, reader) = tokio::io::duplex(1024);
            writer.write_all(input.as_bytes()).await.unwrap();
            let error = tokio::time::timeout(Duration::from_secs(1), diagnostics(reader, "youtube"))
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(crate::parse_block_reason(&error), Some(expected));
            assert_eq!(
                error.contains("YouTube 官网"),
                matches!(expected, VerificationRequired | LoginRequired)
            );
            assert!(!error.contains("secret"));
        }
        assert!(!block_error(VerificationRequired, "site.example").contains("YouTube"));
        assert!(restriction("HTTP 4290 HTTP 4030 作品 401 JS challenge solving failed").is_none());
        for (value, reason) in [
            ("needs_auth", LoginRequired),
            ("subscriber_only", AccessDenied),
        ] {
            let err = video_info(&json!({"availability":value}), "youtube").unwrap_err();
            assert_eq!(crate::parse_block_reason(&err), Some(reason));
            assert_eq!(err.contains("YouTube 官网"), reason == LoginRequired);
        }
    }

    #[tokio::test]
    async fn failure_details_are_redacted_and_access_restrictions_take_precedence() {
        let text = b"WARNING: missing runtime\nERROR: download timed out for https://user.invalid/?secret=key\n";
        let hint = diagnostics(&text[..], "youtube").await.unwrap().unwrap();
        assert!(hint.contains("超时") && !hint.contains("secret"));
        let blocked = b"ERROR: Connection reset\nERROR: Sign in to confirm you are not a bot\n";
        let error = diagnostics(&blocked[..], "youtube").await.unwrap_err();
        assert_eq!(crate::parse_block_reason(&error), Some(ParseBlockReason::VerificationRequired));
        let warning = b"WARNING: Connection reset\n";
        assert_eq!(diagnostics(&warning[..], "youtube").await.unwrap(), None);
    }

    #[tokio::test]
    async fn pipes_have_exact_bounds() {
        let bytes = vec![b'a'; MAX_JSON + 1];
        assert_eq!(read_json(&bytes[..MAX_JSON]).await.unwrap().len(), MAX_JSON);
        assert!(read_json(bytes.as_slice()).await.is_err());
        assert!(diagnostics(&bytes[..MAX_DIAGNOSTICS], "site.example").await.is_ok());
        assert!(diagnostics(&bytes[..=MAX_DIAGNOSTICS], "site.example").await.is_err());
    }
}
