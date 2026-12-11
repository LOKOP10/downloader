//! vdl-parsers: 多平台原生高速解析入口 + 自动 Sidecar 降级兜底。
pub mod bilibili;
pub mod douyin;
pub mod other_sites;
pub mod pornhub;
pub mod sidecar;
pub mod x;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use vdl_core::config::AppConfig;
use vdl_core::domain::{extract_first_url, host_is, host_of, host_slice, platform_of_host, Platform};
use vdl_core::http_pool::HttpPool;
use vdl_core::models::VideoInfo;
use vdl_core::paths::RuntimePaths;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SiteContext {
    pub cookie: String,
    pub x_cookie: String,
    pub ins_cookie: String,
    pub bili_cookie: String,
    pub xhs_cookie: String,
    pub jm_cookie: String,
    pub yt_cookie: String,
    pub base_dir: PathBuf,
    pub dy_profile_dir: PathBuf,
    pub x_profile_dir: PathBuf,
    pub ins_profile_dir: PathBuf,
    pub xhs_profile_dir: PathBuf,
    pub jm_profile_dir: PathBuf,
    pub yt_profile_dir: PathBuf,
    pub proxy_mode: String,
    pub proxy_value: String,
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
            jm_cookie: cfg.jm_cookie.clone(),
            yt_cookie: cfg.yt_cookie.clone(),
            base_dir: rt.app_base_dir.clone(),
            dy_profile_dir: prof_root.join("edge_profile"),
            x_profile_dir: prof_root.join("edge_profile_x"),
            ins_profile_dir: prof_root.join("edge_profile_ins"),
            xhs_profile_dir: prof_root.join("edge_profile_xhs"),
            jm_profile_dir: prof_root.join("edge_profile_jm"),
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
            Platform::Jmcomic => &self.jm_cookie,
            Platform::Youtube => &self.yt_cookie,
            Platform::Pornhub | Platform::Hanime1 => "",
        }
    }

    pub fn has_douyin_direct_api_creds(&self) -> bool {
        let has_uifid = self.cookie.split(';').any(|kv| {
            kv.trim().split_once('=').is_some_and(|(k, v)| {
                let low = k.trim().to_ascii_lowercase();
                matches!(low.as_str(), "uifid" | "uifid_temp" | "uifidtemp")
                    && !v.trim().is_empty()
            })
        });
        has_uifid
            || self
                .dy_profile_dir
                .join(".cookie_cache_douyin_com.json")
                .is_file()
    }

    pub fn to_sidecar_json(&self) -> serde_json::Value {
        serde_json::json!({
            "cookie": self.cookie,
            "x_cookie": self.x_cookie,
            "ins_cookie": self.ins_cookie,
            "bili_cookie": self.bili_cookie,
            "xhs_cookie": self.xhs_cookie,
            "jm_cookie": self.jm_cookie,
            "yt_cookie": self.yt_cookie,
            "base_dir": self.base_dir.to_string_lossy(),
            "dy_profile_dir": self.dy_profile_dir.to_string_lossy(),
            "x_profile_dir": self.x_profile_dir.to_string_lossy(),
            "ins_profile_dir": self.ins_profile_dir.to_string_lossy(),
            "xhs_profile_dir": self.xhs_profile_dir.to_string_lossy(),
            "jm_profile_dir": self.jm_profile_dir.to_string_lossy(),
            "yt_profile_dir": self.yt_profile_dir.to_string_lossy(),
            "proxy_mode": self.proxy_mode,
            "proxy_value": self.proxy_value,
        })
    }
}

