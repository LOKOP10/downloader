//! Instagram / 小红书 / Hanime1 / YouTube 原生快路径与识别规则。
use crate::douyin::find_key_recursive;
use crate::{
    check_cloudflare_page, check_http_block, read_json_limited, read_text_limited, ParseBlockReason,
    MAX_RESPONSE_BYTES,
};
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::LazyLock;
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
    let html = read_text_limited(resp, MAX_RESPONSE_BYTES)
        .await
        .map_err(|e| e.to_string())?;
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

const IG_APP_ID: &str = "936619743392459";
const IG_MOBILE_UA: &str = "Instagram 275.0.0.27.98 Android (33/13; 280dpi; 720x1423; Xiaomi; Redmi 7; onclite; qcom; en_US; 458229237)";
const IG_GQL_DOC_ID: &str = "8845758582119845";

static IG_SHORTCODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/(?:reel|reels|p)/([A-Za-z0-9_-]+)").unwrap());
static IG_REEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)/reels?/").unwrap());
static IG_EMBED_INIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)"init",\[\],\[(.*?)\]\],"#).unwrap());
static IG_VIDEO_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""video_url"\s*:\s*"([^"]+)""#).unwrap());
static IG_LSD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\["LSD",.*?\{"token":"([^"]+)"\}"#).unwrap());
static IG_CSRF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""csrf_token":"([^"]+)""#).unwrap());
static IG_OG_VIDEO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<meta[^>]+property=["']og:video["'][^>]+content=["']([^"]+)["']"#).unwrap());
static IG_OG_TITLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<meta[^>]+property=["']og:title["'][^>]+content=["']([^"]+)["']"#).unwrap());
static IG_OG_IMAGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<meta[^>]+property=["']og:image["'][^>]+content=["']([^"]+)["']"#).unwrap());
static IG_DISPLAY_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""display_url"\s*:\s*"([^"]+)""#).unwrap());

fn extract_cookie_value(cookie: &str, name: &str) -> Option<String> {
    cookie.split(';').find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        let val = v.trim();
        (k.trim() == name && !val.is_empty()).then(|| val.to_string())
    })
}

fn clean_ig_url(raw: &str) -> String {
    raw.replace("\\u0026", "&")
        .replace("\\u002F", "/")
        .replace("\\u002f", "/")
        .replace("\\/", "/")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

pub fn ig_media_id_from_shortcode(shortcode: &str) -> Option<String> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    if shortcode.is_empty() {
        return None;
    }
    let mut n: u128 = 0;
    for byte in shortcode.bytes() {
        let idx = ALPHABET.iter().position(|&b| b == byte)? as u128;
        n = n.checked_mul(64)?.checked_add(idx)?;
    }
    Some(n.to_string())
}

#[derive(Debug, Default)]
struct IgNode {
    title: String,
    author: String,
    cover: String,
    duration_ms: u64,
    like: u64,
    comment: u64,
    quality_options: Vec<(String, String)>,
    image_urls: Vec<String>,
}

fn media_number(value: &Value) -> u64 {
    value.as_u64().or_else(|| value.as_str()?.trim().parse().ok()).unwrap_or(0)
}

fn http_media_url(raw: &str) -> bool {
    Url::parse(raw).is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
}

fn ig_media_options(item: &Value) -> Vec<(String, String)> {
    let mut versions = Vec::new();
    let mut add = |raw: &Value, dimensions: &Value| {
        if let Some(url) = raw.as_str().map(clean_ig_url).filter(|u| http_media_url(u)) {
            let w = media_number(&dimensions["width"]);
            let h = media_number(&dimensions["height"]);
            versions.push((w, h, url));
        }
    };
    for variant in item["video_versions"].as_array().into_iter().flatten() {
        add(&variant["url"], variant);
    }
    add(&item["video_url"], &item["dimensions"]);
    versions.sort_by_key(|&(w, h, _)| std::cmp::Reverse((w.min(h), w.max(h))));
    let mut seen = HashSet::new();
    versions.into_iter().filter_map(|(w, h, url)| {
        if !seen.insert(url.clone()) { return None; }
        let label = if w > 0 && h > 0 { format!("{w}×{h}") } else { "默认画质".into() };
        Some((label, url))
    }).collect()
}

fn ig_node_from_item(item: &Value, shortcode: &str) -> Option<IgNode> {
    let obj = item.as_object()?;
    let code = obj.get("code").and_then(Value::as_str).unwrap_or("");
    if !code.is_empty() && code != shortcode {
        return None;
    }

    let mut node = IgNode::default();
    node.quality_options = ig_media_options(item);

    if let Some(cands) = item["image_versions2"]["candidates"].as_array() {
        if let Some(cu) = cands.first().and_then(|c| c["url"].as_str()) {
            node.cover = clean_ig_url(cu);
        }
    }

    if let Some(carousel) = item["carousel_media"].as_array() {
        let mut imgs = Vec::new();
        for c in carousel {
            if node.quality_options.is_empty() {
                node.quality_options = ig_media_options(c);
            }
            if let Some(cc) = c["image_versions2"]["candidates"].as_array() {
                if let Some(iu) = cc.first().and_then(|x| x["url"].as_str()) {
                    let clean = clean_ig_url(iu);
                    if !clean.is_empty() {
                        imgs.push(clean);
                    }
                }
            }
        }
        node.image_urls = imgs;
    }

    node.like = item["like_count"].as_u64().unwrap_or(0);
    node.comment = item["comment_count"].as_u64().unwrap_or(0);
    node.duration_ms = item["video_duration"]
        .as_f64()
        .filter(|&d| d > 0.0)
        .map(|d| (d * 1000.0).round() as u64)
        .unwrap_or(0);
    node.title = item["caption"]["text"]
        .as_str()
        .or_else(|| item["caption"].as_str())
        .unwrap_or("")
        .to_string();
    node.author = item["user"]["username"]
        .as_str()
        .or_else(|| item["user"]["full_name"].as_str())
        .unwrap_or("")
        .to_string();
    Some(node)
}

fn ig_node_from_gql(media: &Value, shortcode: &str) -> Option<IgNode> {
    let obj = media.as_object()?;
    if obj.is_empty() {
        return None;
    }
    let code = obj
        .get("shortcode")
        .or_else(|| obj.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !code.is_empty() && code != shortcode {
        return None;
    }

    let mut node = IgNode::default();
    node.quality_options = ig_media_options(media);

    if let Some(edges) = media["edge_sidecar_to_children"]["edges"].as_array() {
        let mut imgs = Vec::new();
        for edge in edges {
            let child = &edge["node"];
            if node.quality_options.is_empty() && child["is_video"].as_bool() == Some(true) {
                node.quality_options = ig_media_options(child);
            }
            if let Some(du) = child["display_url"].as_str().map(clean_ig_url).filter(|u| !u.is_empty()) {
                imgs.push(du);
            }
        }
        node.image_urls = imgs;
    }

    node.cover = media["display_url"]
        .as_str()
        .or_else(|| media["thumbnail_src"].as_str())
        .map(clean_ig_url)
        .unwrap_or_default();
    node.duration_ms = media["video_duration"]
        .as_f64()
        .filter(|&d| d > 0.0)
        .map(|d| (d * 1000.0).round() as u64)
        .unwrap_or(0);
    node.author = media["owner"]["username"].as_str().unwrap_or("").to_string();
    node.title = media["edge_media_to_caption"]["edges"]
        .as_array()
        .and_then(|e| e.first())
        .and_then(|e| e["node"]["text"].as_str())
        .unwrap_or("")
        .to_string();
    node.like = media["edge_media_preview_like"]["count"].as_u64().unwrap_or(0);
    node.comment = media["edge_media_to_comment"]["count"].as_u64().unwrap_or(0);
    Some(node)
}

fn ig_node_to_video_info(node: IgNode, shortcode: &str, is_reel: bool) -> Option<VideoInfo> {
    if is_reel && node.quality_options.is_empty() {
        return None;
    }
    let has_video = !node.quality_options.is_empty();
    let image_urls = if !node.image_urls.is_empty() {
        node.image_urls
    } else if !has_video && !node.cover.is_empty() {
        vec![node.cover.clone()]
    } else {
        Vec::new()
    };
    if !has_video && image_urls.is_empty() {
        return None;
    }

    let cover_url = if !node.cover.is_empty() {
        node.cover
    } else {
        image_urls.first().cloned().unwrap_or_default()
    };

    if has_video {
        let play_url = node.quality_options[0].1.clone();
        let quality = node.quality_options[0].0.clone();
        let play_url_candidates = node.quality_options.iter().map(|(_, u)| u.clone()).collect();
        return Some(VideoInfo {
            aweme_id: shortcode.to_string(),
            title: node.title,
            author: node.author,
            cover_url,
            play_url,
            play_url_candidates,
            quality,
            quality_options: node.quality_options,
            source: "instagram".into(),
            duration: node.duration_ms,
            digg_count: node.like,
            comment_count: node.comment,
            ..Default::default()
        });
    }

    Some(VideoInfo {
        aweme_id: shortcode.to_string(),
        title: node.title,
        author: node.author,
        cover_url,
        image_urls,
        is_image: true,
        source: "instagram".into(),
        digg_count: node.like,
        comment_count: node.comment,
        ..Default::default()
    })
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

fn check_ig_response(resp: &reqwest::Response) -> Result<(), String> {
    check_http_block(resp, Platform::Instagram)?;
    check_instagram_landing(resp.url())
}

fn check_ig_body(data: &Value) -> Result<(), String> {
    match data["message"].as_str() {
        Some("login_required") => Err(ParseBlockReason::LoginRequired.error("Instagram 要求登录")),
        Some("challenge_required" | "checkpoint_required") => {
            Err(ParseBlockReason::VerificationRequired.error("Instagram 要求安全验证"))
        }
        Some("rate_limit_error" | "feedback_required") => {
            Err(ParseBlockReason::RateLimited.error("Instagram 要求暂停请求"))
        }
        _ => Ok(()),
    }
}

fn parse_ig_embed_html(html: &str, shortcode: &str, is_reel: bool) -> Option<VideoInfo> {
    let mut embed_obj = IG_EMBED_INIT_RE
        .captures(html)
        .and_then(|cap| serde_json::from_str::<Value>(&cap[1]).ok());
    if embed_obj.is_none() {
        if let Some(pos) = html.find("\"contextJSON\"") {
            let start = html[..pos].rfind('{').unwrap_or(0);
            embed_obj = extract_braced_json_object(html, start, 500_000);
        }
    }
    if let Some(embed_data) = embed_obj {
        if let Some(ctx_raw) = embed_data["contextJSON"].as_str() {
            if let Ok(ctx_obj) = serde_json::from_str::<Value>(ctx_raw) {
                let gql_media = ctx_obj["gql_data"]
                    .get("shortcode_media")
                    .or_else(|| ctx_obj["gql_data"].get("xdt_shortcode_media"))
                    .unwrap_or(&Value::Null);
                if let Some(node) = ig_node_from_gql(gql_media, shortcode) {
                    if let Some(info) = ig_node_to_video_info(node, shortcode, is_reel) {
                        return Some(info);
                    }
                }
            }
        }
    }

    if let Some(cap) = IG_VIDEO_URL_RE.captures(html) {
        let vurl = clean_ig_url(&cap[1]);
        if vurl.starts_with("http") {
            return Some(VideoInfo {
                aweme_id: shortcode.to_string(),
                title: "Instagram Video".into(),
                play_url: vurl.clone(),
                play_url_candidates: vec![vurl.clone()],
                quality: "默认画质".into(),
                quality_options: vec![("默认画质".into(), vurl)],
                source: "instagram".into(),
                ..Default::default()
            });
        }
    }
    None
}

fn parse_ig_page_meta_fallback(html: &str, shortcode: &str, is_reel: bool) -> Option<VideoInfo> {
    let mut node = IgNode::default();
    if let Some(mt) = IG_OG_TITLE_RE.captures(html) {
        let raw_title = html_unescape(&mt[1]);
        if let Some((author, body)) = raw_title.split_once(" on Instagram:") {
            node.author = author.trim().to_string();
            node.title = body.trim().trim_matches('"').to_string();
        } else {
            node.title = raw_title;
        }
    }
    if let Some(mc) = IG_OG_IMAGE_RE.captures(html) {
        node.cover = clean_ig_url(&mc[1]);
    }
    // 多组候选要核对短码或默认地址。只有一组且没有额外标识时，保留原来的单作品兼容。
    let fallback = IG_OG_VIDEO_RE.captures(html)
        .map(|m| clean_ig_url(&m[1])).filter(|u| http_media_url(u));
    let indices: Vec<_> = html.match_indices("\"video_versions\"").take(24).collect();
    for &(idx, _) in &indices {
        let Some(start) = html[..idx].rfind('{') else { continue };
        let Some(item) = extract_braced_json_object(html, start, 160_000) else { continue };
        let code = item["shortcode"].as_str().or_else(|| item["code"].as_str());
        if code.is_some_and(|c| c != shortcode) { continue; }
        let options = ig_media_options(&item);
        let matches_default = options.iter().any(|(_,u)| fallback.as_ref() == Some(u));
        let standalone = indices.len() == 1 && code.is_none() && fallback.is_none();
        if !options.is_empty() && (code == Some(shortcode) || matches_default || standalone) {
            node.quality_options = options;
            break;
        }
    }
    if let Some(url) = fallback {
        if !node.quality_options.iter().any(|(_,u)| *u == url) {
            node.quality_options.push(("默认画质".into(),url));
        }
    }
    if !node.quality_options.is_empty() {
        return ig_node_to_video_info(node, shortcode, is_reel);
    }

    if !is_reel {
        let imgs: Vec<String> = IG_DISPLAY_URL_RE
            .captures_iter(html)
            .map(|c| clean_ig_url(&c[1]))
            .filter(|u| u.starts_with("http"))
            .collect();
        if !imgs.is_empty() {
            node.image_urls = imgs;
            return ig_node_to_video_info(node, shortcode, is_reel);
        }
    }
    None
}

async fn parse_instagram_fast_with_bases(
    pool: &HttpPool,
    url: &str,
    cookie: &str,
    api_base: &str,
    web_base: &str,
) -> Result<VideoInfo, String> {
    let sc = IG_SHORTCODE_RE
        .captures(url)
        .map(|c| c[1].to_string())
        .ok_or_else(|| "无法识别 Instagram 帖子 shortcode".to_string())?;
    let is_reel = IG_REEL_RE.is_match(url);
    let ck = clean_cookie(cookie);

    // 1) Mobile API（带 sessionid 时稳定取高清与 Carousel）
    if extract_cookie_value(&ck, "sessionid").is_some() {
        if let Some(media_id) = ig_media_id_from_shortcode(&sc) {
            let info_url = format!("{api_base}/api/v1/media/{media_id}/info/");
            if let Ok(client) = pool.client_for(&info_url) {
                if let Ok(resp) = client
                    .get(&info_url)
                    .header("User-Agent", IG_MOBILE_UA)
                    .header("x-ig-app-id", IG_APP_ID)
                    .header("Cookie", &ck)
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                {
                    check_ig_response(&resp)?;
                    if resp.status().is_success() {
                        if let Ok(data) = read_json_limited::<Value>(resp, MAX_RESPONSE_BYTES).await {
                            check_ig_body(&data)?;
                            if let Some(first) = data["items"].as_array().and_then(|a| a.first()) {
                                if let Some(node) = ig_node_from_item(first, &sc) {
                                    if let Some(info) = ig_node_to_video_info(node, &sc, is_reel) {
                                        return Ok(info);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 2) 只请求一次嵌入页。明确拒绝后直接结束，不切换身份重试。
    let embed_url = format!("{web_base}/p/{sc}/embed/captioned/");
    {
        let client = pool.client_for(&embed_url).map_err(|e| e.to_string())?;
        let mut req = client
            .get(&embed_url)
            .header("User-Agent", DEFAULT_USER_AGENT)
            .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
            .header("Accept-Language", "en-US,en;q=0.9")
            .timeout(Duration::from_secs(10));
        if !ck.is_empty() {
            req = req.header("Cookie", &ck);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        check_ig_response(&resp)?;
        let status = resp.status();
        let html = read_text_limited(resp, MAX_RESPONSE_BYTES)
            .await
            .map_err(|e| e.to_string())?;
        check_cloudflare_page(&html, Platform::Instagram)?;
        if status.is_success() {
            if let Some(info) = parse_ig_embed_html(&html, &sc, is_reel) {
                return Ok(info);
            }
        }
    }

    // 3) 公开页已经包含视频时不再发起补充请求。
    let page_url = format!("{web_base}/p/{sc}/");
    {
        let client = pool.client_for(&page_url).map_err(|e| e.to_string())?;
        let mut req = client
            .get(&page_url)
            .header("User-Agent", DEFAULT_USER_AGENT)
            .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
            .header("Accept-Language", "en-US,en;q=0.9")
            .timeout(Duration::from_secs(10));
        if !ck.is_empty() {
            req = req.header("Cookie", &ck);
        }
        let page_resp = req.send().await.map_err(|e| e.to_string())?;
        check_ig_response(&page_resp)?;
        if !page_resp.status().is_success() {
            return Err(format!("Instagram 快路径未命中（HTTP {}）", page_resp.status().as_u16()));
        }
        let html = read_text_limited(page_resp, MAX_RESPONSE_BYTES)
            .await
            .map_err(|e| e.to_string())?;
        check_cloudflare_page(&html, Platform::Instagram)?;
        if html.is_empty() {
            return Err("Instagram 快路径未命中，页面为空".into());
        }
        let metadata = match parse_ig_page_meta_fallback(&html, &sc, is_reel) {
            Some(info) if !info.is_image => return Ok(info),
            other => other,
        };

        let lsd = IG_LSD_RE.captures(&html).map(|c| c[1].to_string()).unwrap_or_default();
        let csrf = IG_CSRF_RE.captures(&html).map(|c| c[1].to_string()).unwrap_or_default();
        let gql_url = format!("{web_base}/graphql/query");
        let vars = serde_json::json!({
            "shortcode": sc,
            "fetch_tagged_user_count": Value::Null,
            "hoisted_comment_id": Value::Null,
            "hoisted_reply_id": Value::Null,
        })
        .to_string();
        let form_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("lsd", lsd.as_str())
            .append_pair("fb_api_caller_class", "RelayModern")
            .append_pair("fb_api_req_friendly_name", "PolarisPostActionLoadPostQueryQuery")
            .append_pair("variables", vars.as_str())
            .append_pair("server_timestamps", "true")
            .append_pair("doc_id", IG_GQL_DOC_ID)
            .finish();
        let mut gql_req = client
            .post(&gql_url)
            .header("User-Agent", DEFAULT_USER_AGENT)
            .header("x-ig-app-id", IG_APP_ID)
            .header("x-asbd-id", "129477")
            .header("X-FB-Friendly-Name", "PolarisPostActionLoadPostQueryQuery")
            .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("Referer", &page_url)
            .timeout(Duration::from_secs(10))
            .body(form_body);
        if !lsd.is_empty() {
            gql_req = gql_req.header("X-FB-LSD", &lsd);
        }
        if !csrf.is_empty() {
            gql_req = gql_req.header("X-CSRFToken", &csrf);
        }
        let eff_ck = if !ck.is_empty() {
            ck.to_string()
        } else if !csrf.is_empty() {
            format!("csrftoken={csrf}")
        } else {
            String::new()
        };
        if !eff_ck.is_empty() {
            gql_req = gql_req.header("Cookie", &eff_ck);
        }
        if let Ok(gql_resp) = gql_req.send().await {
            check_ig_response(&gql_resp)?;
            if gql_resp.status().is_success() {
                if let Ok(gdata) = read_json_limited::<Value>(gql_resp, MAX_RESPONSE_BYTES).await {
                    check_ig_body(&gdata)?;
                    let media = gdata["data"]
                        .get("xdt_shortcode_media")
                        .or_else(|| gdata["data"].get("shortcode_media"))
                        .unwrap_or(&Value::Null);
                    if let Some(node) = ig_node_from_gql(media, &sc) {
                        if let Some(info) = ig_node_to_video_info(node, &sc, is_reel) {
                            return Ok(info);
                        }
                    }
                }
            }
        }

        if let Some(info) = metadata {
            return Ok(info);
        }
    }
    Err("Instagram 公开页面未提供可用媒体".into())
}

/// Instagram shortcode 三层纯 HTTP 快路径（Mobile Info API → Embed HTML → Web GraphQL）。
pub async fn parse_instagram_fast(
    pool: &HttpPool,
    url: &str,
    cookie: &str,
) -> Result<VideoInfo, String> {
    parse_instagram_fast_with_bases(
        pool,
        url,
        cookie,
        "https://i.instagram.com",
        "https://www.instagram.com",
    )
    .await
}

static XHS_NOTE_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/(?:explore|discovery/item|item)/([0-9a-fA-F]{24})").unwrap());
static XHS_HEX24_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([0-9a-fA-F]{24})").unwrap());
static XHS_LANDING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)https?://(?:www\.)?xiaohongshu\.com/(?:explore|discovery/item|item)/[0-9a-fA-F]{24}[^"'\s<>]*xsec_token=[^\s"'<>)]+"#).unwrap()
});
static XHS_DETAIL_NOTE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""note"\s*:\s*\{"#).unwrap());
static XHS_OG_TITLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<meta[^>]+property=["']og:title["'][^>]+content=["']([^"]*)["']"#).unwrap());
static XHS_OG_DESC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<meta[^>]+property=["']og:description["'][^>]+content=["']([^"]*)["']"#).unwrap());
static XHS_OG_VIDEO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<meta[^>]+property=["']og:video["'][^>]+content=["']([^"]*)["']"#).unwrap());
static XHS_OG_TIME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<meta[^>]+property=["']og:videotime["'][^>]+content=["']([^"]*)["']"#).unwrap());
static XHS_OG_IMAGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<meta[^>]+property=["']og:image["'][^>]+content=["']([^"]*)["']"#).unwrap());
static XHS_OG_LIKE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<meta[^>]+property=["']og:xhs:note_like["'][^>]+content=["']([^"]*)["']"#).unwrap());
static XHS_OG_COMMENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<meta[^>]+property=["']og:xhs:note_comment["'][^>]+content=["']([^"]*)["']"#).unwrap());
static XHS_OG_COLLECT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<meta[^>]+property=["']og:xhs:note_collect["'][^>]+content=["']([^"]*)["']"#).unwrap());

fn extract_xhs_ids(raw_url: &str) -> (String, String) {
    let mut note_id = XHS_NOTE_PATH_RE
        .captures(raw_url)
        .map(|c| c[1].to_string())
        .unwrap_or_default();
    let parsed = Url::parse(raw_url).ok();
    if note_id.is_empty() {
        if let Some(ref u) = parsed {
            if let Some(c) = XHS_HEX24_RE.captures(u.path()) {
                note_id = c[1].to_string();
            }
        }
    }
    let mut token = String::new();
    if let Some(ref u) = parsed {
        if let Some((_, v)) = u.query_pairs().find(|(k, _)| k == "xsec_token") {
            token = v.into_owned();
        }
        if token.is_empty() {
            if let Some(frag) = u.fragment() {
                for (k, v) in url::form_urlencoded::parse(frag.as_bytes()) {
                    if k == "xsec_token" {
                        token = v.into_owned();
                        break;
                    }
                }
            }
        }
    }
    (note_id, token)
}

fn normalize_xhs_url(raw: &str) -> String {
    let mut u = raw
        .replace("\\u002F", "/")
        .replace("\\u002f", "/")
        .replace("\\u0026", "&")
        .replace("\\/", "/")
        .replace("&amp;", "&")
        .trim()
        .to_string();
    u = u.replace('\\', "");
    if u.starts_with("//") {
        u = format!("https:{u}");
    } else if let Some(rest) = u.strip_prefix("http://") {
        if !rest.starts_with("127.0.0.1") && !rest.starts_with("localhost") {
            u = format!("https://{rest}");
        }
    }
    u
}

fn parse_xhs_count(val: &Value) -> u64 {
    if let Some(n) = val.as_u64() {
        return n;
    }
    if let Some(f) = val.as_f64() {
        return f.max(0.0) as u64;
    }
    let s = val.as_str().unwrap_or("").trim().replace(',', "");
    if s.is_empty() {
        return 0;
    }
    if let Some(num) = s.strip_suffix('亿') {
        return num.trim().parse::<f64>().map(|v| (v * 100_000_000.0) as u64).unwrap_or(0);
    }
    if let Some(num) = s.strip_suffix('万').or_else(|| s.strip_suffix('w')).or_else(|| s.strip_suffix('W')) {
        return num.trim().parse::<f64>().map(|v| (v * 10_000.0) as u64).unwrap_or(0);
    }
    s.parse::<f64>().map(|v| v.max(0.0) as u64).unwrap_or(0)
}

fn parse_xhs_duration_text(text: &str) -> u64 {
    let parts: Vec<u64> = text
        .trim()
        .split(':')
        .filter_map(|p| p.trim().parse::<f64>().ok().map(|f| f.max(0.0) as u64))
        .collect();
    if parts.is_empty() {
        return 0;
    }
    let mut sec = 0u64;
    for p in parts {
        sec = sec.saturating_mul(60).saturating_add(p);
    }
    sec.saturating_mul(1000)
}

/// 清洗小红书内联 JS 对象字面量：仅在引号字符串外把 `undefined`/`NaN`/`Infinity` 替换为 `null`。
fn clean_xhs_js_json(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let mut esc = false;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            let ch = raw[i..].chars().next().unwrap();
            out.push(ch);
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == q {
                quote = None;
            }
            i += ch.len_utf8();
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
            out.push(b as char);
            i += 1;
            continue;
        }
        let prev_ident = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if !prev_ident {
            let mut matched = None;
            for kw in ["undefined", "NaN", "Infinity"] {
                if raw[i..].starts_with(kw) {
                    let after = i + kw.len();
                    let next_ident = after < bytes.len()
                        && (bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
                    if !next_ident {
                        matched = Some(kw.len());
                        break;
                    }
                }
            }
            if let Some(len) = matched {
                out.push_str("null");
                i += len;
                continue;
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn extract_braced_delimited(html: &str, start_pos: usize, open: u8, close: u8, limit: usize) -> Option<&str> {
    let start = html[start_pos..].find(open as char).map(|o| start_pos + o)?;
    let bytes = html.as_bytes();
    let max_end = bytes.len().min(start.saturating_add(limit));
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut esc = false;

    for (rel, &b) in bytes[start..max_end].iter().enumerate() {
        if let Some(q) = quote {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == q {
                quote = None;
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(&html[start..=start + rel]);
            }
        }
    }
    None
}

fn extract_braced_json_object(html: &str, start_pos: usize, limit: usize) -> Option<Value> {
    let slice = extract_braced_delimited(html, start_pos, b'{', b'}', limit)?;
    let cleaned = clean_xhs_js_json(slice);
    serde_json::from_str::<Value>(&cleaned).ok().filter(Value::is_object)
}

fn xhs_card_to_info(card: &Value, expected_note_id: &str) -> Option<VideoInfo> {
    let obj = card.as_object()?;
    let got_id = obj
        .get("noteId")
        .or_else(|| obj.get("note_id"))
        .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_u64().map(|n| n.to_string())))
        .unwrap_or_default();
    if !expected_note_id.is_empty() && !got_id.is_empty() && got_id != expected_note_id {
        return None;
    }
    let aweme_id = if !got_id.is_empty() {
        got_id
    } else if !expected_note_id.is_empty() {
        expected_note_id.to_string()
    } else {
        "xhs_note".into()
    };

    let raw_title = card["title"].as_str().unwrap_or("").trim();
    let desc = card["desc"].as_str().unwrap_or("").trim();
    let title = if !raw_title.is_empty() {
        raw_title.to_string()
    } else if !desc.is_empty() {
        desc.chars().take(60).collect()
    } else {
        aweme_id.clone()
    };

    let author = card["user"]["nickname"].as_str()
        .filter(|name| !name.is_empty())
        .or_else(|| card["user"]["nickName"].as_str())
        .unwrap_or_default().to_string();
    let author_uid = card["user"]["userId"]
        .as_str()
        .or_else(|| card["user"]["user_id"].as_str())
        .unwrap_or("")
        .to_string();

    let ii = &card["interactInfo"];
    let digg_count = parse_xhs_count(&ii["likedCount"]);
    let comment_count = parse_xhs_count(&ii["commentCount"]);
    let collected = parse_xhs_count(&ii["collectedCount"]);
    let share_count = if collected > 0 {
        collected
    } else {
        parse_xhs_count(&ii["shareCount"])
    };
    let create_time = card["time"]
        .as_u64()
        .or_else(|| card["time"].as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        .unwrap_or(0);

    let imgs = card["imageList"].as_array();
    let mut cover_url = imgs
        .and_then(|arr| arr.first())
        .and_then(|first| {
            first["urlDefault"]
                .as_str()
                .or_else(|| first["urlPre"].as_str())
                .or_else(|| first["url"].as_str())
        })
        .map(normalize_xhs_url)
        .unwrap_or_default();

    let dur_sec = card["video"]["capa"]["duration"]
        .as_f64()
        .or_else(|| card["video"]["media"]["video"]["duration"].as_f64())
        .unwrap_or(0.0);
    let duration = if dur_sec > 0.0 {
        (dur_sec * 1000.0).round() as u64
    } else {
        0
    };

    // 同一分辨率可以有不同编码。移动端流的 duration 为毫秒，笔记级时长仅精确到秒。
    if let Some(stream_map) = card["video"]["media"]["stream"].as_object() {
        let mut streams = Vec::new();
        for (kind, items) in stream_map {
            for item in items.as_array().into_iter().flatten() {
                let mut seen = HashSet::new();
                let mut urls = std::iter::once(&item["masterUrl"])
                    .chain(item["backupUrls"].as_array().into_iter().flatten())
                    .filter_map(Value::as_str)
                    .map(normalize_xhs_url)
                    .filter(|u| http_media_url(u) && seen.insert(u.clone()));
                let Some(url) = urls.next() else { continue };
                let w = media_number(&item["width"]);
                let h = media_number(&item["height"]);
                let fps = media_number(&item["fps"]);
                let size = media_number(&item["size"]);
                let bitrate = media_number(&item["videoBitrate"]).max(media_number(&item["bitrate"]));
                let codec = item["videoCodec"].as_str().unwrap_or(kind).trim().to_ascii_lowercase();
                let mut label = match (w, h) {
                    (0,0) => "视频".into(),
                    (0,h) => format!("{h}p"),
                    (w,0) => format!("宽 {w}px"),
                    _ => format!("{w}×{h}"),
                };
                match codec.as_str() {
                    "h265" | "hevc" | "hev1" => label.push_str(" (H.265)"),
                    "h264" | "avc" | "avc1" => label.push_str(" (H.264)"),
                    "h266" | "vvc" => label.push_str(" (H.266)"),
                    "av1" | "av01" => label.push_str(" (AV1)"),
                    _ => {}
                }
                if fps > 0 { label.push_str(&format!(" · {fps}fps")); }
                if bitrate >= 1000 { label.push_str(&format!(" · {}kbps", bitrate / 1000)); }
                let rank = (w.min(h),w.max(h),fps,bitrate,size);
                let stream_ms = media_number(&item["duration"]);
                streams.push((rank, label, url, urls.take(32).collect::<Vec<_>>(), stream_ms));
            }
        }
        streams.sort_by_key(|(rank,..)| std::cmp::Reverse(*rank));
        let mut seen = HashSet::new();
        let mut quality_options = Vec::new();
        let mut quality_sizes = std::collections::HashMap::new();
        let mut url_backups = std::collections::HashMap::new();
        let mut best_ms = 0;
        for ((_, _, _, _, size), label, url, backups, ms) in streams {
            if best_ms == 0 { best_ms = ms; }
            if seen.insert(url.clone()) {
                if size > 0 { quality_sizes.insert(url.clone(), size); }
                quality_options.push((label, url.clone()));
            }
            if !backups.is_empty() { url_backups.entry(url).or_insert(backups); }
        }
        for mirrors in url_backups.values_mut() {
            mirrors.retain(|u| !seen.contains(u));
        }
        if !quality_options.is_empty() {
            let play_url = quality_options[0].1.clone();
            let quality = quality_options[0].0.clone();
            let play_url_candidates = quality_options.iter().map(|(_, u)| u.clone()).collect();
            return Some(VideoInfo {
                aweme_id,
                title,
                author,
                author_uid,
                cover_url,
                play_url,
                play_url_candidates,
                quality,
                quality_options,
                quality_sizes,
                url_backups,
                source: "xiaohongshu".into(),
                duration: if best_ms > 0 { best_ms } else { duration },
                digg_count,
                comment_count,
                share_count,
                create_time,
                ..Default::default()
            });
        }
    }

    // 视频的 imageList 可能只有一张封面，不能把它当作下载成功的图集。
    if card["type"].as_str() == Some("video") {
        return None;
    }
    if let Some(arr) = imgs {
        let mut image_urls = Vec::new();
        for im in arr {
            let u = im["urlDefault"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| im["urlPre"].as_str().filter(|s| !s.is_empty()))
                .or_else(|| im["url"].as_str().filter(|s| !s.is_empty()))
                .map(normalize_xhs_url)
                .unwrap_or_default();
            if !u.is_empty() && !image_urls.contains(&u) {
                image_urls.push(u);
            }
        }
        if !image_urls.is_empty() {
            if cover_url.is_empty() {
                cover_url = image_urls[0].clone();
            }
            if image_urls.iter().any(|u| u.contains("_wgth_")) {
                vdl_core::applog::warn(
                    "parse",
                    "小红书返回带水印的公开图片",
                );
            }
            return Some(VideoInfo {
                aweme_id,
                title,
                author,
                author_uid,
                cover_url,
                image_urls,
                is_image: true,
                source: "xiaohongshu".into(),
                digg_count,
                comment_count,
                share_count,
                create_time,
                ..Default::default()
            });
        }
    }

    None
}

enum XhsTarget {
    Link { url: String, note_id: String },
    Page { html: String, note_id: String },
}

fn xhs_host_allowed(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && ["xiaohongshu.com", "xhslink.com", "xhslink.cn"]
            .iter()
            .any(|domain| host_is(url.host_str().unwrap_or_default(), domain))
}

async fn resolve_xhs_target(
    pool: &HttpPool,
    raw_url: &str,
    cookie: &str,
) -> Result<XhsTarget, String> {
    let trusted_start = Url::parse(raw_url).ok().is_some_and(|url| xhs_host_allowed(&url));
    if let Ok(url) = Url::parse(raw_url) {
        check_xiaohongshu_landing(&url)?;
    }
    let (note_id, token) = extract_xhs_ids(raw_url);
    if !note_id.is_empty() {
        let request_url = build_xhs_note_request_url(raw_url, &note_id, &token);
        if trusted_start
            && !Url::parse(&request_url)
                .ok()
                .is_some_and(|url| xhs_host_allowed(&url))
        {
            return Err("小红书分享链接跳转到非小红书域名，已停止".into());
        }
        return Ok(XhsTarget::Link {
            url: request_url,
            note_id,
        });
    }

    let client = pool.no_redirect_client_for(raw_url).map_err(|e| e.to_string())?;
    let mut cur = raw_url.to_owned();
    let mut visited = HashSet::new();
    for _ in 0..8 {
        if !visited.insert(cur.clone()) {
            return Err("小红书短链出现重复跳转".into());
        }
        let mut req = client
            .get(&cur)
            .header("User-Agent", DEFAULT_USER_AGENT)
            .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
            .timeout(Duration::from_secs(10));
        let current_url = Url::parse(&cur).ok();
        let current_allowed = current_url.as_ref().is_some_and(xhs_host_allowed);
        if trusted_start && !current_allowed {
            return Err("小红书短链跳转到非小红书域名，已停止".into());
        }
        if !cookie.is_empty() && current_allowed {
            req = req.header("Cookie", cookie);
        }
        let resp = req.send().await.map_err(|e| e.without_url().to_string())?;
        check_http_block(&resp, Platform::Xiaohongshu)?;
        if trusted_start && !xhs_host_allowed(resp.url()) {
            return Err("小红书短链跳转到非小红书域名，已停止".into());
        }
        check_xiaohongshu_landing(resp.url())?;
        if resp.status().is_redirection() {
            let next = resp.headers().get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|loc| resp.url().join(loc).ok())
                .ok_or_else(|| "小红书短链缺少有效跳转地址".to_string())?;
            if trusted_start && !xhs_host_allowed(&next) {
                return Err("小红书短链跳转到非小红书域名，已停止".into());
            }
            check_xiaohongshu_landing(&next)?;
            let (id, token) = extract_xhs_ids(next.as_str());
            if !id.is_empty() {
                let request_url = build_xhs_note_request_url(next.as_str(), &id, &token);
                if trusted_start
                    && !Url::parse(&request_url)
                        .ok()
                        .is_some_and(|url| xhs_host_allowed(&url))
                {
                    return Err("小红书短链跳转到非小红书域名，已停止".into());
                }
                return Ok(XhsTarget::Link {
                    url: request_url,
                    note_id: id,
                });
            }
            cur = next.to_string();
            continue;
        }
        let html = read_text_limited(resp, MAX_RESPONSE_BYTES)
            .await?;
        check_cloudflare_page(&html, Platform::Xiaohongshu)?;
        if let Some(m) = XHS_LANDING_RE.find(&html) {
            let landing = m.as_str().trim_end_matches(['.', ')', ',', ';', ']']).to_string();
            let (nid, tok) = extract_xhs_ids(&landing);
            if !nid.is_empty() && !tok.is_empty() && !visited.contains(&landing) {
                let request_url = build_xhs_note_request_url(&landing, &nid, &tok);
                if trusted_start
                    && !Url::parse(&request_url)
                        .ok()
                        .is_some_and(|url| xhs_host_allowed(&url))
                {
                    return Err("小红书页面包含非小红书跳转地址，已停止".into());
                }
                return Ok(XhsTarget::Link {
                    url: request_url,
                    note_id: nid,
                });
            }
        }
        // 短链直接返回笔记正文时复用响应，不再请求相同地址。
        return Ok(XhsTarget::Page { html, note_id });
    }
    Err("小红书短链跳转次数过多".into())
}

fn build_xhs_note_request_url(resolved_url: &str, note_id: &str, token: &str) -> String {
    if note_id.is_empty() || token.trim().is_empty() {
        return resolved_url.to_owned();
    }
    let Ok(mut parsed) = Url::parse(resolved_url) else { return resolved_url.to_owned() };
    let host = parsed.host_str().unwrap_or_default();
    if !["xiaohongshu.com", "xhslink.com", "xhslink.cn"].iter().any(|domain| host_is(host, domain)) {
        return resolved_url.to_owned();
    }
    if !parsed.query_pairs().any(|(k, v)| k == "xsec_token" && !v.is_empty()) {
        // 分享参数位于片段中时，恢复为该作品的标准分享链接。
        let encoded: String = url::form_urlencoded::byte_serialize(token.as_bytes()).collect();
        return format!("https://www.xiaohongshu.com/explore/{note_id}?xsec_token={encoded}&xsec_source=pc_share");
    }
    if parsed.query_pairs().any(|(k, v)| k == "xsec_source" && !v.trim().is_empty()) {
        return resolved_url.to_owned();
    }
    // 分享来源为空时补上标准值。保留其余参数的原始编码和顺序。
    let mut fields: Vec<_> = parsed.query().unwrap_or_default().split('&')
        .filter(|field| !field.is_empty() && field.split('=').next() != Some("xsec_source"))
        .collect();
    fields.push("xsec_source=pc_share");
    parsed.set_query(Some(&fields.join("&")));
    parsed.into()
}

/// 小红书 SSR `__INITIAL_STATE__` + 短链跟随 + 多编码流快路径。
pub async fn parse_xiaohongshu_fast(
    pool: &HttpPool,
    url: &str,
    cookie: &str,
) -> Result<VideoInfo, String> {
    let ck = clean_cookie(cookie);
    let (html, expected_id) = match resolve_xhs_target(pool, url, &ck).await? {
        XhsTarget::Page { html, note_id } => (html, note_id),
        XhsTarget::Link { url: fetch_url, note_id } => {
            let trusted_fetch = Url::parse(&fetch_url).ok().is_some_and(|url| xhs_host_allowed(&url));
            let client = pool.client_for(&fetch_url).map_err(|_| "无法创建小红书网页连接")?;
            let mut req = client
                .get(&fetch_url)
                .header("User-Agent", MOBILE_USER_AGENT)
                .header("Referer", "https://www.xiaohongshu.com/")
                .timeout(Duration::from_secs(12));
            if !ck.is_empty() && trusted_fetch {
                req = req.header("Cookie", ck);
            }
            let resp = req.send().await.map_err(|e| e.without_url().to_string())?;
            check_http_block(&resp, Platform::Xiaohongshu)?;
            if trusted_fetch && !xhs_host_allowed(resp.url()) {
                return Err("小红书页面跳转到非小红书域名，已停止".into());
            }
            check_xiaohongshu_landing(resp.url())?;
            let html = read_text_limited(resp, MAX_RESPONSE_BYTES)
                .await?;
            check_cloudflare_page(&html, Platform::Xiaohongshu)?;
            (html, note_id)
        }
    };

    xhs_page_info(&expected_id, &html)
}

fn xhs_page_info(expected_id: &str, html: &str) -> Result<VideoInfo, String> {
    if html.contains("当前内容仅支持在小红书 APP 内查看") && html.contains("not-found-container") {
        return Err(ParseBlockReason::AccessDenied.error("小红书提示此笔记仅限 App 内查看，请在小红书 App 打开原分享链接"));
    }
    if let Some(info) = parse_xiaohongshu_page(expected_id, html) {
        return Ok(info);
    }
    Err("小红书页面未提供可下载的媒体，请确认笔记仍可公开查看并重新复制分享链接".into())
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

fn xhs_structured_note(card: &Value, expected_id: &str, html: &str) -> Option<VideoInfo> {
    let actual = card["noteId"].as_str().or_else(|| card["note_id"].as_str());
    if !expected_id.is_empty() && actual.is_some_and(|id| !id.is_empty() && id != expected_id) {
        return None;
    }
    xhs_card_to_info(card, expected_id).or_else(|| {
        let fallback = parse_xhs_og_fallback(expected_id, html)?;
        if fallback.is_image && card["type"].as_str() == Some("video") {
            return None;
        }
        Some(fallback)
    })
}

fn parse_xiaohongshu_page(expected_note_id: &str, html: &str) -> Option<VideoInfo> {
    if let Some(marker) = html.find("window.__INITIAL_STATE__") {
        if let Some(state) = extract_braced_json_object(html, marker, 2_000_000) {
            // 优先读取当前作品，避免把推荐列表里的封面或其他笔记当成结果。
            if let Some(card) = state.pointer("/noteData/data/noteData").filter(|v| v.is_object()) {
                return xhs_structured_note(card, expected_note_id, html);
            }
            if let Some(map) = state.pointer("/note/noteDetailMap").and_then(Value::as_object) {
                if let Some(entry) = map.get(expected_note_id) {
                    return xhs_structured_note(&entry["note"], expected_note_id, html);
                }
                for entry in map.values() {
                    let note = &entry["note"];
                    if note["noteId"].as_str() == Some(expected_note_id) {
                        return xhs_structured_note(note, expected_note_id, html);
                    }
                }
                if !expected_note_id.is_empty() && !map.is_empty() { return None; }
            }
            if let Some(items) = state["feed"]["undertakeNote"]["items"].as_array() {
                for it in items {
                    if let Some(info) = xhs_card_to_info(&it["noteCard"], expected_note_id) {
                        return Some(info);
                    }
                }
            }
            if let Some(ndm) = state["noteDetailMap"].as_object() {
                for val in ndm.values() {
                    if let Some(info) = xhs_card_to_info(&val["note"], expected_note_id) {
                        return Some(info);
                    }
                }
            }
            if let Some(card) = find_key_recursive(&state, "noteCard") {
                if let Some(info) = xhs_card_to_info(card, expected_note_id) {
                    return Some(info);
                }
            }
            if let Some(note) = find_key_recursive(&state, "note") {
                if let Some(info) = xhs_card_to_info(note, expected_note_id) {
                    return Some(info);
                }
            }
        }
    }

    if let Some(idx) = html.find("\"noteCard\"") {
        if let Some(card) = extract_braced_json_object(html, idx, 400_000) {
            if let Some(info) = xhs_card_to_info(&card, expected_note_id) {
                return Some(info);
            }
        }
    }
    if let Some(idx) = html.find("\"noteDetailMap\"") {
        let mut slice_end = html.len().min(idx.saturating_add(4000));
        while !html.is_char_boundary(slice_end) { slice_end -= 1; }
        if let Some(m) = XHS_DETAIL_NOTE_RE.find(&html[idx..slice_end]) {
            let note_pos = idx + m.start() + "\"note\"".len();
            if let Some(card) = extract_braced_json_object(html, note_pos, 400_000) {
                if let Some(info) = xhs_card_to_info(&card, expected_note_id) {
                    return Some(info);
                }
            }
        }
    }
    parse_xhs_og_fallback(expected_note_id, html)
}

fn parse_xhs_og_fallback(note_id: &str, html: &str) -> Option<VideoInfo> {
    let mut title = XHS_OG_TITLE_RE
        .captures(html)
        .map(|c| html_unescape(&c[1]).replace(" - 小红书", "").trim().to_string())
        .unwrap_or_default();
    if title.is_empty() {
        title = XHS_OG_DESC_RE
            .captures(html)
            .map(|c| html_unescape(&c[1]).trim().to_string())
            .unwrap_or_default();
    }
    let digg_count = XHS_OG_LIKE_RE
        .captures(html)
        .map(|c| parse_xhs_count(&Value::String(c[1].to_string())))
        .unwrap_or(0);
    let comment_count = XHS_OG_COMMENT_RE
        .captures(html)
        .map(|c| parse_xhs_count(&Value::String(c[1].to_string())))
        .unwrap_or(0);
    let share_count = XHS_OG_COLLECT_RE
        .captures(html)
        .map(|c| parse_xhs_count(&Value::String(c[1].to_string())))
        .unwrap_or(0);
    let duration = XHS_OG_TIME_RE
        .captures(html)
        .map(|c| parse_xhs_duration_text(&c[1]))
        .unwrap_or(0);

    if let Some(mv) = XHS_OG_VIDEO_RE.captures(html) {
        let u = normalize_xhs_url(&mv[1]);
        if http_media_url(&u) {
            return Some(VideoInfo {
                aweme_id: if note_id.is_empty() { "xhs_note".into() } else { note_id.to_string() },
                title,
                play_url: u.clone(),
                play_url_candidates: vec![u.clone()],
                quality: "标准画质".into(),
                quality_options: vec![("标准画质".into(), u)],
                source: "xiaohongshu".into(),
                duration,
                digg_count,
                comment_count,
                share_count,
                ..Default::default()
            });
        }
    }
    if let Some(mi) = XHS_OG_IMAGE_RE.captures(html) {
        let u = normalize_xhs_url(&mi[1]);
        if http_media_url(&u) && !u.contains("picasso-static") {
            return Some(VideoInfo {
                aweme_id: if note_id.is_empty() { "xhs_note".into() } else { note_id.to_string() },
                title,
                cover_url: u.clone(),
                image_urls: vec![u],
                is_image: true,
                source: "xiaohongshu".into(),
                digg_count,
                comment_count,
                share_count,
                ..Default::default()
            });
        }
    }
    None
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_block_reason;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use vdl_core::proxy::{ProxyManager, ProxyMode};

    #[test]
    fn ig_media_id_decodes_shortcode_and_rejects_invalid() {
        assert_eq!(ig_media_id_from_shortcode("B"), Some("1".into()));
        assert_eq!(ig_media_id_from_shortcode("C_123"), Some("50290103".into()));
        assert_eq!(ig_media_id_from_shortcode(""), None);
        assert_eq!(ig_media_id_from_shortcode("abc*def"), None);
    }

    #[test]
    fn instagram_explicit_json_restrictions_stop_parsing() {
        for (message, reason) in [
            ("login_required", ParseBlockReason::LoginRequired),
            ("checkpoint_required", ParseBlockReason::VerificationRequired),
            ("challenge_required", ParseBlockReason::VerificationRequired),
            ("rate_limit_error", ParseBlockReason::RateLimited),
        ] {
            let err = check_ig_body(&serde_json::json!({"message": message})).unwrap_err();
            assert_eq!(parse_block_reason(&err), Some(reason));
        }
        assert!(check_ig_body(&serde_json::json!({"caption":"login_required"})).is_ok());
    }

    #[tokio::test]
    async fn instagram_three_layer_fast_path_and_blocks() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                count.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let (status, ctype, body) = if first_line.starts_with("GET /api/v1/media/") {
                        if req.contains("sessionid=good_sess") {
                            let json = serde_json::json!({
                                "items": [{
                                    "code": "SC_MOBILE",
                                    "like_count": 42,
                                    "comment_count": 7,
                                    "caption": { "text": "Mobile Carousel" },
                                    "user": { "username": "ig_author" },
                                    "image_versions2": { "candidates": [{ "url": "https://cdn.example/cover.jpg" }] },
                                    "carousel_media": [
                                        { "image_versions2": { "candidates": [{ "url": "https://cdn.example/1.jpg" }] } },
                                        { "image_versions2": { "candidates": [{ "url": "https://cdn.example/2.jpg" }] } }
                                    ]
                                }]
                            })
                            .to_string();
                            ("200 OK", "application/json", json)
                        } else {
                            ("401 Unauthorized", "application/json", r#"{"message":"login_required"}"#.into())
                        }
                    } else if first_line.starts_with("GET /p/SC_EMBED/embed/captioned/") {
                        let ctx_json = serde_json::json!({
                            "gql_data": {
                                "shortcode_media": {
                                    "shortcode": "SC_EMBED",
                                    "display_url": "https://cdn.example/emb_cover.jpg",
                                    "owner": { "username": "emb_user" },
                                    "edge_media_to_caption": { "edges": [{ "node": { "text": "Embed Slide" } }] },
                                    "edge_sidecar_to_children": {
                                        "edges": [
                                            { "node": { "is_video": false, "display_url": "https://cdn.example/e1.jpg" } },
                                            { "node": { "is_video": false, "display_url": "https://cdn.example/e2.jpg" } }
                                        ]
                                    }
                                }
                            }
                        })
                        .to_string();
                        let init_payload = serde_json::json!({ "contextJSON": ctx_json }).to_string();
                        let html = format!(r#"<script>["init",[],[{init_payload}]],</script>"#);
                        ("200 OK", "text/html", html)
                    } else if first_line.starts_with("GET /p/SC_GQL/embed/captioned/") {
                        ("200 OK", "text/html", "<html>no embed json</html>".into())
                    } else if first_line.starts_with("GET /p/SC_GQL/") {
                        let html = r#"<script>["LSD",[],{"token":"lsd_tok_123"}]</script><script>"csrf_token":"csrf_456"</script>"#.to_string();
                        ("200 OK", "text/html", html)
                    } else if first_line.starts_with("POST /graphql/query") {
                        let body_json = serde_json::json!({
                            "data": {
                                "xdt_shortcode_media": {
                                    "shortcode": "SC_GQL",
                                    "video_url": "https://cdn.example/gql_hd.mp4",
                                    "dimensions": { "width": 1080, "height": 1920 },
                                    "video_duration": 12.5,
                                    "owner": { "username": "gql_author" }
                                }
                            }
                        })
                        .to_string();
                        ("200 OK", "application/json", body_json)
                    } else if first_line.starts_with("GET /p/SC_REEL_IMG/embed/captioned/") {
                        let ctx_json = serde_json::json!({
                            "gql_data": {
                                "shortcode_media": {
                                    "shortcode": "SC_REEL_IMG",
                                    "display_url": "https://cdn.example/only_cover.jpg"
                                }
                            }
                        })
                        .to_string();
                        let init_payload = serde_json::json!({ "contextJSON": ctx_json }).to_string();
                        ("200 OK", "text/html", format!(r#"<script>["init",[],[{init_payload}]],</script>"#))
                    } else if first_line.starts_with("GET /p/SC_META/ ") {
                        ("200 OK", "text/html", r#"<meta property="og:video" content="https://cdn.example/reel.mp4">"#.into())
                    } else if first_line.contains("/p/SC_RATE/") {
                        ("429 Too Many Requests", "text/plain", String::new())
                    } else {
                        ("404 Not Found", "text/html", String::new())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));

        // 1) Mobile API Carousel
        let m = parse_instagram_fast_with_bases(
            &pool,
            "https://www.instagram.com/p/SC_MOBILE/",
            "sessionid=good_sess",
            &base,
            &base,
        )
        .await
        .unwrap();
        assert!(m.is_image);
        assert_eq!(m.image_urls, vec!["https://cdn.example/1.jpg", "https://cdn.example/2.jpg"]);
        assert_eq!(m.author, "ig_author");

        // 2) 登录要求必须停止，独立的公开请求仍能解析图集。
        let before = requests.load(Ordering::Relaxed);
        let blocked = parse_instagram_fast_with_bases(
            &pool, "https://www.instagram.com/p/SC_EMBED/", "sessionid=expired_sess", &base, &base,
        ).await.unwrap_err();
        assert_eq!(parse_block_reason(&blocked), Some(ParseBlockReason::LoginRequired));
        assert_eq!(requests.load(Ordering::Relaxed) - before, 1);
        let e = parse_instagram_fast_with_bases(
            &pool,
            "https://www.instagram.com/p/SC_EMBED/",
            "",
            &base,
            &base,
        )
        .await
        .unwrap();
        assert!(e.is_image);
        assert_eq!(e.image_urls.len(), 2);
        assert_eq!(e.title, "Embed Slide");

        // 3) Embed 无数据时走 Web GraphQL
        let g = parse_instagram_fast_with_bases(
            &pool,
            "https://www.instagram.com/p/SC_GQL/",
            "",
            &base,
            &base,
        )
        .await
        .unwrap();
        assert!(!g.is_image);
        assert_eq!(g.play_url, "https://cdn.example/gql_hd.mp4");
        assert_eq!(g.quality, "1080×1920");
        assert_eq!(g.duration, 12_500);

        // 4) /reel/ 只有封面图时绝不误判为图集
        let reel_err = parse_instagram_fast_with_bases(
            &pool,
            "https://www.instagram.com/reel/SC_REEL_IMG/",
            "",
            &base,
            &base,
        )
        .await
        .unwrap_err();
        assert!(reel_err.contains("快路径未命中"));

        let before = requests.load(Ordering::Relaxed);
        let meta = parse_instagram_fast_with_bases(
            &pool, "https://www.instagram.com/reel/SC_META/", "", &base, &base,
        ).await.unwrap();
        assert_eq!(meta.play_url, "https://cdn.example/reel.mp4");
        assert_eq!(requests.load(Ordering::Relaxed) - before, 2);

        // 5) 429 立即停止
        let before = requests.load(Ordering::Relaxed);
        let rate_err = parse_instagram_fast_with_bases(
            &pool,
            "https://www.instagram.com/p/SC_RATE/",
            "",
            &base,
            &base,
        )
        .await
        .unwrap_err();
        assert_eq!(parse_block_reason(&rate_err), Some(ParseBlockReason::RateLimited));
        assert_eq!(requests.load(Ordering::Relaxed) - before, 1);
    }

    #[test]
    fn instagram_keeps_single_unlabelled_version_array_but_rejects_ambiguous_posts() {
        let item = r#"{"video_versions":[{"url":"https://media.test/first","width":1080,"height":1920}]}"#;
        assert_eq!(parse_ig_page_meta_fallback(item, "ab", true).unwrap().quality, "1080×1920");
        let second = item.replace("first", "second");
        assert!(parse_ig_page_meta_fallback(&format!("{item}{second}"), "ab", true).is_none());
    }

    #[test]
    fn instagram_quality_keeps_versions_when_the_page_has_a_default_video() {
        let html = r#"<meta property="og:video" content="https://media.test/small">
            <script type="application/json">{"shortcode":"ab", "video_versions":[
                {"width":640,"height":360,"url":"https://media.test/small"},
                {"width":"1080","height":"1920","url":"https://media.test/large"}]}
            </script>"#;
        let info = parse_ig_page_meta_fallback(html, "ab", true).unwrap();
        assert_eq!(info.play_url_candidates,["https://media.test/large", "https://media.test/small"]);
        let original = parse_ig_page_meta_fallback(html, "other", true).unwrap();
        assert_eq!(original.play_url_candidates,["https://media.test/small"]);
        assert!(!original.quality.contains("最高"));
    }

    #[test]
    fn xhs_app_only_is_not_a_cover_download() {
        let page = r#"<div class="not-found-container">当前内容仅支持在小红书 APP 内查看</div>
            <meta property="og:image" content="https://img.example/cover.jpg">"#;
        let err = xhs_page_info("note", page).unwrap_err();
        assert_eq!(parse_block_reason(&err), Some(ParseBlockReason::AccessDenied));
        assert!(err.contains("App"));
    }

    #[test]
    fn xhs_shared_links_fill_blank_source_but_keep_existing_fields() {
        let id = "65a1b2c3d4e5f60708090a1b";
        let base = format!("https://www.xiaohongshu.com/explore/{id}");
        for suffix in ["", "&xsec_source=", "&xsec_source", "&xsec_source=%20"] {
            let raw = format!("{base}?from=web&xsec_token=a%2Bb%3D{suffix}");
            let link = build_xhs_note_request_url(&raw, id, "a+b=");
            let parsed = Url::parse(&link).unwrap();
            let pairs: Vec<_> = parsed.query_pairs().collect();
            assert_eq!(pairs.len(), 3);
            assert_eq!(pairs[0].1, "web");
            assert_eq!(pairs[1].1, "a+b=");
            assert_eq!(pairs[2].0, "xsec_source");
            assert_eq!(pairs[2].1, "pc_share");
        }
        let valid = format!("{base}?xsec_token=example=&xsec_source=pc_feed&from=site");
        assert_eq!(build_xhs_note_request_url(&valid, id, "example="), valid);
        assert_eq!(build_xhs_note_request_url(&base, id, ""), base);
        let other = "https://other.example/?xsec_token=demo&xsec_source=";
        assert_eq!(build_xhs_note_request_url(other, id, "demo"), other);
    }

    #[test]
    fn xhs_cookie_hosts_are_strict() {
        assert!(xhs_host_allowed(
            &Url::parse("https://www.xiaohongshu.com/explore/65a1b2c3d4e5f60708090a1b").unwrap()
        ));
        assert!(xhs_host_allowed(&Url::parse("https://xhslink.com/a/abc").unwrap()));
        assert!(!xhs_host_allowed(
            &Url::parse("https://a.evilxiaohongshu.com/explore/65a1b2c3d4e5f60708090a1b").unwrap()
        ));
        assert!(!xhs_host_allowed(
            &Url::parse("https://evil.example\\@www.xiaohongshu.com/explore/65a1b2c3d4e5f60708090a1b")
                .unwrap()
        ));
        assert!(!xhs_host_allowed(&Url::parse("file:///C:/xiaohongshu.com/a").unwrap()));
    }

    #[tokio::test]
    async fn xhs_never_sends_cookie_to_untrusted_host() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let read = socket.read(&mut buf).await.unwrap();
            let _ = seen_tx.send(String::from_utf8_lossy(&buf[..read]).to_string());
            let body = r#"<meta property="og:video" content="https://cdn.example/clip.mp4">"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        let note_id = "65a1b2c3d4e5f60708090a1b";
        let info = parse_xiaohongshu_fast(
            &pool,
            &format!("{base}/explore/{note_id}"),
            "web_session=secret",
        )
        .await
        .unwrap();
        let request = seen_rx.await.unwrap().to_ascii_lowercase();
        assert!(!request.contains("cookie:"));
        assert!(!request.contains("web_session"));
        assert_eq!(info.play_url, "https://cdn.example/clip.mp4");
    }

    #[test]
    fn xhs_mobile_note_uses_its_own_streams_not_the_cover() {
        let id = "65a1b2c3d4e5f60708090a1b";
        let card = serde_json::json!({
            "noteId":id, "type":"video", "desc":"短视频", "user":{"nickName":"测试作者"},
            "imageList":[{"url":"https://img.example/cover.jpg"}],
            "video":{"capa":{"duration":10},"media":{"stream":{
                "h264":[{"width":720,"height":1280,"duration":10657,"masterUrl":"https://cdn.example/1.mp4"}],
                "h265":[{"width":720,"height":1280,"duration":10657,"masterUrl":"https://cdn.example/2.mp4"}]
            }}}
        });
        let data = serde_json::json!({"noteData":{"data":{"noteData":card}}});
        let html = format!("<script>window.__INITIAL_STATE__={data}</script>");
        let info = parse_xiaohongshu_page(id, &html).unwrap();
        assert!(!info.is_image);
        assert_eq!(info.quality_options.len(), 2);
        assert_eq!(info.aweme_id, id);
        assert_eq!(info.author, "测试作者");
        assert_eq!(info.duration, 10657);
        assert_eq!(info.title, "短视频");
        assert!(parse_xiaohongshu_page("aaaaaaaaaaaaaaaaaaaaaaaa", &html).is_none());
        let other = serde_json::json!({"noteId":id,"type":"video","imageList":[{"url":"https://img.example/cover.jpg"}]});
        assert!(xhs_card_to_info(&other, id).is_none());
        let wrapper = serde_json::json!({"noteData":{"data":{"noteData":other}}});
        let html = format!(r#"<script>window.__INITIAL_STATE__={wrapper}</script><meta property="og:image" content="https://img.example/cover.jpg">"#);
        assert!(xhs_page_info(id, &html).is_err(), "未取得视频时不应下载封面");
        assert!(xhs_page_info("aaaaaaaaaaaaaaaaaaaaaaaa", &html).is_err());
    }

    #[test]
    fn xhs_desktop_map_selects_the_requested_note() {
        let id = "65a1b2c3d4e5f60708090a1b";
        let data = serde_json::json!({"note":{"noteDetailMap":{
            "aaaa":{"note":{"noteId":"aaaa","imageList":[{"url":"https://img.example/wrong.jpg"}]}},
            (id):{"note":{"noteId":id,"imageList":[{"url":"https://img.example/right.jpg"}]}}
        }}});
        let html = format!("<script>window.__INITIAL_STATE__ = {data}</script>");
        let info = parse_xiaohongshu_page(id, &html).unwrap();
        assert_eq!(info.image_urls, ["https://img.example/right.jpg"]);
    }

    #[test]
    fn xhs_quality_keeps_separate_encodings_and_ranks_by_resolution() {
        let card = serde_json::json!({"noteId":"123", "video":{"media":{"stream":{
            "h264":[{"streamType":110,"width":720,"height":1280,"size":999999,"masterUrl":"https://cdn.test/low"},
                     {"streamType":110,"width":1080,"height":1920,"size":5000,"masterUrl":"https://cdn.test/high"}],
            "h265":[{"streamType":110,"width":"1080","height":"1920","fps":"60","size":"4567",
                     "masterUrl":"https://cdn.test/top","backupUrls":["https://cdn.test/bak"]}]
        }}}});
        let info = xhs_card_to_info(&card, "123").unwrap();
        assert_eq!(info.play_url_candidates,["https://cdn.test/top","https://cdn.test/high","https://cdn.test/low"]);
        assert_eq!(info.size_of(&info.play_url),4567);
        assert_eq!(info.backups_of(&info.play_url),["https://cdn.test/bak"]);
        assert!(info.quality.contains("H.265") && info.quality.contains("60fps"));
    }

    #[test]
    fn xiaohongshu_cleans_js_and_extracts_multicodec_and_blocks() {
        // 1) JS 清洗只替换字符串外关键字
        let raw = r#"{"title":"value is undefined here","a":undefined,"b":NaN,"c":Infinity}"#;
        let cleaned = clean_xhs_js_json(raw);
        let v: Value = serde_json::from_str(&cleaned).unwrap();
        assert_eq!(v["title"], "value is undefined here");
        assert!(v["a"].is_null());
        assert!(v["b"].is_null());
        assert!(v["c"].is_null());

        // 2) 多编码去重与降序、noteDetailMap 兜底及串号防护
        let note_id = "65a1b2c3d4e5f60708090a1b";
        let state = serde_json::json!({
            "noteDetailMap": {
                "other": {
                    "note": {
                        "noteId": "aaaaaaaaaaaaaaaaaaaaaaaa",
                        "title": "WRONG"
                    }
                },
                "target": {
                    "note": {
                        "noteId": note_id,
                        "title": "XHS 多码流",
                        "user": { "nickname": "作者A", "userId": "u1" },
                        "interactInfo": { "likedCount": "1.6万", "commentCount": "120", "collectedCount": "2w" },
                        "video": {
                            "capa": { "duration": 23.5 },
                            "media": {
                                "stream": {
                                    "h264": [
                                        { "streamType": 110, "width": 720, "height": 1280, "videoCodec": "h264", "size": 1_000_000, "masterUrl": "http:\\u002F\\u002Fcdn.xhs.test\\u002F720.mp4" }
                                    ],
                                    "h265": [
                                        { "streamType": 111, "width": 1080, "height": 1920, "videoCodec": "hevc", "size": 2_500_000, "masterUrl": "https://cdn.xhs.test/1080.mp4" }
                                    ]
                                }
                            }
                        }
                    }
                }
            }
        });
        let html = format!("<script>window.__INITIAL_STATE__={state}</script>");
        let info = parse_xiaohongshu_page(note_id, &html).unwrap();
        assert_eq!(info.aweme_id, note_id);
        assert_eq!(info.title, "XHS 多码流");
        assert_eq!(info.digg_count, 16_000);
        assert_eq!(info.share_count, 20_000);
        assert_eq!(info.duration, 23_500);
        assert_eq!(info.quality_options.len(), 2);
        assert_eq!(info.quality_options[0].0, "1080×1920 (H.265)");
        assert_eq!(info.quality_options[1].1, "https://cdn.xhs.test/720.mp4");

        // 3) 300012 风控与登录落地页识别
        let risk = Url::parse("https://www.xiaohongshu.com/website-login/error?error_code=300012").unwrap();
        assert_eq!(
            parse_block_reason(&check_xiaohongshu_landing(&risk).unwrap_err()),
            Some(ParseBlockReason::VerificationRequired)
        );
        let login = Url::parse("https://www.xiaohongshu.com/login").unwrap();
        assert_eq!(
            parse_block_reason(&check_xiaohongshu_landing(&login).unwrap_err()),
            Some(ParseBlockReason::LoginRequired)
        );

        // 4) OG 兜底忽略 picasso-static 默认图
        let og_html = r#"<meta property="og:title" content="测试笔记 - 小红书"><meta property="og:image" content="https://fe-static.xhscdn.com/picasso-static/a.png">"#;
        assert!(parse_xhs_og_fallback(note_id, og_html).is_none());
    }

    #[tokio::test]
    async fn xhs_reuses_shortlink_html_and_stops_on_restrictions() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::Relaxed);
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, headers) = match req.split_whitespace().nth(1).unwrap() {
                    "/denied" => ("403 Forbidden", ""),
                    "/auth" => ("401 Unauthorized", ""),
                    "/rate" => ("429 Too Many Requests", ""),
                    "/busy" => ("503 Service Unavailable", "Retry-After: 10\r\n"),
                    "/login" => ("302 Found", "Location: https://www.xiaohongshu.com/login\r\n"),
                    "/check" => ("302 Found", "Location: https://www.xiaohongshu.com/website-login/error\r\n"),
                    _ => ("200 OK", ""),
                };
                let body = r#"<meta property="og:video" content="https://cdn.example/clip.mp4">"#;
                let response = format!("HTTP/1.1 {status}\r\n{headers}Connection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        let info = parse_xiaohongshu_fast(&pool, &format!("{base}/o/share"), "").await.unwrap();
        assert_eq!(info.play_url, "https://cdn.example/clip.mp4");
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        for (path, reason) in [
            ("denied", ParseBlockReason::AccessDenied),
            ("auth", ParseBlockReason::LoginRequired),
            ("rate", ParseBlockReason::RateLimited),
            ("busy", ParseBlockReason::RateLimited),
            ("login", ParseBlockReason::LoginRequired),
            ("check", ParseBlockReason::VerificationRequired),
        ] {
            let before = requests.load(Ordering::Relaxed);
            let error = parse_xiaohongshu_fast(&pool, &format!("{base}/{path}"), "").await.unwrap_err();
            assert_eq!(parse_block_reason(&error), Some(reason), "{path}: {error}");
            assert_eq!(requests.load(Ordering::Relaxed) - before, 1);
        }
        server.abort();
    }

    #[tokio::test]
    async fn xiaohongshu_shortlink_resolves_token_and_parses_ssr() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let note_id = "65a1b2c3d4e5f60708090a1b";
        let base_clone = base.clone();
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("GET /o/short") {
                    let loc = format!("{base_clone}/explore/{note_id}?xsec_token=tok_xyz");
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let html = format!(
                        r#"<script>window.__INITIAL_STATE__={{"feed":{{"undertakeNote":{{"items":[{{"noteCard":{{"noteId":"{note_id}","title":"短链图文","imageList":[{{"urlDefault":"https://sns-img.xhscdn.com/1.webp"}}]}}}}]}}}}}}</script>"#
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                        html.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        let info = parse_xiaohongshu_fast(&pool, &format!("{base}/o/short"), "")
            .await
            .unwrap();
        assert!(info.is_image);
        assert_eq!(info.aweme_id, note_id);
        assert_eq!(info.title, "短链图文");
        assert_eq!(info.image_urls, vec!["https://sns-img.xhscdn.com/1.webp"]);
    }
}
