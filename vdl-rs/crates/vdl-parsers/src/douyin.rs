//! 抖音单作品原生极速解析（完整对齐 Python `DouyinParser`：CookieStore + ttwid 会话重试 + `_find_item` + `RENDER_DATA`/`_ROUTER_DATA` + `iteminfo`/`detail` 兜底）。
use crate::{check_cloudflare_page, check_http_block, ParseBlockReason};
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use url::Url;
use vdl_core::domain::{host_is, Platform, MOBILE_USER_AGENT};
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

fn parse_extra_json(val: &Value) -> Option<Value> {
    if val.is_object() {
        Some(val.clone())
    } else if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            serde_json::from_str::<Value>(trimmed).ok()
        }
    } else {
        None
    }
}

/// 从抖音 `bit_rate[]` 项提取 `(是否纯视频DASH, 音频等级, 音频码率 bps)`。
/// 音频等级：`0=未知/无音频`，`1=HE-AAC/低码率`，`2=>=96kbps未知profile`，`3=AAC-LC/无损`。
fn extract_bit_rate_audio_profile(br: &Value) -> (bool, u8, u64) {
    let ve = br.get("video_extra").and_then(parse_extra_json);
    let ae = br.get("audio_extra").and_then(parse_extra_json);
    let pick_str = |key: &str| -> String {
        ae.as_ref()
            .and_then(|v| v.get(key))
            .and_then(|v| v.as_str())
            .or_else(|| ve.as_ref().and_then(|v| v.get(key)).and_then(|v| v.as_str()))
            .or_else(|| br.get(key).and_then(|v| v.as_str()))
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    };
    let fmt = pick_str("format");
    if fmt == "dash" {
        return (true, 0, 0);
    }
    let abr = ae
        .as_ref()
        .and_then(|v| v.get("audio_bitrate"))
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
        .or_else(|| {
            ve.as_ref()
                .and_then(|v| v.get("audio_bitrate"))
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
        })
        .unwrap_or(0);
    let prof = pick_str("audio_profile");
    let gear = pick_str("audio_gear_name");
    let tier = if prof.contains("he") || gear.contains("he") {
        1
    } else if prof.contains("lc")
        || prof.contains("flac")
        || prof.contains("lossless")
        || gear.contains("lc")
    {
        3
    } else if abr >= 96_000 {
        2
    } else if abr > 0 {
        1
    } else {
        0
    };
    (false, tier, abr)
}

fn should_upgrade_audio(target: (u8, u64), best: (u8, u64)) -> bool {
    let (t_tier, t_abr) = target;
    let (b_tier, b_abr) = best;
    if t_tier == 0 || (b_tier < 2 && b_abr < 96_000) {
        return false;
    }
    (t_tier == 1 && (b_tier > 1 || b_abr >= t_abr.saturating_add(24_000)))
        || (b_tier > t_tier && b_abr >= t_abr.saturating_add(24_000))
        || (b_abr >= t_abr.saturating_add(48_000))
}

