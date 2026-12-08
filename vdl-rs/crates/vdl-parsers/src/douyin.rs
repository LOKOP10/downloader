//! 抖音单作品原生极速解析（完整对齐 Python `DouyinParser`：CookieStore + ttwid 会话重试 + `_find_item` + `RENDER_DATA`/`_ROUTER_DATA` + `iteminfo`/`detail` 兜底）。
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use url::Url;
use vdl_core::domain::{DEFAULT_USER_AGENT, MOBILE_USER_AGENT};
use vdl_core::http_pool::HttpPool;
use vdl_core::models::{clean_cookie, VideoInfo};

pub fn parse_douyin_ids(url: &str) -> Option<(&'static str, String)> {
    let user_re = Regex::new(r"/user/([A-Za-z0-9_-]+)").unwrap();
    if let Some(cap) = user_re.captures(url) {
        let uid = cap[1].to_string();
        if url.contains("sec_uid") || uid.starts_with("MS4") {
            return Some(("user", uid));
        }
    }
    if let Ok(parsed) = Url::parse(url) {
        if let Some((_, mid)) = parsed.query_pairs().find(|(k, _)| k == "modal_id") {
            if !mid.is_empty() {
                return Some(("video", mid.into_owned()));
            }
        }
    }
    for (pat, kind) in [
        (r"/share/note/(\d+)", "note"),
        (r"/share/video/(\d+)", "video"),
        (r"/note/(\d+)", "note"),
        (r"/video/(\d+)", "video"),
    ] {
        if let Some(cap) = Regex::new(pat).unwrap().captures(url) {
            return Some((kind, cap[1].to_string()));
        }
    }
    if let Some(cap) = user_re.captures(url) {
        return Some(("user", cap[1].to_string()));
    }
    None
}