pub fn detect_platform(text: &str) -> Result<Platform, String> {
    if let Some(url) = extract_first_url(text) {
        if let Some(p) = platform_of_host(&url) {
            return Ok(p);
        }
        if other_sites::try_parse_jm(&url).is_some() {
            return Ok(Platform::Jmcomic);
        }
        let host = host_of(&url);
        return Err(format!(
            "暂不支持该链接（{host}）。目前支持 抖音 / X / Instagram / B站 / 小红书 / YouTube / Pornhub / hanime1 / 禁漫"
        ));
    }
    if other_sites::try_parse_jm(text).is_some() {
        return Ok(Platform::Jmcomic);
    }
    if !pornhub::pornhub_viewkey(text).is_empty() {
        return Ok(Platform::Pornhub);
    }
    if !other_sites::hanime1_video_id(text).is_empty() {
        return Ok(Platform::Hanime1);
    }
    Err("未在文本中检测到链接，请粘贴分享文案、链接或禁漫车号（JM123）".into())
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
        Platform::Jmcomic => "禁漫天堂",
    }
}

/// 未知站点是否值得交给 yt-dlp 兜底：只放行普通网页链接，直链媒体/图片直接拒绝。
fn is_generic_fallback_candidate(url: &str) -> bool {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return false;
    }
    !is_direct_cdn_or_asset_url(url)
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
        "jmapinode",
        "jmapiproxy",
    ];
    let host = host_slice(url);
    if CDN_ONLY_HOSTS.iter().any(|kw| host_is(host, kw)) {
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

    if let Some(url) = extract_first_url(trimmed) {
        if is_direct_cdn_or_asset_url(&url) {
            return None;
        }
        let platform = platform_of_host(&url).or_else(|| {
            let low = url.to_ascii_lowercase();
            (low.contains("/album/") || low.contains("/photo/"))
                .then(|| other_sites::try_parse_jm(&url))
                .flatten()
                .map(|_| Platform::Jmcomic)
        })?;
        let is_user_profile = platform == Platform::Douyin
            && (url.contains("/user/") || url.contains("sec_uid="));
        let raw_text: String = if trimmed.chars().count() <= 400 {
            trimmed.to_string()
        } else {
            url.clone()
        };
        return Some(SniffedLink {
            platform: platform.as_str().to_string(),
            label: platform_display_label(platform).to_string(),
            dedup_key: format!("{}:{}", platform.as_str(), url),
            target: url,
            raw_text,
            is_user_profile,
        });
    }

    // 无 HTTP 链接时，仅识别明确带独立 `JM` 前缀的短禁漫车号，避免纯数字验证码/订单号或英文 token 误报
    if trimmed.chars().count() <= 80 && trimmed.lines().count() <= 2 {
        let lower = trimmed.to_ascii_lowercase();
        let lbytes = lower.as_bytes();
        let mut idx = 0usize;
        while let Some(rel) = lower[idx..].find("jm") {
            let pos = idx + rel;
            let prev_ok = pos == 0 || !lbytes[pos - 1].is_ascii_alphanumeric();
            if prev_ok {
                let after = &lower[pos + 2..];
                let after_trimmed = after.trim_start();
                let digits_len = after_trimmed
                    .bytes()
                    .take_while(|b| b.is_ascii_digit())
                    .count();
                let after_digits = &after_trimmed[digits_len..];
                let next_ok = after_digits
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_ascii_alphanumeric());
                if (2..=10).contains(&digits_len) && next_ok {
                    let digits = &after_trimmed[..digits_len];
                    let canonical = format!("JM{digits}");
                    return Some(SniffedLink {
                        platform: Platform::Jmcomic.as_str().to_string(),
                        label: platform_display_label(Platform::Jmcomic).to_string(),
                        dedup_key: format!("jmcomic:{canonical}"),
                        target: canonical.clone(),
                        raw_text: canonical,
                        is_user_profile: false,
                    });
                }
            }
            idx = pos + 2;
        }
    }

    None
}