fn extract_dash_audio_candidates(video: &Value) -> Vec<String> {
    let Some(arr) = video.get("bit_rate_audio").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut best_rate = 0u64;
    let mut best_urls = Vec::new();
    for item in arr {
        let meta = &item["audio_meta"];
        let rate = meta["bitrate"].as_u64().unwrap_or(0);
        let ul = &meta["url_list"];
        let mut cands = Vec::new();
        for key in ["main_url", "backup_url", "fallback_url"] {
            if let Some(u) = ul.get(key).and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                cands.push(u.to_string());
            }
        }
        if !cands.is_empty() && (best_urls.is_empty() || rate > best_rate) {
            best_rate = rate;
            best_urls = cands;
        }
    }
    best_urls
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
    let mut audio_map: HashMap<String, String> = HashMap::new();
    let mut audio_upgrade_map: HashMap<String, String> = HashMap::new();
    let mut url_backups: HashMap<String, Vec<String>> = HashMap::new();
    let mut audio_backups: HashMap<String, Vec<String>> = HashMap::new();

    if let Some(bit_rates) = item["video"]["bit_rate"].as_array() {
        struct ParsedEntry {
            sort_key: (u64, u64, u64, u64),
            lbl: String,
            primary: String,
            dsz: u64,
            urls: Vec<String>,
            is_dash_only: bool,
            audio_tier: u8,
            audio_br: u64,
        }
        let mut entries: Vec<ParsedEntry> = Vec::new();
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
                let (is_dash_only, audio_tier, audio_br) = extract_bit_rate_audio_profile(br);
                entries.push(ParsedEntry {
                    sort_key: (w.max(h), w.min(h), fps, rate),
                    lbl,
                    primary,
                    dsz,
                    urls,
                    is_dash_only,
                    audio_tier,
                    audio_br,
                });
            }
        }
        entries.sort_by_key(|e| std::cmp::Reverse(e.sort_key));
        let mut seen = HashSet::new();
        let mut deduped: Vec<ParsedEntry> = Vec::new();
        for e in entries {
            if seen.insert(e.primary.clone()) {
                if e.dsz > 0 {
                    quality_sizes.insert(e.primary.clone(), e.dsz);
                }
                if e.urls.len() > 1 {
                    url_backups.insert(e.primary.clone(), e.urls[1..].to_vec());
                }
                quality_options.push((e.lbl.clone(), e.primary.clone()));
                deduped.push(e);
            }
        }

        let best_mp4_audio = deduped
            .iter()
            .filter(|e| !e.is_dash_only && (e.audio_tier >= 2 || e.audio_br >= 96_000))
            .max_by_key(|e| {
                (
                    e.audio_tier,
                    e.audio_br,
                    std::cmp::Reverse(if e.dsz > 0 { e.dsz } else { u64::MAX }),
                )
            })
            .map(|e| (e.primary.clone(), e.audio_tier, e.audio_br));

        let dash_fallback_audio = extract_dash_audio_candidates(&item["video"]);
        for e in &deduped {
            if e.is_dash_only {
                if let Some((ref au, _, _)) = best_mp4_audio {
                    audio_map.insert(e.primary.clone(), au.clone());
                } else if let Some(first_a) = dash_fallback_audio.first() {
                    audio_map.insert(e.primary.clone(), first_a.clone());
                    if dash_fallback_audio.len() > 1 {
                        audio_backups.insert(first_a.clone(), dash_fallback_audio[1..].to_vec());
                    }
                }
            } else if let Some((ref best_u, best_tier, best_abr)) = best_mp4_audio {
                if best_u != &e.primary
                    && should_upgrade_audio((e.audio_tier, e.audio_br), (best_tier, best_abr))
                {
                    audio_upgrade_map.insert(e.primary.clone(), best_u.clone());
                }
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
        audio_map,
        audio_upgrade_map,
        url_backups,
        audio_backups,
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

pub(crate) fn can_enrich(info: &VideoInfo) -> bool {
    if info.is_image {
        !info.image_live_url_groups.iter().any(|group| !group.is_empty())
    } else {
        info.quality_options.len() <= 1
    }
}

fn best_video_quality(info: &VideoInfo) -> (u32, u32) {
    static RESOLUTION: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)([0-9]{2,5})×([0-9]{2,5})|([0-9]{3,4})p\b").unwrap()
    });
    static FPS: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"(?i)([0-9]{2,3})fps").unwrap());

    let labels = info.quality_options.iter().map(|(label, _)| label);
    let resolution = labels.clone().filter_map(|label| RESOLUTION.captures(label))
        .flat_map(|captures| (1..=3).filter_map(move |i| {
            captures.get(i).and_then(|value| value.as_str().parse::<u32>().ok())
        }))
        .max().unwrap_or(0);
    let fps = labels.filter_map(|label| FPS.captures(label))
        .filter_map(|captures| captures[1].parse::<u32>().ok())
        .max().unwrap_or(0);
    (resolution, fps)
}