/// 兼容其他解析模块继续使用的键递归查找。
pub fn find_key_recursive<'a>(val: &'a Value, target: &str) -> Option<&'a Value> {
    match val {
        Value::Object(map) => {
            if let Some(found) = map.get(target) {
                return Some(found);
            }
            for v in map.values() {
                if let Some(found) = find_key_recursive(v, target) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for v in arr {
                if let Some(found) = find_key_recursive(v, target) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// 对齐 Python `DouyinParser._find_item`：只在真正含有 `video.play_addr` 或 `images` 时认作作品节点，
/// 防止被 `loaderData` 其他路由中的空 `item_list: []` 截胡。
pub fn find_douyin_item(node: &Value, depth: usize) -> Option<&Value> {
    if depth > 12 {
        return None;
    }
    match node {
        Value::Object(map) => {
            let has_video = map
                .get("video")
                .and_then(|v| v.as_object())
                .is_some_and(|v| v.contains_key("play_addr") && !v["play_addr"].is_null());
            let has_images = map
                .get("images")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty());
            if has_video || has_images {
                return Some(node);
            }
            for key in ["item_list", "itemList", "aweme_list", "aweme_detail"] {
                if let Some(val) = map.get(key) {
                    if let Some(arr) = val.as_array() {
                        if let Some(first) = arr.first() {
                            if let Some(found) = find_douyin_item(first, depth + 1) {
                                return Some(found);
                            }
                        }
                    } else if val.is_object() {
                        if let Some(found) = find_douyin_item(val, depth + 1) {
                            return Some(found);
                        }
                    }
                }
            }
            for val in map.values() {
                if let Some(found) = find_douyin_item(val, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for val in arr {
                if let Some(found) = find_douyin_item(val, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn extract_page_json(html: &str) -> Option<Value> {
    // 1) RENDER_DATA（URL 编码 JSON）
    if let Some(cap) =
        Regex::new(r#"(?s)<script id="RENDER_DATA" type="application/json">(.*?)</script>"#)
            .unwrap()
            .captures(html)
    {
        let decoded = percent_decode(cap[1].trim());
        if let Ok(v) = serde_json::from_str::<Value>(&decoded) {
            return Some(v);
        }
    }
    // 2) window._ROUTER_DATA
    if let Some(marker) = html.find("window._ROUTER_DATA") {
        if let Some(eq) = html[marker..].find('=') {
            let tail = html[marker + eq + 1..].trim_start();
            if let Some(end) = tail.find("</script>") {
                let raw = tail[..end].trim().trim_end_matches(';');
                if let Ok(v) = serde_json::from_str::<Value>(raw) {
                    return Some(v);
                }
            }
        }
    }
    None
}

fn build_video_info(item: &Value, fallback_id: &str) -> Result<VideoInfo, String> {
    let aweme_id = item["aweme_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_id)
        .to_string();
    let title = item["desc"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&aweme_id)
        .trim()
        .to_string();
    let author = item["author"]["nickname"].as_str().unwrap_or("").to_string();
    let author_uid = item["author"]["uid"]
        .as_str()
        .map(str::to_string)
        .or_else(|| item["author"]["uid"].as_u64().map(|v| v.to_string()))
        .unwrap_or_default();
    let sec_uid = item["author"]["sec_uid"].as_str().unwrap_or("").to_string();
    let music_title = item["music"]["title"].as_str().unwrap_or("").to_string();
    let duration = item["video"]["duration"]
        .as_u64()
        .or_else(|| item["duration"].as_u64())
        .unwrap_or(0);
    let create_time = item["create_time"].as_u64().unwrap_or(0);
    let digg_count = item["statistics"]["digg_count"].as_u64().unwrap_or(0);
    let comment_count = item["statistics"]["comment_count"].as_u64().unwrap_or(0);
    let share_count = item["statistics"]["share_count"].as_u64().unwrap_or(0);

    let cover_url = item["video"]["origin_cover"]["url_list"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .or_else(|| {
            item["video"]["cover"]["url_list"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|v| v.as_str())
        })
        .unwrap_or("")
        .to_string();

    if let Some(images) = item["images"].as_array() {
        if !images.is_empty() {
            let mut image_urls = Vec::new();
            let mut image_live_url_groups = Vec::new();
            for img in images {
                let urls: Vec<String> = img["url_list"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(picked) = urls.last().or_else(|| urls.first()) {
                    image_urls.push(picked.clone());
                    let live: Vec<String> = img["video"]["play_addr"]["url_list"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str())
                                .filter(|s| !s.is_empty())
                                .map(|s| s.replace("playwm", "play"))
                                .collect()
                        })
                        .unwrap_or_default();
                    image_live_url_groups.push(live);
                }
            }
            if !image_urls.is_empty() {
                return Ok(VideoInfo {
                    aweme_id,
                    title,
                    author,
                    author_uid,
                    sec_uid,
                    cover_url: if cover_url.is_empty() {
                        image_urls[0].clone()
                    } else {
                        cover_url
                    },
                    image_urls,
                    image_live_url_groups,
                    is_image: true,
                    music_title,
                    source: "douyin".into(),
                    duration,
                    digg_count,
                    comment_count,
                    share_count,
                    create_time,
                    ..Default::default()
                });
            }
        }
    }

    let mut quality_options: Vec<(String, String)> = Vec::new();
    let mut quality_sizes: HashMap<String, u64> = HashMap::new();
    let mut url_backups: HashMap<String, Vec<String>> = HashMap::new();

    if let Some(bit_rates) = item["video"]["bit_rate"].as_array() {
        let mut entries = Vec::new();
        for br in bit_rates {
            let urls: Vec<String> = br["play_addr"]["url_list"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.replace("playwm", "play"))
                        .collect()
                })
                .unwrap_or_default();
            if let Some(primary) = urls.first().cloned() {
                let w = br["play_addr"]["width"].as_u64().unwrap_or(0);
                let h = br["play_addr"]["height"].as_u64().unwrap_or(0);
                let rate = br["bit_rate"].as_u64().unwrap_or(0);
                let fps = br["FPS"]
                    .as_u64()
                    .or_else(|| br["FPS"].as_f64().map(|f| f.round() as u64))
                    .unwrap_or(0);
                let gear = br["gear_name"].as_str().unwrap_or("").replace('_', " ");
                let mut lbl = if w > 0 && h > 0 {
                    format!("{w}×{h}")
                } else if h > 0 {
                    format!("{h}p")
                } else if !gear.trim().is_empty() {
                    gear.trim().to_string()
                } else {
                    format!("{}kbps", rate / 1000)
                };
                if rate > 0 {
                    lbl.push_str(&format!(" · {}kbps", rate / 1000));
                }
                if fps > 0 {
                    lbl.push_str(&format!(" · {fps}fps"));
                }
                let dsz = br["data_size"]
                    .as_u64()
                    .filter(|&x| x > 0)
                    .or_else(|| br["play_addr"]["data_size"].as_u64())
                    .unwrap_or(0);
                entries.push(((w.max(h), w.min(h), fps, rate), lbl, primary, dsz, urls));
            }
        }
        entries.sort_by_key(|e| std::cmp::Reverse(e.0));
        let mut seen = HashSet::new();
        for (_, lbl, primary, dsz, urls) in entries {
            if seen.insert(primary.clone()) {
                if dsz > 0 {
                    quality_sizes.insert(primary.clone(), dsz);
                }
                if urls.len() > 1 {
                    url_backups.insert(primary.clone(), urls[1..].to_vec());
                }
                quality_options.push((lbl, primary));
            }
        }
    }

    if quality_options.is_empty() {
        let urls: Vec<String> = item["video"]["play_addr"]["url_list"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.replace("playwm", "play"))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(primary) = urls.first().cloned() {
            if urls.len() > 1 {
                url_backups.insert(primary.clone(), urls[1..].to_vec());
            }
            quality_options.push(("最高画质".into(), primary));
        }
    }

    if quality_options.is_empty() {
        return Err("作品数据中无有效下载地址".into());
    }

    let play_url = quality_options[0].1.clone();
    let quality = quality_options[0].0.clone();
    let play_url_candidates = quality_options.iter().map(|(_, u)| u.clone()).collect();

    Ok(VideoInfo {
        aweme_id,
        title,
        author,
        author_uid,
        sec_uid,
        cover_url,
        play_url: play_url.clone(),
        raw_play_url: play_url,
        play_url_candidates,
        quality,
        quality_options,
        quality_sizes,
        url_backups,
        music_title,
        source: "douyin".into(),
        duration,
        digg_count,
        comment_count,
        share_count,
        create_time,
        ..Default::default()
    })
}

pub async fn parse_douyin_fast(pool: &HttpPool, url: &str, cookie: &str) -> Result<VideoInfo, String> {
    let client = pool.client_for(url).map_err(|e| e.to_string())?;
    let ck = clean_cookie(cookie);

    // 第 1 步：跟随短链跳转（完整保留 Cookie 罐与查询参数如 from=web_code_link&from_ssr=1）
    let mut direct_html = String::new();
    let mut final_url = url.to_string();
    let mut req = client
        .get(url)
        .header("User-Agent", MOBILE_USER_AGENT)
        .header("Referer", "https://www.douyin.com/")
        .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
        .timeout(Duration::from_secs(15));
    if !ck.is_empty() {
        req = req.header("Cookie", &ck);
    }
    if let Ok(resp) = req.send().await {
        final_url = resp.url().to_string();
        if let Ok(text) = resp.text().await {
            direct_html = text;
        }
    }

    let Some((kind, aweme_id)) = parse_douyin_ids(&final_url) else {
        return Err(format!("未能识别抖音作品 ID: {final_url}"));
    };
    if kind == "user" {
        return Err("检测到用户主页链接，请在「批量抓拍」页面解析作者作品".into());
    }

    // 第 2 步：先检查跳转落地页本身是否已有完整作品 JSON（实测很多短链第一次跳转页直接含 _ROUTER_DATA）
    if !direct_html.is_empty() {
        if let Some(data) = extract_page_json(&direct_html) {
            if let Some(item) = find_douyin_item(&data, 0) {
                if let Ok(info) = build_video_info(item, &aweme_id) {
                    return Ok(info);
                }
            }
        }
    }

    // 第 3 步：按顺序尝试分享页（带 ttwid Cookie 重试 2 轮 × video/note）
    let page_order = if kind == "note" { ["note", "video"] } else { ["video", "note"] };
    for attempt in 0..2 {
        for p in page_order {
            let share_url = format!("https://www.iesdouyin.com/share/{p}/{aweme_id}/?from=web_code_link&from_ssr=1");
            let mut sreq = client
                .get(&share_url)
                .header("User-Agent", MOBILE_USER_AGENT)
                .header("Referer", "https://www.douyin.com/")
                .timeout(Duration::from_secs(12));
            if !ck.is_empty() {
                sreq = sreq.header("Cookie", &ck);
            }
            if let Ok(resp) = sreq.send().await {
                if let Ok(html) = resp.text().await {
                    if let Some(data) = extract_page_json(&html) {
                        if let Some(item) = find_douyin_item(&data, 0) {
                            if let Ok(info) = build_video_info(item, &aweme_id) {
                                return Ok(info);
                            }
                        }
                    }
                }
            }
        }
        if attempt == 0 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    // 第 4 步：iesdouyin iteminfo JSON 兜底
    let iteminfo_url = format!("https://www.iesdouyin.com/web/api/v2/aweme/iteminfo/?item_ids={aweme_id}");
    if let Ok(resp) = client
        .get(&iteminfo_url)
        .header("User-Agent", MOBILE_USER_AGENT)
        .header("Referer", "https://www.iesdouyin.com/")
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        if let Ok(val) = resp.json::<Value>().await {
            if let Some(item) = val["item_list"].as_array().and_then(|a| a.first()) {
                if let Ok(info) = build_video_info(item, &aweme_id) {
                    return Ok(info);
                }
            }
        }
    }

    // 第 5 步：iesdouyin detail 接口兜底
    let detail_url = format!(
        "https://www.iesdouyin.com/aweme/v1/aweme/detail/?aweme_id={aweme_id}&aid=1128&version_name=23.5.0&device_platform=android&os_version=2333"
    );
    let mut dreq = client
        .get(&detail_url)
        .header("User-Agent", DEFAULT_USER_AGENT)
        .header("Referer", "https://www.douyin.com/")
        .timeout(Duration::from_secs(10));
    if !ck.is_empty() {
        dreq = dreq.header("Cookie", &ck);
    }
    if let Ok(resp) = dreq.send().await {
        if let Ok(val) = resp.json::<Value>().await {
            if let Some(item) = val.get("aweme_detail") {
                if let Ok(info) = build_video_info(item, &aweme_id) {
                    return Ok(info);
                }
            }
        }
    }

    Err("抖音分享页与匿名 API 均未返回作品数据（可能命中风控）".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_douyin_item_skips_empty_item_list_elsewhere() {
        let json = serde_json::json!({
            "loaderData": {
                "video_layout": { "item_list": [] },
                "video_(id)/page": {
                    "videoInfoRes": {
                        "item_list": [{
                            "aweme_id": "12345",
                            "desc": "real video",
                            "video": { "play_addr": { "url_list": ["https://example.com/playwm/1.mp4"] } }
                        }]
                    }
                }
            }
        });
        let found = find_douyin_item(&json, 0).unwrap();
        assert_eq!(found["aweme_id"], "12345");
    }
}
