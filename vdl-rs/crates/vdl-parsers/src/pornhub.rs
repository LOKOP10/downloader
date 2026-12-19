//! Pornhub 视频解析（纯原生 HTTP + 花括号配对 JSON 状态机 + get_media）。
use crate::{
    check_cloudflare_page, check_http_block, read_json_limited, read_text_limited, ParseBlockReason,
    MAX_RESPONSE_BYTES,
};
use regex::Regex;
use serde_json::Value;
use std::time::Duration;
use vdl_core::domain::{host_is, Platform, DEFAULT_USER_AGENT};
use vdl_core::http_pool::HttpPool;
use vdl_core::models::VideoInfo;

pub fn pornhub_viewkey(text: &str) -> String {
    let raw = text.trim();
    let vk_re = Regex::new(r"(?i)viewkey=([A-Za-z0-9]+)").unwrap();
    if let Some(c) = vk_re.captures(raw) {
        return c[1].to_string();
    }
    let emb_re = Regex::new(r"(?i)pornhub\.com/embed/([A-Za-z0-9]+)").unwrap();
    if let Some(c) = emb_re.captures(raw) {
        return c[1].to_string();
    }
    let bare_re = Regex::new(r"(?i)^(ph)?([0-9a-f]{13})$").unwrap();
    if let Some(c) = bare_re.captures(raw) {
        return format!("{}{}", c.get(1).map(|m| m.as_str()).unwrap_or(""), &c[2]);
    }
    String::new()
}

pub fn extract_flashvars(html: &str) -> Option<Value> {
    let marker = Regex::new(r"flashvars_\d+\s*=\s*\{").unwrap();
    let m = marker.find(html)?;
    let start = html[m.start()..].find('{').map(|o| m.start() + o)?;
    let bytes = html.as_bytes();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    for (idx, &b) in bytes[start..].iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else if b == b'"' {
            in_str = true;
        } else if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
            if depth == 0 {
                let slice = &html[start..=start + idx];
                return serde_json::from_str::<Value>(slice).ok().filter(|v| v.is_object());
            }
        }
    }
    None
}

fn check_pornhub_response(resp: &reqwest::Response) -> Result<(), String> {
    check_http_block(resp, Platform::Pornhub)?;
    let url = resp.url();
    if host_is(url.host_str().unwrap_or_default(), "pornhub.com")
        && url.path().trim_end_matches('/') == "/login"
    {
        return Err(ParseBlockReason::LoginRequired.error("Pornhub 要求登录"));
    }
    Ok(())
}

pub async fn parse_pornhub(pool: &HttpPool, url_or_key: &str) -> Result<VideoInfo, String> {
    let vk = pornhub_viewkey(url_or_key);
    if vk.is_empty() {
        return Err("未能识别 Pornhub viewkey".into());
    }
    let page_url = format!("https://www.pornhub.com/view_video.php?viewkey={vk}");
    let client = pool.client_for(&page_url).map_err(|e| format!("建连失败: {e}"))?;

    let mut html = String::new();
    let mut fv_opt = None;
    for attempt in 0..3 {
        let resp = client
            .get(&page_url)
            .header("User-Agent", DEFAULT_USER_AGENT)
            .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
            .header("Accept-Language", "en-US,en;q=0.9")
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| format!("Pornhub 请求失败: {e}"))?;
        check_pornhub_response(&resp)?;
        html = read_text_limited(resp, MAX_RESPONSE_BYTES)
            .await
            .map_err(|e| format!("读取页面失败: {e}"))?;
        check_cloudflare_page(&html, Platform::Pornhub)?;
        fv_opt = extract_flashvars(&html);
        if fv_opt.is_some() {
            break;
        }
        if attempt < 2 {
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
    }

    let fv = fv_opt.ok_or_else(|| "Pornhub 页面未找到 flashvars（可能限流或地区受限）".to_string())?;
    let defs = fv["mediaDefinitions"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    let mut formats: Vec<(u32, String)> = Vec::new();
    for item in &defs {
        let fmt = item["format"].as_str().unwrap_or("");
        let vurl = item["videoUrl"].as_str().unwrap_or("");
        if vurl.is_empty() {
            continue;
        }
        if fmt == "mp4" && vurl.contains("get_media") {
            if let Ok(r) = client
                .get(vurl)
                .header("User-Agent", DEFAULT_USER_AGENT)
                .header("Referer", "https://www.pornhub.com/")
                .timeout(Duration::from_secs(12))
                .send()
                .await
            {
                check_pornhub_response(&r)?;
                if let Ok(arr) = read_json_limited::<Vec<Value>>(r, MAX_RESPONSE_BYTES).await {
                    for q in arr {
                        let qurl = q["videoUrl"].as_str().unwrap_or("");
                        let qh = q["quality"]
                            .as_u64()
                            .or_else(|| q["quality"].as_str().and_then(|s| s.parse().ok()))
                            .unwrap_or(0) as u32;
                        if !qurl.is_empty() {
                            formats.push((qh, qurl.to_string()));
                        }
                    }
                }
            }
        } else if fmt == "mp4" {
            let qh = item["quality"]
                .as_u64()
                .or_else(|| item["quality"].as_str().and_then(|s| s.parse().ok()))
                .unwrap_or(0) as u32;
            formats.push((qh, vurl.to_string()));
        }
    }

    formats.sort_by_key(|f| std::cmp::Reverse(f.0));
    let quality_options: Vec<(String, String)> = formats
        .into_iter()
        .map(|(h, u)| (if h > 0 { format!("{h}P") } else { "默认画质".into() }, u))
        .collect();
    if quality_options.is_empty() {
        return Err("未能从 Pornhub 提取到可用 MP4 视频流".into());
    }

    let title = fv["video_title"]
        .as_str()
        .unwrap_or(&vk)
        .trim()
        .to_string();
    let cover = fv["image_url"].as_str().unwrap_or("").to_string();
    let dur = Regex::new(r#""video_duration"\s*:\s*(\d+)"#)
        .unwrap()
        .captures(&html)
        .and_then(|c| c[1].parse::<u64>().ok())
        .unwrap_or(0)
        * 1000;

    Ok(VideoInfo {
        aweme_id: vk,
        title,
        cover_url: cover,
        play_url: quality_options[0].1.clone(),
        play_url_candidates: quality_options.iter().map(|(_, u)| u.clone()).collect(),
        quality: quality_options[0].0.clone(),
        quality_options,
        source: "pornhub".into(),
        duration: dur,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_nested_flashvars_ignoring_trailing_semicolons() {
        let html = r#"<script>var flashvars_123 = {"video_title":"hi } test","mediaDefinitions":[]}; var x = 1;</script>"#;
        let v = extract_flashvars(html).unwrap();
        assert_eq!(v["video_title"], "hi } test");
    }
}