pub(crate) fn merge_enrichment(info: &mut VideoInfo, rich: VideoInfo) -> bool {
    if info.aweme_id != rich.aweme_id || info.is_image != rich.is_image {
        return false;
    }
    if info.is_image {
        if !rich.image_live_url_groups.iter().any(|group| !group.is_empty())
            || rich.image_live_url_groups.len() != rich.image_urls.len()
            || rich.image_urls.len() < info.image_urls.len()
        {
            return false;
        }
        if rich.image_urls.len() == info.image_urls.len() {
            info.image_live_url_groups = rich.image_live_url_groups;
            return true;
        }
    } else if rich.quality_options.len() <= info.quality_options.len()
        && best_video_quality(&rich) <= best_video_quality(info)
        && (!info.audio_upgrade_map.is_empty() || rich.audio_upgrade_map.is_empty())
    {
        return false;
    }
    *info = rich;
    true
}

fn cookie_has_ttwid(cookie: &str) -> bool {
    cookie.split(';').any(|kv| {
        kv.trim()
            .split_once('=')
            .is_some_and(|(k, v)| k.trim().eq_ignore_ascii_case("ttwid") && !v.trim().is_empty())
    })
}

fn check_douyin_url(url: &Url) -> Result<(), String> {
    let host = url.host_str().unwrap_or_default();
    if !host_is(host, "douyin.com") && !host_is(host, "iesdouyin.com") {
        return Ok(());
    }
    let path = url.path().trim_end_matches('/');
    if matches!(path, "/login" | "/passport/web/login") {
        return Err(ParseBlockReason::LoginRequired.error("抖音要求登录"));
    }
    if matches!(path, "/captcha" | "/challenge") || path.starts_with("/captcha/") {
        return Err(ParseBlockReason::VerificationRequired.error("抖音要求安全验证"));
    }
    Ok(())
}