/// 解析分享文案或链接：优先走原生零进程毫秒级 Rust 快路径；遇 JS 挑战/登录风控自动落至 Sidecar。
pub async fn parse_share(pool: &HttpPool, text: &str, ctx: &SiteContext) -> Result<VideoInfo, String> {
    // 未内置解析器的站点不直接判死：交给 Sidecar 的 yt-dlp 通用兜底试一次。
    let platform = match detect_platform(text) {
        Ok(p) => p,
        Err(detect_err) => {
            let candidate = extract_first_url(text)
                .filter(|u| is_generic_fallback_candidate(u));
            let Some(_url) = candidate else {
                return Err(detect_err);
            };
            vdl_core::applog::info(
                "parse",
                "未识别平台，交给 yt-dlp 通用兜底解析…".to_string(),
            );
            return match sidecar::parse_via_python_sidecar(
                &ctx.base_dir,
                text,
                ctx.to_sidecar_json(),
            )
            .await
            {
                Ok(info) => {
                    vdl_core::applog::info(
                        "parse",
                        format!(
                            "yt-dlp 兜底解析成功 {}「{}」| 画质 {} 档",
                            info.source,
                            info.title.chars().take(40).collect::<String>(),
                            info.quality_options.len()
                        ),
                    );
                    Ok(info)
                }
                Err(e) => Err(format!("{detect_err}（yt-dlp 兜底也未成功：{e}）")),
            };
        }
    };
    let url_opt = extract_first_url(text);

    // 抖音已缓存 uifid/网页签名凭证时直接走 Sidecar dyapi（纯 HTTP/2 一次性返回全量清晰度与音质信息），
    // 跳过无签名分享页预试与二次增强的冗余往返。
    let mut sidecar_direct_err: Option<String> = None;
    if platform == Platform::Douyin && ctx.has_douyin_direct_api_creds() {
        match sidecar::parse_via_python_sidecar(&ctx.base_dir, text, ctx.to_sidecar_json()).await {
            Ok(info) => {
                vdl_core::applog::info(
                    "parse",
                    format!(
                        "抖音签名直连解析成功 {}「{}」| 画质 {} 档",
                        info.source,
                        info.title.chars().take(40).collect::<String>(),
                        info.quality_options.len()
                    ),
                );
                return Ok(info);
            }
            Err(sc_err) => {
                vdl_core::applog::warn(
                    "parse",
                    format!("抖音签名直连未命中（{sc_err}），切回原生快路径…"),
                );
                sidecar_direct_err = Some(sc_err);
            }
        }
    }

    let fast_res = match platform {
        Platform::Bilibili => {
            let u = url_opt.as_deref().unwrap_or(text);
            bilibili::parse_bilibili(pool, u, &ctx.bili_cookie).await
        }
        Platform::Pornhub => {
            let u = url_opt.as_deref().unwrap_or(text);
            pornhub::parse_pornhub(pool, u).await
        }
        Platform::Douyin => {
            let u = url_opt.as_deref().unwrap_or(text);
            douyin::parse_douyin_fast(pool, u, &ctx.cookie).await
        }
        Platform::X => {
            let u = url_opt.as_deref().unwrap_or(text);
            x::parse_x_fast(pool, u, &ctx.x_cookie).await
        }
        Platform::Instagram => {
            let u = url_opt.as_deref().unwrap_or(text);
            other_sites::parse_instagram_fast(pool, u, &ctx.ins_cookie).await
        }
        Platform::Xiaohongshu => {
            let u = url_opt.as_deref().unwrap_or(text);
            other_sites::parse_xiaohongshu_fast(pool, u, &ctx.xhs_cookie).await
        }
        Platform::Hanime1 => {
            let u = url_opt.as_deref().unwrap_or(text);
            other_sites::parse_hanime1_fast(pool, u).await
        }
        Platform::Youtube => Err("YouTube 需通过 yt-dlp JS 签名求解".into()),
        Platform::Jmcomic => Err("禁漫需通过切片反混淆引擎解析".into()),
    };

    match fast_res {
        Ok(info) => {
            // 若上面尚未尝试签名直连、且存在 uifid 缓存时才做单档增强，避免无缓存时阻塞启动浏览器
            if sidecar_direct_err.is_none()
                && platform == Platform::Douyin
                && !info.is_image
                && info.quality_options.len() <= 1
                && ctx.has_douyin_direct_api_creds()
            {
                if let Ok(rich) = sidecar::parse_via_python_sidecar(
                    &ctx.base_dir,
                    text,
                    ctx.to_sidecar_json(),
                )
                .await
                {
                    if rich.quality_options.len() > info.quality_options.len() {
                        vdl_core::applog::info(
                            "parse",
                            format!(
                                "抖音画质增强完成「{}」| {} → {} 档",
                                rich.title.chars().take(36).collect::<String>(),
                                info.quality_options.len(),
                                rich.quality_options.len()
                            ),
                        );
                        return Ok(rich);
                    }
                }
            }
            vdl_core::applog::info(
                "parse",
                format!(
                    "原生解析成功 {}「{}」| 画质 {} 档",
                    info.source,
                    info.title.chars().take(40).collect::<String>(),
                    info.quality_options.len()
                ),
            );
            Ok(info)
        }
        Err(native_err) => {
            if let Some(sc_err) = sidecar_direct_err {
                let msg = format!("{native_err}（兜底提示：{sc_err}）");
                vdl_core::applog::error("parse", &msg);
                return Err(msg);
            }
            vdl_core::applog::warn(
                "parse",
                format!("原生快路径未命中（{native_err}），切入 Sidecar 引擎解析…"),
            );
            match sidecar::parse_via_python_sidecar(&ctx.base_dir, text, ctx.to_sidecar_json()).await {
                Ok(info) => {
                    vdl_core::applog::info(
                        "parse",
                        format!(
                            "Sidecar 解析成功 {}「{}」| 画质 {} 档",
                            info.source,
                            info.title.chars().take(40).collect::<String>(),
                            info.quality_options.len()
                        ),
                    );
                    Ok(info)
                }
                Err(sidecar_err) => {
                    let msg = format!("{native_err}（兜底提示：{sidecar_err}）");
                    vdl_core::applog::error("parse", &msg);
                    Err(msg)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_detection_covers_all_9_platforms() {
        assert_eq!(detect_platform("https://v.douyin.com/abc/").unwrap(), Platform::Douyin);
        assert_eq!(detect_platform("https://www.bilibili.com/video/BV1xx411c7mD").unwrap(), Platform::Bilibili);
        assert_eq!(detect_platform("https://x.com/user/status/123456").unwrap(), Platform::X);
        assert_eq!(detect_platform("https://www.instagram.com/reel/C12345/").unwrap(), Platform::Instagram);
        assert_eq!(detect_platform("https://www.xiaohongshu.com/explore/65a1b2c3d4e5f60708090a1b").unwrap(), Platform::Xiaohongshu);
        assert_eq!(detect_platform("https://www.youtube.com/watch?v=dQw4w9WgXcQ").unwrap(), Platform::Youtube);
        assert_eq!(detect_platform("https://www.pornhub.com/view_video.php?viewkey=ph64a1b2c3d4e5f").unwrap(), Platform::Pornhub);
        assert_eq!(detect_platform("https://hanime1.me/watch?v=98765").unwrap(), Platform::Hanime1);
        assert_eq!(detect_platform("JM422866").unwrap(), Platform::Jmcomic);
    }

    #[test]
    fn sniff_extracts_valid_shares_and_ignores_noise() {
        let dy = extract_sniffable_link("7.48 复制打开抖音 https://v.douyin.com/rGSuBvJJtOk/ 看看")
            .unwrap();
        assert_eq!(dy.platform, "douyin");
        assert_eq!(dy.target, "https://v.douyin.com/rGSuBvJJtOk/");
        assert!(!dy.is_user_profile);

        let user = extract_sniffable_link("https://www.douyin.com/user/MS4wLjABAAAA12345").unwrap();
        assert!(user.is_user_profile);

        let jm = extract_sniffable_link("车号 jm422866").unwrap();
        assert_eq!(jm.platform, "jmcomic");
        assert_eq!(jm.target, "JM422866");

        // 绝不误报纯数字验证码、乱码 token、JSON、CDN媒体直链、不支持域名与超长文档
        assert!(extract_sniffable_link("684920").is_none());
        assert!(extract_sniffable_link("xxjm123abc").is_none());
        assert!(extract_sniffable_link("jm12abc").is_none());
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
}
