//! Instagram / 小红书 / Hanime1 / YouTube / 禁漫 原生快路径与识别规则。
use crate::douyin::find_key_recursive;
use crate::{check_cloudflare_page, check_http_block, ParseBlockReason};
use regex::Regex;
use serde_json::Value;
use std::time::Duration;
use url::Url;
use vdl_core::domain::{host_is, platform_of_host, Platform, DEFAULT_USER_AGENT, MOBILE_USER_AGENT};
use vdl_core::http_pool::HttpPool;
use vdl_core::models::{clean_cookie, VideoInfo};

pub fn html_unescape(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
}

/// Hanime1 ID 提取与原生页面解析。
pub fn hanime1_video_id(text: &str) -> String {
    let raw = text.trim();
    if let Some(cap) = Regex::new(r"(?i)/watch\?v=([A-Za-z0-9_\-]+)").unwrap().captures(raw) {
        return cap[1].to_string();
    }
    if let Some(cap) = Regex::new(r"^(\d{4,10})$").unwrap().captures(raw) {
        return cap[1].to_string();
    }
    String::new()
}

pub async fn parse_hanime1_fast(pool: &HttpPool, text: &str) -> Result<VideoInfo, String> {
    let vid = hanime1_video_id(text);
    if vid.is_empty() {
        return Err("未能识别 Hanime1 视频 ID".into());
    }
    let page_url = format!("https://hanime1.me/watch?v={vid}");
    let client = pool.client_for(&page_url).map_err(|e| e.to_string())?;
    let resp = client
        .get(&page_url)
        .header("User-Agent", DEFAULT_USER_AGENT)
        .header("Accept", "text/html,application/xhtml+xml,*/*;q=0.8")
        .header("Accept-Language", "zh-TW,zh;q=0.9,en;q=0.8")
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| format!("Hanime1 请求被断开（可能需要浏览器 TLS 指纹）: {e}"))?;
    check_http_block(&resp, Platform::Hanime1)?;
    let status = resp.status();
    let html = resp.text().await.map_err(|e| e.to_string())?;
    check_cloudflare_page(&html, Platform::Hanime1)?;
    if !status.is_success() {
        return Err(format!("Hanime1 返回 HTTP {}", status.as_u16()));
    }
    let tag_re = Regex::new(r"(?i)<source\b[^>]*>").unwrap();
    let src_re = Regex::new(r#"(?i)src="([^"]+)""#).unwrap();
    let size_re = Regex::new(r#"(?i)size="(\d+)""#).unwrap();
    let mut sources: Vec<(u32, String)> = Vec::new();
    for m in tag_re.find_iter(&html) {
        let tag = m.as_str();
        if let Some(sc) = src_re.captures(tag) {
            let u = html_unescape(sc[1].trim());
            if u.to_ascii_lowercase().contains(".mp4") {
                let sz = size_re
                    .captures(tag)
                    .and_then(|c| c[1].parse::<u32>().ok())
                    .unwrap_or(0);
                sources.push((sz, u));
            }
        }
    }
    sources.sort_by_key(|x| std::cmp::Reverse(x.0));
    if sources.is_empty() {
        return Err("Hanime1 页面未解析出 mp4 流（可能命中 Cloudflare 验证）".into());
    }
    let quality_options: Vec<(String, String)> = sources
        .into_iter()
        .map(|(sz, u)| (if sz > 0 { format!("{sz}P") } else { "默认画质".into() }, u))
        .collect();
    let title = Regex::new(r#"(?is)<h3[^>]*id="shareBtn-title"[^>]*>(.*?)</h3>"#)
        .unwrap()
        .captures(&html)
        .map(|c| {
            let stripped = Regex::new(r"<[^>]+>").unwrap().replace_all(&c[1], "");
            html_unescape(stripped.trim())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("hanime1_{vid}"));

    Ok(VideoInfo {
        aweme_id: vid,
        title,
        play_url: quality_options[0].1.clone(),
        play_url_candidates: quality_options.iter().map(|(_, u)| u.clone()).collect(),
        quality: quality_options[0].0.clone(),
        quality_options,
        source: "hanime1".into(),
        ..Default::default()
    })
}

/// 禁漫车号/链接识别（原生快速正则识别；实际切片解码由 jmcomic Sidecar 执行）。
pub fn try_parse_jm(text: &str) -> Option<(&'static str, String)> {
    let raw = text.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(c) = Regex::new(r"(?i)/photo/(\d+)").unwrap().captures(raw) {
        return Some(("photo", c[1].to_string()));
    }
    if let Some(c) = Regex::new(r"(?i)/album/(\d+)").unwrap().captures(raw) {
        return Some(("album", c[1].to_string()));
    }
    if let Some(c) = Regex::new(r"(?i)JM\s*(\d{2,})").unwrap().captures(raw) {
        return Some(("album", c[1].to_string()));
    }
    let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if (2..=10).contains(&compact.len()) && compact.chars().all(|c| c.is_ascii_digit()) {
        return Some(("album", compact));
    }
    None
}

fn check_instagram_landing(url: &Url) -> Result<(), String> {
    if !host_is(url.host_str().unwrap_or_default(), "instagram.com") {
        return Ok(());
    }
    let path = url.path().trim_end_matches('/');
    if path == "/accounts/login" {
        return Err(ParseBlockReason::LoginRequired.error("Instagram 要求登录"));
    }
    if matches!(path, "/challenge" | "/checkpoint" | "/accounts/suspended")
        || path.starts_with("/challenge/")
    {
        return Err(ParseBlockReason::VerificationRequired.error("Instagram 要求安全验证"));
    }
    Ok(())
}

/// Instagram shortcode 快路径（Embed JSON / Meta）。
pub async fn parse_instagram_fast(
    pool: &HttpPool,
    url: &str,
    cookie: &str,
) -> Result<VideoInfo, String> {
    let sc = Regex::new(r"/(?:reel|reels|p)/([A-Za-z0-9_-]+)")
        .unwrap()
        .captures(url)
        .map(|c| c[1].to_string())
        .ok_or_else(|| "无法识别 Instagram 帖子 shortcode".to_string())?;
    let embed_url = format!("https://www.instagram.com/p/{sc}/embed/captioned/");
    let client = pool.client_for(&embed_url).map_err(|e| e.to_string())?;
    let mut req = client
        .get(&embed_url)
        .header("User-Agent", DEFAULT_USER_AGENT)
        .timeout(Duration::from_secs(10));
    let ck = clean_cookie(cookie);
    if !ck.is_empty() {
        req = req.header("Cookie", &ck);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    check_http_block(&resp, Platform::Instagram)?;
    check_instagram_landing(resp.url())?;
    let html = resp.text().await.map_err(|e| e.to_string())?;
    check_cloudflare_page(&html, Platform::Instagram)?;

    if let Some(cap) = Regex::new(r#""video_url"\s*:\s*"([^"]+)""#).unwrap().captures(&html) {
        let vurl = cap[1]
            .replace("\\u0026", "&")
            .replace("\\/", "/");
        if vurl.starts_with("http") {
            return Ok(VideoInfo {
                aweme_id: sc,
                title: "Instagram Video".into(),
                play_url: vurl.clone(),
                play_url_candidates: vec![vurl.clone()],
                quality: "原画质".into(),
                quality_options: vec![("原画质".into(), vurl)],
                source: "instagram".into(),
                ..Default::default()
            });
        }
    }
    Err("Instagram 快路径未命中，转交浏览器/Sidecar".into())
}

/// 小红书 SSR `__INITIAL_STATE__` 零浏览器快路径。
pub async fn parse_xiaohongshu_fast(
    pool: &HttpPool,
    url: &str,
    cookie: &str,
) -> Result<VideoInfo, String> {
    let client = pool.client_for(url).map_err(|e| e.to_string())?;
    let mut req = client
        .get(url)
        .header("User-Agent", MOBILE_USER_AGENT)
        .header("Referer", "https://www.xiaohongshu.com/")
        .timeout(Duration::from_secs(12));
    let ck = clean_cookie(cookie);
    if !ck.is_empty() {
        req = req.header("Cookie", ck);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    check_http_block(&resp, Platform::Xiaohongshu)?;
    let final_url = resp.url().clone();
    let html = resp.text().await.map_err(|e| e.to_string())?;
    check_cloudflare_page(&html, Platform::Xiaohongshu)?;

    // 部分小红书限制落地页仍携带完整笔记数据，先使用本次响应中的可用 SSR。
    let parsed = parse_xiaohongshu_page(&final_url, &html);
    if parsed.is_err() {
        check_xiaohongshu_landing(&final_url)?;
    }
    parsed
}

fn check_xiaohongshu_landing(url: &Url) -> Result<(), String> {
    if platform_of_host(url.as_str()) != Some(Platform::Xiaohongshu) {
        return Ok(());
    }
    let path = url.path().trim_end_matches('/');
    if path == "/website-login/error"
        || url.query_pairs().any(|(key, value)| key == "error_code" && value == "300012")
    {
        return Err(ParseBlockReason::VerificationRequired.error("小红书因网络风险拒绝本次访问"));
    }
    if path.ends_with("/login") || path == "/website-login" {
        return Err(ParseBlockReason::LoginRequired.error("小红书要求登录"));
    }
    Ok(())
}

fn parse_xiaohongshu_page(final_url: &Url, html: &str) -> Result<VideoInfo, String> {
    let note_id = Regex::new(r"([0-9a-fA-F]{24})")
        .unwrap()
        .captures(final_url.as_str())
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "xhs_note".into());
    let marker = "window.__INITIAL_STATE__=";
    let start = html
        .find(marker)
        .ok_or_else(|| "小红书页面未含 __INITIAL_STATE__".to_string())?
        + marker.len();
    let end = html[start..]
        .find("</script>")
        .ok_or_else(|| "小红书状态脚本不完整".to_string())?;
    let json_raw = html[start..start + end]
        .trim()
        .trim_end_matches(';')
        .replace(":undefined", ":null");
    let state: Value = serde_json::from_str(&json_raw).map_err(|e| format!("JSON 解析失败: {e}"))?;
    let note = find_key_recursive(&state, "note")
        .or_else(|| find_key_recursive(&state, "noteCard"))
        .ok_or_else(|| "未找到 note 节点".to_string())?;

    let title = note["title"]
        .as_str()
        .or_else(|| note["desc"].as_str())
        .unwrap_or(&note_id)
        .to_string();
    let author = note["user"]["nickname"].as_str().unwrap_or("").to_string();
    if let Some(streams) = note["video"]["media"]["stream"]["h264"].as_array() {
        if let Some(vurl) = streams.first().and_then(|s| s["masterUrl"].as_str()) {
            return Ok(VideoInfo {
                aweme_id: note_id,
                title,
                author,
                play_url: vurl.to_string(),
                play_url_candidates: vec![vurl.to_string()],
                quality: "原画质".into(),
                quality_options: vec![("原画质".into(), vurl.to_string())],
                source: "xiaohongshu".into(),
                ..Default::default()
            });
        }
    }
    if let Some(imgs) = note["imageList"].as_array() {
        let image_urls: Vec<String> = imgs
            .iter()
            .filter_map(|i| i["urlDefault"].as_str().or_else(|| i["url"].as_str()))
            .map(str::to_string)
            .collect();
        if !image_urls.is_empty() {
            return Ok(VideoInfo {
                aweme_id: note_id,
                title,
                author,
                cover_url: image_urls[0].clone(),
                image_urls,
                is_image: true,
                source: "xiaohongshu".into(),
                ..Default::default()
            });
        }
    }
    Err("小红书快路径未提取到媒体，转交 Sidecar".into())
}

/// 纯 Rust YouTube 格式排序优选算法 (`avc1 > av01 > vp09`)。
pub fn youtube_codec_rank(vcodec: &str) -> u32 {
    let vc = vcodec.to_ascii_lowercase();
    if vc.starts_with("avc1") {
        3
    } else if vc.starts_with("av01") {
        2
    } else if vc.starts_with("vp09") || vc.starts_with("vp9") {
        1
    } else {
        0
    }
}

pub fn youtube_video_id(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;
    if let Some((_, v)) = parsed.query_pairs().find(|(k, _)| k == "v") {
        return Some(v.into_owned());
    }
    parsed
        .path_segments()
        .and_then(|s| s.filter(|p| !p.is_empty()).next_back())
        .map(str::to_string)
}
