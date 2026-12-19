//! 原生站点解析。公开通用链接与 YouTube 由独立 yt-dlp 内核处理。
pub mod bilibili;
pub mod douyin;
pub mod other_sites;
pub mod pornhub;
pub mod kernel_update;
pub mod ytdlp;
pub mod x;

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use vdl_core::config::AppConfig;
use vdl_core::domain::{extract_first_url, host_is, host_of, platform_of_host, Platform};
use vdl_core::http_pool::{read_profile_cookie_cache, HttpPool};
use vdl_core::models::{clean_cookie, VideoInfo};
use vdl_core::paths::RuntimePaths;

pub(crate) const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

pub(crate) async fn read_text_limited(
    mut resp: reqwest::Response,
    limit: usize,
) -> Result<String, String> {
    let charset = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|content_type| {
            content_type.split(';').skip(1).find_map(|part| {
                let (key, value) = part.split_once('=')?;
                key.trim()
                    .eq_ignore_ascii_case("charset")
                    .then(|| value.trim().trim_matches('"').to_string())
            })
        });
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.without_url().to_string())? {
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err("响应内容过大，已停止读取".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    if let Some(label) = charset {
        if let Some(encoding) = encoding_rs::Encoding::for_label(label.as_bytes()) {
            return Ok(encoding.decode(&bytes).0.into_owned());
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub(crate) async fn read_json_limited<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
    limit: usize,
) -> Result<T, String> {
    let text = read_text_limited(resp, limit).await?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SiteContext {
    pub cookie: String,
    pub x_cookie: String,
    pub ins_cookie: String,
    pub bili_cookie: String,
    pub xhs_cookie: String,
    pub yt_cookie: String,
    pub base_dir: PathBuf,
    pub dy_profile_dir: PathBuf,
    pub x_profile_dir: PathBuf,
    pub ins_profile_dir: PathBuf,
    pub bili_profile_dir: PathBuf,
    pub xhs_profile_dir: PathBuf,
    pub yt_profile_dir: PathBuf,
    pub proxy_mode: String,
    pub proxy_value: String,
}

fn merge_cookie_strings(cached: &str, explicit: &str) -> String {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut upsert = |raw: &str| {
        for part in raw.split(';') {
            let trimmed = part.trim();
            let Some((k, v)) = trimmed.split_once('=') else {
                continue;
            };
            let key = k.trim();
            if key.is_empty() {
                continue;
            }
            let val = v.trim().to_string();
            if let Some(existing) = pairs.iter_mut().find(|(ek, _)| ek == key) {
                existing.1 = val;
            } else {
                pairs.push((key.to_string(), val));
            }
        }
    };
    upsert(cached);
    upsert(explicit);
    let joined: Vec<String> = pairs.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
    clean_cookie(&joined.join("; "))
}

impl SiteContext {
    pub fn effective_profile_root(_cfg: &AppConfig, rt: &RuntimePaths) -> PathBuf {
        rt.profile_root_dir.clone()
    }

    pub fn from_config(cfg: &AppConfig, rt: &RuntimePaths) -> Self {
        let prof_root = &rt.profile_root_dir;
        Self {
            cookie: cfg.cookie.clone(),
            x_cookie: cfg.x_cookie.clone(),
            ins_cookie: cfg.ins_cookie.clone(),
            bili_cookie: cfg.bili_cookie.clone(),
            xhs_cookie: cfg.xhs_cookie.clone(),
            yt_cookie: cfg.yt_cookie.clone(),
            base_dir: rt.app_base_dir.clone(),
            dy_profile_dir: prof_root.join("edge_profile"),
            x_profile_dir: prof_root.join("edge_profile_x"),
            ins_profile_dir: prof_root.join("edge_profile_ins"),
            bili_profile_dir: prof_root.join("edge_profile_bili"),
            xhs_profile_dir: prof_root.join("edge_profile_xhs"),
            yt_profile_dir: prof_root.join("edge_profile_yt"),
            proxy_mode: cfg.proxy_mode.clone(),
            proxy_value: cfg.proxy_value.clone(),
        }
    }

    pub fn cookie_for(&self, platform: Platform) -> &str {
        match platform {
            Platform::Douyin => &self.cookie,
            Platform::X => &self.x_cookie,
            Platform::Instagram => &self.ins_cookie,
            Platform::Bilibili => &self.bili_cookie,
            Platform::Xiaohongshu => &self.xhs_cookie,
            Platform::Youtube => &self.yt_cookie,
            Platform::Pornhub | Platform::Hanime1 => "",
        }
    }

    pub fn profile_cache_target(&self, platform: Platform) -> Option<(&Path, &'static str)> {
        match platform {
            Platform::Douyin => Some((&self.dy_profile_dir, "douyin.com")),
            Platform::X => Some((&self.x_profile_dir, "x.com")),
            Platform::Instagram => Some((&self.ins_profile_dir, "instagram.com")),
            Platform::Bilibili => Some((&self.bili_profile_dir, "bilibili.com")),
            Platform::Xiaohongshu => Some((&self.xhs_profile_dir, "xiaohongshu.com")),
            Platform::Youtube => Some((&self.yt_profile_dir, "youtube.com")),
            Platform::Pornhub | Platform::Hanime1 => None,
        }
    }

    /// 返回平台当前生效的 Cookie：优先使用配置手填，缺失时回退读取浏览器持久化 Cookie 缓存（不启动浏览器）。
    pub fn effective_cookie_for(&self, platform: Platform) -> String {
        let explicit = clean_cookie(self.cookie_for(platform));
        let Some((profile_dir, domain)) = self.profile_cache_target(platform) else {
            return explicit;
        };
        if explicit.is_empty() {
            return read_profile_cookie_cache(profile_dir, domain);
        }
        if platform == Platform::Douyin && !douyin::cookie_has_uifid(&explicit) {
            let cached = read_profile_cookie_cache(profile_dir, domain);
            if !cached.is_empty() {
                return merge_cookie_strings(&cached, &explicit);
            }
        }
        explicit
    }

    pub fn has_douyin_direct_api_creds(&self) -> bool {
        let has_uifid = douyin::cookie_has_uifid(&self.cookie);
        has_uifid
            || self
                .dy_profile_dir
                .join(".cookie_cache_douyin_com.json")
                .is_file()
    }

}

pub fn detect_platform(text: &str) -> Result<Platform, String> {
    if let Some(url) = extract_first_url(text) {
        if let Some(p) = platform_of_host(&url) {
            return Ok(p);
        }
        let host = host_of(&url);
        return Err(format!(
            "暂不支持该链接（{host}）。目前支持抖音 / X / Instagram / B站 / 小红书 / YouTube / Pornhub / Hanime1"
        ));
    }
    // 数字本身无法标识站点，不能当成另一平台的视频 ID。
    if text.trim().bytes().all(|b| b.is_ascii_digit()) {
        return Err("请粘贴完整的视频链接或分享文案".into());
    }
    if !pornhub::pornhub_viewkey(text).is_empty() {
        return Ok(Platform::Pornhub);
    }
    if !other_sites::hanime1_video_id(text).is_empty() {
        return Ok(Platform::Hanime1);
    }
    Err("未在文本中检测到链接，请粘贴视频链接或分享文案".into())
}

/// 仅生成已识别作品的官网地址，不传递原始分享参数或浏览器状态。
pub fn official_work_page(text: &str) -> Option<String> {
    ytdlp::watch_page(&extract_first_url(text)?)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SniffedLink {
    pub platform: String,
    pub label: String,
    pub target: String,
    pub raw_text: String,
    pub dedup_key: String,
    pub is_user_profile: bool,
}

pub fn platform_display_label(p: Platform) -> &'static str {
    match p {
        Platform::Douyin => "抖音",
        Platform::Bilibili => "B站",
        Platform::X => "X (Twitter)",
        Platform::Instagram => "Instagram",
        Platform::Xiaohongshu => "小红书",
        Platform::Youtube => "YouTube",
        Platform::Pornhub => "Pornhub",
        Platform::Hanime1 => "Hanime1",
    }
}

/// 仅用于本地拒绝旧来源和旧任务，防止未知站点回退到通用内核。
pub fn is_retired_input(raw: &str) -> bool {
    let raw = raw.trim();
    if ["jmcomic", "jm", "18comic"].iter().any(|s| raw.eq_ignore_ascii_case(s)) {
        return true;
    }
    let Ok(url) = url::Url::parse(raw) else { return false };
    matches!(url.scheme(), "jmcomic" | "jmcover") || url.domain().is_some_and(is_retired_host)
}

fn is_retired_host(host: &str) -> bool {
    // 按完整标签匹配，避免包含相似字样的普通视频站点被误拦。
    let mut labels = host.trim_end_matches('.').rsplit('.');
    match (labels.next(), labels.next()) {
        (Some("com"), Some("comic18j-fufi" | "comic18j-bubu" | "comic18j-kiki")) => true,
        (Some(_), Some("18comic" | "jmcomic" | "jm-comic" | "jmapinode" | "jmapiproxy")) => true,
        _ => false,
    }
}

/// 未知站点是否值得交给 yt-dlp 兜底：只放行普通网页链接，直链媒体/图片直接拒绝。
fn is_generic_fallback_candidate(url: &str) -> bool {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return false;
    }
    !is_retired_input(url) && !is_direct_cdn_or_asset_url(url)
}

fn is_direct_cdn_or_asset_url(url: &str) -> bool {
    const CDN_ONLY_HOSTS: &[&str] = &[
        "douyinvod.com",
        "douyinpic.com",
        "bilivideo",
        "hdslb",
        "akamaized",
        "twimg.com",
        "cdninstagram",
        "fbcdn",
        "xhscdn",
        "phncdn.com",
        "googlevideo.com",
    ];
    let host = host_of(url);
    if CDN_ONLY_HOSTS.iter().any(|kw| host_is(&host, kw)) {
        return true;
    }
    let path_only = url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    const MEDIA_EXTS: &[&str] = &[
        ".mp4", ".m4s", ".m3u8", ".mp3", ".m4a", ".webm", ".flv", ".ts", ".jpg", ".jpeg", ".png",
        ".webp", ".gif",
    ];
    MEDIA_EXTS.iter().any(|ext| path_only.ends_with(ext))
}

/// 从全局剪贴板文本中精准嗅探支持的媒体分享入口（规避长文/JSON/CDN直链与纯数字验证码误报）。
pub fn extract_sniffable_link(text: &str) -> Option<SniffedLink> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 2000 {
        return None;
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return None;
    }

    let url = extract_first_url(trimmed)?;
    if is_direct_cdn_or_asset_url(&url) {
        return None;
    }
    let platform = platform_of_host(&url)?;
    let is_user_profile = platform == Platform::Douyin
        && (url.contains("/user/") || url.contains("sec_uid="));
    if is_user_profile {
        return None;
    }
    let raw_text = if trimmed.chars().count() <= 400 { trimmed.to_owned() } else { url.clone() };
    Some(SniffedLink {
        platform: platform.as_str().to_string(),
        label: platform_display_label(platform).to_string(),
        dedup_key: format!("{}:{}", platform.as_str(), url),
        target: url,
        raw_text,
        is_user_profile,
    })
}

pub use vdl_core::http_pool::AccessRestriction as ParseBlockReason;

/// 从 `parse_share` 返回的错误字符串提取稳定的阻断原因。
pub fn parse_block_reason(error: &str) -> Option<ParseBlockReason> {
    let (code, _) = error.strip_prefix('[')?.split_once("] ")?;
    match code {
        "rate_limited" => Some(ParseBlockReason::RateLimited),
        "login_required" => Some(ParseBlockReason::LoginRequired),
        "verification_required" => Some(ParseBlockReason::VerificationRequired),
        "access_denied" => Some(ParseBlockReason::AccessDenied),
        _ => None,
    }
}

fn check_http_block(resp: &reqwest::Response, platform: Platform) -> Result<(), String> {
    let Some(reason) = ParseBlockReason::from_http(resp.status(), resp.headers()) else {
        return Ok(());
    };
    let detail = match reason {
        ParseBlockReason::RateLimited => "请求过于频繁或服务暂不可用",
        ParseBlockReason::LoginRequired => "要求登录",
        ParseBlockReason::VerificationRequired => "返回安全验证页",
        ParseBlockReason::AccessDenied => "拒绝访问",
    };
    Err(reason.error(format_args!("{} {detail}（HTTP {}）", platform_display_label(platform), resp.status().as_u16())))
}

fn check_cloudflare_page(html: &str, platform: Platform) -> Result<(), String> {
    if html.contains("/cdn-cgi/challenge-platform/")
        && (html.contains("window._cf_chl_opt") || html.contains(r#"id="challenge-form""#))
    {
        let site = platform_display_label(platform);
        return Err(ParseBlockReason::VerificationRequired.error(format_args!("{site} 返回安全验证页")));
    }
    Ok(())
}

fn normalize_kernel_error(error: String) -> String {
    static HTTP_ERROR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:http(?: error| status)?[ :]+(401|403|429)|(401|403|429) client error)\b").unwrap()
    });
    let detail = error.strip_prefix("ParseError: ").unwrap_or(&error);
    let http_code = HTTP_ERROR.captures(detail).and_then(|cap| {
        cap.get(1).or_else(|| cap.get(2)).map(|m| m.as_str())
    });
    if http_code == Some("429") || detail.starts_with("YouTube 请求过于频繁（429）") {
        return ParseBlockReason::RateLimited.error("站点请求过于频繁（HTTP 429）");
    }
    if http_code == Some("403") {
        return ParseBlockReason::AccessDenied.error("站点拒绝访问（HTTP 403）");
    }
    if detail.starts_with("YouTube 要求登录或人机验证") {
        return ParseBlockReason::VerificationRequired.error("YouTube 要求登录或完成人机验证");
    }
    let reason = if detail.starts_with("Instagram 要求先完成安全验证")
        || detail.starts_with("小红书按网络出口 IP 拒绝了本次访问")
        || detail.starts_with("小红书拦截了本次访问（网络环境被判定有风险）")
    {
        ParseBlockReason::VerificationRequired
    } else if http_code == Some("401")
        || detail.starts_with("HTTP 直连被登录墙拦截")
        || detail.starts_with("小红书要求登录")
        || detail.starts_with("该视频有年龄限制，请在「设置 → YouTube」登录后再试")
        || detail.starts_with("敏感内容需要登录查看")
        || detail.starts_with("该推文是 X 的敏感/受限内容，需要登录态才能解析")
    {
        ParseBlockReason::LoginRequired
    } else {
        return error;
    };
    reason.error(&error)
}

async fn parse_kernel(url: &str, ctx: &SiteContext) -> Result<VideoInfo, String> {
    ytdlp::parse(url, ctx).await.map_err(normalize_kernel_error)
}

fn log_parse_success(path: &str, info: &VideoInfo) {
    vdl_core::applog::info(
        "parse",
        format!(
            "{path}解析成功 {}「{}」| 画质 {} 档",
            info.source,
            info.title.chars().take(40).collect::<String>(),
            info.quality_options.len()
        ),
    );
}

/// 首页可手动打开已验证的作品页。命令行解析仍只接收错误说明。
#[derive(Clone, Debug)]
pub struct ShareError {
    pub message: String,
    pub work_page: Option<String>,
}

impl From<String> for ShareError {
    fn from(message: String) -> Self {
        Self { message, work_page: None }
    }
}

impl ShareError {
    fn for_work(message: String, page: &str) -> Self {
        let work_page = parse_block_reason(&message).and_then(|_| official_work_page(page));
        Self { message, work_page }
    }
}

/// 解析分享文案或链接。原生可用时直接返回，明确限制立即反馈给调用方。
pub async fn parse_share(pool: &HttpPool, text: &str, ctx: &SiteContext) -> Result<VideoInfo, String> {
    parse_share_for_preview(pool, text, ctx).await.map_err(|e| e.message)
}

/// 首页单条解析可在网站受限时附带已校验的官网入口。
pub async fn parse_share_for_preview(
    pool: &HttpPool,
    text: &str,
    ctx: &SiteContext,
) -> Result<VideoInfo, ShareError> {
    parse_share_inner(pool, text, ctx, true).await
}

/// 命令行下载直接使用已有流，不为展示额外请求画质或大小信息。
pub async fn parse_share_for_download(
    pool: &HttpPool,
    text: &str,
    ctx: &SiteContext,
) -> Result<VideoInfo, String> {
    parse_share_inner(pool, text, ctx, false).await.map_err(|e| e.message)
}

async fn parse_share_inner(
    pool: &HttpPool,
    text: &str,
    ctx: &SiteContext,
    interactive: bool,
) -> Result<VideoInfo, ShareError> {
    let url = extract_first_url(text);
    let platform = match detect_platform(text) {
        Ok(platform) => platform,
        Err(detect_err) => {
            if !url.as_deref().is_some_and(is_generic_fallback_candidate) {
                return Err(detect_err.into());
            }
            vdl_core::applog::info("parse", "未识别平台，交给 yt-dlp 通用兜底解析…");
            return match parse_kernel(url.as_deref().unwrap_or_default(), ctx).await {
                Ok(info) => {
                    log_parse_success("yt-dlp 兜底", &info);
                    Ok(info)
                }
                Err(error) if parse_block_reason(&error).is_some() => Err(error.into()),
                Err(error) => Err(format!("{detect_err}（yt-dlp 兜底也未成功：{error}）").into()),
            };
        }
    };
    let target = url.as_deref().unwrap_or(text);
    let eff_cookie = || ctx.effective_cookie_for(platform);
    let native = match platform {
        Platform::Bilibili => bilibili::parse_bilibili(pool, target, &eff_cookie()).await,
        Platform::Pornhub => pornhub::parse_pornhub(pool, target).await,
        Platform::Douyin => douyin::parse_douyin_post(pool, target, &eff_cookie(), interactive).await,
        Platform::X if !interactive => x::parse_x_media(pool, target, &eff_cookie()).await,
        Platform::X => x::parse_x_fast(pool, target, &eff_cookie()).await,
        Platform::Instagram => other_sites::parse_instagram_fast(pool, target, &eff_cookie()).await,
        Platform::Xiaohongshu => other_sites::parse_xiaohongshu_fast(pool, target, &eff_cookie()).await,
        Platform::Hanime1 => other_sites::parse_hanime1_fast(pool, target).await,
        Platform::Youtube => {
            let info = parse_kernel(target, ctx).await.map_err(|e| ShareError::for_work(e, target))?;
            log_parse_success("yt-dlp", &info);
            return Ok(info);
        }
    };

    // 已知站点不在失败后跨引擎重试。
    let info = native?;
    log_parse_success("原生", &info);
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_verified_work_links_are_returned_on_a_site_block() {
        let denied = || ParseBlockReason::VerificationRequired.error("需要验证");
        let share = "https://youtu.be/Abc_def-123?list=RD";
        let error = ShareError::for_work(denied(), share);
        assert_eq!(error.work_page.as_deref(), Some("https://www.youtube.com/watch?v=Abc_def-123"));
        assert!(ShareError::for_work("连接失败".into(), share).work_page.is_none());
        assert!(ShareError::for_work(denied(), "https://example.org/album/123").work_page.is_none());
        assert!(ShareError::from(error.message).work_page.is_none());
    }

    #[test]
    fn retired_inputs_are_rejected_before_any_network_fallback() {
        for raw in [
            "JM1443509", "350234", "1443509", "1234567890123", "jmcomic://album/123", "jmcover://123",
            "https://18comic.vip/album/123", "https://www.18comic.vip/photo/5678/part/",
            "https://comic18j-fufi.com/album/123", "https://comic18j-bubu.com/photo/123",
            "https://www.comic18j-kiki.com/album/123", "https://JMCOMIC.me./album/123",
        ] {
            assert!(detect_platform(raw).is_err(), "{raw}");
            assert!(official_work_page(raw).is_none(), "{raw}");
            assert!(extract_sniffable_link(raw).is_none(), "{raw}");
            assert!(!is_generic_fallback_candidate(raw), "{raw}");
        }
        for retired in ["jmcomic", "JM", "18comic", "JMCOMIC://photo/123", "jmcover://photo/123"] {
            assert!(is_retired_input(retired), "{retired}");
        }
        for allowed in [
            "https://example.org/album/123", "https://example.com/photo/123",
            "https://example.org/watch?name=jmcomic", "https://18comic.vip.example.com/video/123",
            "https://not18comic.vip/video/123", "https://comic18j-fufi.com.example/video/123",
            "https://www.not18comic.vip/album/123", "https://video.example.org/watch?t=123",
        ] {
            assert!(is_generic_fallback_candidate(allowed), "{allowed}");
        }
    }

    #[test]
    fn official_pages_preserve_validated_paths_without_query_fields() {
        assert_eq!(
            official_work_page("https://youtu.be/Abc_def-123?list=RD").as_deref(),
            Some("https://www.youtube.com/watch?v=Abc_def-123"),
        );
        for invalid in [
            "https://other.example/album/1234",
            "https://youtube.com/playlist?list=RD",
            "https://www.youtube.com/watch?v=123",
            "file:///test",
        ] {
            assert_eq!(official_work_page(invalid), None);
        }
    }

    #[test]
    fn recognizes_only_explicit_kernel_blocks() {
        for (message, reason) in [
            ("ParseError: X 接口返回 HTTP 429，Cookie 可能已过期", ParseBlockReason::RateLimited),
            ("HTTPError: 429 Client Error: Too Many Requests", ParseBlockReason::RateLimited),
            ("ParseError: YouTube 请求过于频繁（429），请稍后或切换节点重试", ParseBlockReason::RateLimited),
            ("HTTP 403", ParseBlockReason::AccessDenied),
            ("HTTPError: 403 Client Error: Forbidden", ParseBlockReason::AccessDenied),
            ("HTTPError: 401 Client Error: Unauthorized", ParseBlockReason::LoginRequired),
            ("ParseError: 小红书要求登录：请扫码", ParseBlockReason::LoginRequired),
            ("ParseError: Instagram 要求先完成安全验证", ParseBlockReason::VerificationRequired),
        ] {
            let error = normalize_kernel_error(message.into());
            assert_eq!(parse_block_reason(&error), Some(reason));
        }
        for message in [
            "HTTP 4290",
            "HTTP 4030",
            "作品 403 暂不可用",
            "作品 429 暂不可用，可能需要登录",
            "ParseError: Hanime1 页面未解析出 mp4 流（可能命中 Cloudflare 验证）",
            "ParseError: YouTube JS 挑战求解失败，请更新 yt-dlp / yt-dlp-ejs 解析组件",
        ] {
            assert_eq!(normalize_kernel_error(message.into()), message);
            assert_eq!(parse_block_reason(message), None);
        }
    }

    #[test]
    fn detects_cloudflare_response_without_matching_normal_page_text() {
        let challenge = r#"<script>window._cf_chl_opt={}</script><script src="/cdn-cgi/challenge-platform/fixture"></script>"#;
        let error = check_cloudflare_page(challenge, Platform::Hanime1).unwrap_err();
        assert_eq!(parse_block_reason(&error), Some(ParseBlockReason::VerificationRequired));
        assert!(check_cloudflare_page("<p>Cloudflare challenge</p>", Platform::Hanime1).is_ok());
    }

    #[test]
    fn route_detection_covers_all_eight_platforms() {
        assert_eq!(detect_platform("https://v.douyin.com/abc/").unwrap(), Platform::Douyin);
        assert_eq!(detect_platform("https://www.bilibili.com/video/BV1xx411c7mD").unwrap(), Platform::Bilibili);
        assert_eq!(detect_platform("https://x.com/user/status/123456").unwrap(), Platform::X);
        assert_eq!(detect_platform("https://www.instagram.com/reel/C12345/").unwrap(), Platform::Instagram);
        assert_eq!(detect_platform("https://www.xiaohongshu.com/explore/65a1b2c3d4e5f60708090a1b").unwrap(), Platform::Xiaohongshu);
        assert_eq!(detect_platform("https://www.youtube.com/watch?v=dQw4w9WgXcQ").unwrap(), Platform::Youtube);
        assert_eq!(detect_platform("https://www.pornhub.com/view_video.php?viewkey=ph64a1b2c3d4e5f").unwrap(), Platform::Pornhub);
        assert_eq!(detect_platform("https://hanime1.me/watch?v=98765").unwrap(), Platform::Hanime1);
        let note = "65a1b2c3d4e5f60708090a1b";
        assert!(detect_platform(&format!("https://a.evilxiaohongshu.com/explore/{note}")).is_err());
        assert!(detect_platform(&format!(
            "https://evil.example\\@www.xiaohongshu.com/explore/{note}"
        ))
        .is_err());
        assert!(extract_sniffable_link(&format!(
            "https://a.evilxiaohongshu.com/explore/{note}"
        ))
        .is_none());
    }

    #[test]
    fn sniff_extracts_valid_shares_and_ignores_noise() {
        let dy = extract_sniffable_link("7.48 复制打开抖音 https://v.douyin.com/rGSuBvJJtOk/ 看看")
            .unwrap();
        assert_eq!(dy.platform, "douyin");
        assert_eq!(dy.target, "https://v.douyin.com/rGSuBvJJtOk/");
        assert!(!dy.is_user_profile);

        assert!(extract_sniffable_link("https://www.douyin.com/user/MS4wLjABAAAA12345").is_none());

        // 绝不误报纯数字验证码、乱码 token、JSON、CDN媒体直链、不支持域名与超长文档
        assert!(extract_sniffable_link("684920").is_none());
        assert!(extract_sniffable_link(r#"{"url":"https://v.douyin.com/abc/"}"#).is_none());
        assert!(extract_sniffable_link("https://upos-sz-mirrorcos.bilivideo.com/a.m4s").is_none());
        assert!(extract_sniffable_link("https://www.douyin.com/video.mp4?a=1").is_none());
        assert!(extract_sniffable_link("https://example.com/watch?v=1").is_none());
        assert!(extract_sniffable_link(&"a".repeat(2050)).is_none());
    }

    #[test]
    fn douyin_direct_api_creds_checks_uifid_and_cookie_cache() {
        let mut ctx = SiteContext::default();
        assert!(!ctx.has_douyin_direct_api_creds());

        ctx.cookie = "sessionid=only_session".into();
        assert!(!ctx.has_douyin_direct_api_creds());

        ctx.cookie = "sessionid=abc; UIFID_TEMP=v2_token".into();
        assert!(ctx.has_douyin_direct_api_creds());

        ctx.cookie.clear();
        let tmp = std::env::temp_dir().join(format!("vdl_dy_creds_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        ctx.dy_profile_dir = tmp.clone();
        assert!(!ctx.has_douyin_direct_api_creds());

        std::fs::write(tmp.join(".cookie_cache_douyin_com.json"), "{}").unwrap();
        assert!(ctx.has_douyin_direct_api_creds());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn effective_cookie_for_uses_profile_cache_and_merges_douyin_uifid() {
        let tmp = std::env::temp_dir().join(format!("vdl_eff_ck_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let ins_dir = tmp.join("edge_profile_ins");
        let dy_dir = tmp.join("edge_profile");
        let bili_dir = tmp.join("edge_profile_bili");
        std::fs::create_dir_all(&ins_dir).unwrap();
        std::fs::create_dir_all(&dy_dir).unwrap();
        std::fs::create_dir_all(&bili_dir).unwrap();

        let now_ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        std::fs::write(
            ins_dir.join(".cookie_cache_instagram_com.json"),
            serde_json::json!({ "ts": now_ts, "cookie": "sessionid=cached_ig; ds_user_id=1" }).to_string(),
        ).unwrap();
        std::fs::write(
            dy_dir.join(".cookie_cache_douyin_com.json"),
            serde_json::json!({ "ts": now_ts, "cookie": "sessionid=old_dy; UIFID_TEMP=cached_uifid" }).to_string(),
        ).unwrap();
        std::fs::write(
            bili_dir.join(".cookie_cache_bilibili_com.json"),
            serde_json::json!({ "ts": now_ts, "cookie": "SESSDATA=cached_bili" }).to_string(),
        ).unwrap();

        let mut ctx = SiteContext {
            ins_profile_dir: ins_dir,
            dy_profile_dir: dy_dir,
            bili_profile_dir: bili_dir,
            ..Default::default()
        };

        // 手填为空时直接复用缓存
        assert_eq!(ctx.effective_cookie_for(Platform::Instagram), "sessionid=cached_ig; ds_user_id=1");
        assert_eq!(ctx.effective_cookie_for(Platform::Bilibili), "SESSDATA=cached_bili");

        // 手填非空（非抖音）优先使用手填值
        ctx.ins_cookie = "sessionid=manual_ig".into();
        assert_eq!(ctx.effective_cookie_for(Platform::Instagram), "sessionid=manual_ig");

        // 抖音手填缺 uifid 时自动合并缓存里的 uifid，并保留手填的 sessionid
        ctx.cookie = "sessionid=new_dy".into();
        let dy_eff = ctx.effective_cookie_for(Platform::Douyin);
        assert!(dy_eff.contains("UIFID_TEMP=cached_uifid"));
        assert!(dy_eff.contains("sessionid=new_dy"));
        assert!(!dy_eff.contains("old_dy"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