async fn resolve_douyin_target(
    pool: &HttpPool,
    url: &str,
    auth_cookie: Option<&str>,
) -> Result<(String, String), String> {
    if let Ok(parsed) = Url::parse(url) {
        check_douyin_url(&parsed)?;
    }
    if parse_douyin_ids(url).is_some() {
        return Ok((url.to_string(), String::new()));
    }
    let Ok(nr_client) = pool.no_redirect_client_for(url) else {
        return Ok((url.to_string(), String::new()));
    };
    let mut cur = url.to_string();
    for _ in 0..6 {
        let mut req = nr_client
            .get(&cur)
            .header("User-Agent", MOBILE_USER_AGENT)
            .header("Referer", "https://www.douyin.com/")
            .header(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .timeout(Duration::from_secs(10));
        if let Some(ck) = auth_cookie {
            req = req.header("Cookie", ck);
        }
        let Ok(resp) = req.send().await else {
            break;
        };
        check_http_block(&resp, Platform::Douyin)?;
        if resp.status().is_redirection() {
            if let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            {
                if let Ok(joined) = resp.url().join(loc) {
                    check_douyin_url(&joined)?;
                    cur = joined.to_string();
                    if parse_douyin_ids(&cur).is_some() {
                        return Ok((cur, String::new()));
                    }
                    continue;
                }
            }
            break;
        }
        let final_url = resp.url().to_string();
        let html = resp.text().await.unwrap_or_default();
        check_cloudflare_page(&html, Platform::Douyin)?;
        return Ok((final_url, html));
    }
    Ok((cur, String::new()))
}

async fn fetch_share_page_item(
    client: &reqwest::Client,
    kind: &str,
    aweme_id: &str,
    auth_cookie: Option<&str>,
) -> Result<Option<VideoInfo>, String> {
    let share_url = format!(
        "https://www.iesdouyin.com/share/{kind}/{aweme_id}/?from=web_code_link&from_ssr=1"
    );
    let mut sreq = client
        .get(&share_url)
        .header("User-Agent", MOBILE_USER_AGENT)
        .header("Referer", "https://www.douyin.com/")
        .timeout(Duration::from_secs(10));
    if let Some(ck) = auth_cookie {
        sreq = sreq.header("Cookie", ck);
    }
    let Ok(resp) = sreq.send().await else {
        return Ok(None);
    };
    check_http_block(&resp, Platform::Douyin)?;
    check_douyin_url(resp.url())?;
    let Ok(html) = resp.text().await else {
        return Ok(None);
    };
    check_cloudflare_page(&html, Platform::Douyin)?;
    Ok(page_video_info(&html, aweme_id))
}

fn page_video_info(html: &str, aweme_id: &str) -> Option<VideoInfo> {
    let data = extract_page_json(html)?;
    let item = find_douyin_item(&data, 0)?;
    build_video_info(item, aweme_id).ok()
}

pub async fn parse_douyin_fast(pool: &HttpPool, url: &str, cookie: &str) -> Result<VideoInfo, String> {
    let client = pool.client_for(url).map_err(|e| e.to_string())?;
    let ck = clean_cookie(cookie);
    // 手动 Cookie 头会覆盖 reqwest CookieJar 中刚拿到的 ttwid；仅当用户显式携带 ttwid 时才附带，
    // 否则交由会话 CookieStore 自动收集并回传 ttwid，防止 iesdouyin 分享页回传空壳页触发无效重试。
    let auth_cookie = cookie_has_ttwid(&ck).then_some(ck.as_str());

    let (final_url, direct_html) = resolve_douyin_target(pool, url, auth_cookie).await?;
    let Some((kind, aweme_id)) = parse_douyin_ids(&final_url) else {
        return Err(format!("未能识别抖音作品 ID: {final_url}"));
    };
    if kind == "user" {
        return Err("检测到用户主页链接，请在「批量抓拍」页面解析作者作品".into());
    }
    if !direct_html.is_empty() {
        if let Some(info) = page_video_info(&direct_html, &aweme_id) {
            return Ok(info);
        }
    }

    // 分享页未返回作品时保留 ttwid 会话重试，并尝试旧链接可能使用的另一作品类型。
    let other_kind = if kind == "note" { "video" } else { "note" };
    for target_kind in [kind, kind, other_kind] {
        if let Some(info) = fetch_share_page_item(&client, target_kind, &aweme_id, auth_cookie).await? {
            return Ok(info);
        }
    }
    Err("抖音分享页未返回作品数据（可能命中风控）".into())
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

    #[test]
    fn douyin_populates_audio_upgrade_map_only_when_better_aac_lc_exists() {
        let item = serde_json::json!({
            "aweme_id": "771279",
            "desc": "audio test",
            "video": {
                "bit_rate": [
                    {
                        "gear_name": "adapt_lowest_4_1",
                        "bit_rate": 2417555,
                        "FPS": 30,
                        "data_size": 5613564,
                        "audio_extra": r#"{"audio_profile":"aac_he_v2","audio_bitrate":47367,"audio_gear_name":"64k_aac_he_v2","format":"mp4"}"#,
                        "play_addr": { "width": 2160, "height": 2160, "url_list": ["https://ex/2160_main.mp4", "https://ex/2160_bak.mp4"] }
                    },
                    {
                        "gear_name": "normal_720_0",
                        "bit_rate": 1853495,
                        "FPS": 30,
                        "data_size": 4303816,
                        "audio_extra": r#"{"audio_profile":"aac_lc","audio_bitrate":128424,"audio_gear_name":"128k_aac_lc","format":"mp4"}"#,
                        "play_addr": { "width": 720, "height": 720, "url_list": ["https://ex/720_main.mp4", "https://ex/720_bak.mp4"] }
                    },
                    {
                        "gear_name": "normal_540_0",
                        "bit_rate": 1951627,
                        "FPS": 30,
                        "data_size": 4531680,
                        "audio_extra": r#"{"audio_bitrate":128424,"audio_gear_name":"128k_unknown","format":"mp4"}"#,
                        "play_addr": { "width": 576, "height": 576, "url_list": ["https://ex/540_main.mp4"] }
                    },
                    {
                        "gear_name": "adapt_lowest_4_1",
                        "bit_rate": 2360000,
                        "FPS": 30,
                        "data_size": 5400000,
                        "video_extra": r#"{"format":"dash"}"#,
                        "play_addr": { "width": 2160, "height": 2160, "url_list": ["https://ex/2160_dash.mp4"] }
                    }
                ]
            }
        });
        let info = build_video_info(&item, "771279").unwrap();
        assert_eq!(info.audio_upgrade_map.get("https://ex/2160_main.mp4").map(String::as_str), Some("https://ex/720_main.mp4"));
        assert!(!info.audio_upgrade_map.contains_key("https://ex/720_main.mp4"));
        assert!(!info.audio_upgrade_map.contains_key("https://ex/540_main.mp4"));
        // 纯视频 DASH 档应通过 audio_map 绑定伴音，而不进入 audio_upgrade_map
        assert_eq!(info.audio_map.get("https://ex/2160_dash.mp4").map(String::as_str), Some("https://ex/720_main.mp4"));
        assert!(!info.audio_upgrade_map.contains_key("https://ex/2160_dash.mp4"));
        assert_eq!(info.backups_of("https://ex/720_main.mp4"), vec!["https://ex/720_bak.mp4"]);
    }

    #[test]
    fn detail_adds_live_tracks_and_preserves_native_images() {
        let mut native = VideoInfo {
            aweme_id: "1234".into(),
            is_image: true,
            image_urls: vec!["https://example.test/native.jpg".into()],
            image_live_url_groups: vec![Vec::new()],
            ..Default::default()
        };
        assert!(can_enrich(&native));
        let mut rich = native.clone();
        rich.image_urls[0] = "https://example.test/detail.jpg".into();
        assert!(!merge_enrichment(&mut native, rich.clone()));
        rich.image_live_url_groups[0].push("https://example.test/live.mp4".into());
        assert!(merge_enrichment(&mut native, rich));
        assert_eq!(native.image_urls[0], "https://example.test/native.jpg");
        assert_eq!(native.image_live_url_groups[0][0], "https://example.test/live.mp4");
        assert!(!can_enrich(&native));
    }

    #[test]
    fn detail_can_improve_a_single_quality_and_skips_native_multi_quality() {
        let mut native = VideoInfo {
            aweme_id: "1234".into(),
            quality_options: vec![("1080p · 30fps".into(), "https://example.test/30.mp4".into())],
            ..Default::default()
        };
        assert!(can_enrich(&native));
        let mut rich = native.clone();
        rich.quality_options[0] = ("1920×1080 · 60fps".into(), "https://example.test/60.mp4".into());
        assert!(merge_enrichment(&mut native, rich));
        assert_eq!(native.quality_options[0].0, "1920×1080 · 60fps");
        native.quality_options.push(("720p".into(), "https://example.test/720.mp4".into()));
        assert!(!can_enrich(&native));
    }

    #[test]
    fn cookie_has_ttwid_detects_non_empty_ttwid_only() {
        assert!(!cookie_has_ttwid(""));
        assert!(!cookie_has_ttwid("sessionid=abc123; msToken=xyz"));
        assert!(!cookie_has_ttwid("sessionid=abc123; ttwid=; other=1"));
        assert!(cookie_has_ttwid("sessionid=abc123; ttwid=1%7Cabc; other=1"));
        assert!(cookie_has_ttwid("TTWID=val"));
    }
}
