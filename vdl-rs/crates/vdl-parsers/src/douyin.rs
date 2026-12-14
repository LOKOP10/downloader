//! 抖音公开分享页解析。复用同一作品已有的画质、图集和 Live 信息。
use crate::{check_cloudflare_page, check_http_block, ParseBlockReason};
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;
use url::Url;
use vdl_core::domain::{extract_first_url, host_is, Platform, MOBILE_USER_AGENT};
use vdl_core::http_pool::HttpPool;
use vdl_core::models::{clean_cookie, VideoInfo};

/// 链接可能同时携带分享路径和普通路径。保留原来的类别优先级和首次匹配规则。
fn douyin_post_path(url: &str) -> Option<(&'static str, &str)> {
    static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+").unwrap());
    for (marker, kind) in [
        ("/share/note", "note"),
        ("/share/video", "video"),
        ("/note", "note"),
        ("/video", "video"),
    ] {
        // 分隔符单独判断，让 /video/video/123 仍能找到第二个标记。
        for (pos, _) in url.match_indices(marker) {
            let Some(rest) = url[pos + marker.len()..].strip_prefix('/') else {
                continue;
            };
            let end = rest.bytes().take_while(u8::is_ascii_digit).count();
            if rest.as_bytes().get(end).is_some_and(|b| !b.is_ascii()) {
                if let Some(id) = DIGITS.find(rest) {
                    return Some((kind, id.as_str()));
                }
            } else if end > 0 {
                return Some((kind, &rest[..end]));
            }
        }
    }
    None
}

pub fn parse_douyin_ids(url: &str) -> Option<(&'static str, String)> {
    let user = url.split("/user/").skip(1).find_map(|part| {
        let len = part.bytes()
            .take_while(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            .count();
        (len > 0).then_some(&part[..len])
    });
    if let Some(uid) = user {
        if url.contains("sec_uid") || uid.starts_with("MS4") {
            return Some(("user", uid.to_owned()));
        }
    }
    let parsed = if url.contains('?') {
        Url::parse(url).ok()
    } else {
        None
    };
    if let Some(parsed) = &parsed {
        if let Some((_, mid)) = parsed.query_pairs().find(|(k, _)| k == "modal_id") {
            if !mid.is_empty() {
                return Some(("video", mid.into_owned()));
            }
        }
    }
    if let Some((kind, id)) = douyin_post_path(url) {
        return Some((kind, id.to_owned()));
    }
    if let Some(uid) = user {
        return Some(("user", uid.to_owned()));
    }
    if let Some(parsed) = parsed {
        if let Some((_, sec_uid)) = parsed
            .query_pairs()
            .find(|(k, v)| k == "sec_uid" && !v.trim().is_empty())
        {
            return Some(("user", sec_uid.into_owned()));
        }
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

const BIT_RATES: &[&str] = &["bit_rate", "bitRate", "bit_rate_list", "bitRateList"];
const PLAY_ADDRS: &[(&str, &str)] = &[
    ("play_addr", ""), ("playAddr", ""),
    ("play_addr_h264", "H.264"), ("playAddrH264", "H.264"),
    ("play_addr_264", "H.264"), ("playAddr264", "H.264"),
    ("play_addr_265", "H.265"), ("playAddr265", "H.265"),
    ("play_addr_h265", "H.265"), ("playAddrH265", "H.265"),
];

fn rows<'a>(node: &'a Value, keys: &'static [&str]) -> impl Iterator<Item = &'a Value> {
    keys.iter().filter_map(|k| node.get(*k)?.as_array()).flatten()
}

/// 按作品字段的优先顺序查找第一条带视频或图集数据的记录。
pub fn find_douyin_item(node: &Value, depth: usize) -> Option<&Value> {
    let mut first = None;
    visit_media_items(node, depth, &mut |item| {
        first = Some(item);
        true
    });
    first
}

// 先访问作品字段，避免在推荐列表里误取另一条。回调返回 true 时提前结束。
fn visit_media_items<'a>(node: &'a Value, depth: usize, visit: &mut impl FnMut(&'a Value) -> bool) -> bool {
    if depth > 12 {
        return false;
    }
    match node {
        Value::Object(map) => {
            let video = &node["video"];
            if PLAY_ADDRS.iter().any(|(key, _)| !video[*key].is_null())
                || rows(video, BIT_RATES).next().is_some()
                || rows(video, &["bit_rate_audio", "bitRateAudio"]).next().is_some()
                || node["images"].as_array().is_some_and(|a| !a.is_empty())
            {
                return visit(node);
            }
            const KEYS: [&str; 6] = [
                "item_list", "itemList", "aweme_list", "awemeList", "aweme_detail", "awemeDetail",
            ];
            KEYS.iter().filter_map(|key| map.get(*key))
                .chain(map.iter().filter(|(k, _)| !KEYS.contains(&k.as_str())).map(|(_, v)| v))
                .any(|v| visit_media_items(v, depth + 1, visit))
        }
        Value::Array(arr) => arr.iter().any(|v| visit_media_items(v, depth + 1, visit)),
        _ => false,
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
    page_payloads(html).next()
}

fn page_payloads(html: &str) -> impl Iterator<Item = Value> + '_ {
    // 只读取页面明确标识的 JSON。总大小受限，不执行脚本，也不从普通文案猜测地址。
    static SCRIPT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<script\b([^>]*)>(.*?)</script\s*>").unwrap()
    });
    static DATA_ID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)\sid\s*=\s*["'](?:RENDER_DATA|__NEXT_DATA__)["']"#).unwrap()
    });
    let html = if html.len() <= MAX_PROFILE_BYTES { html } else { "" };
    SCRIPT.captures_iter(html).filter_map(|cap| {
        let body = cap[2].trim();
        let raw = if DATA_ID.is_match(&cap[1]) {
            body
        } else {
            body.strip_prefix("window._ROUTER_DATA")
                .or_else(|| body.strip_prefix("window.__INITIAL_STATE__"))?
                .trim_start().strip_prefix('=')?.trim().trim_end_matches(';')
        };
        if raw.starts_with('%') {
            serde_json::from_str(&percent_decode(raw)).ok()
        } else {
            serde_json::from_str(raw).ok()
        }
    })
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

fn number(node: &Value, keys: &[&str]) -> u64 {
    keys.iter().find_map(|key| {
        let value = node.get(*key)?;
        if let Some(n) = value.as_u64() {
            return (n > 0).then_some(n);
        }
        let n = value.as_f64().or_else(|| value.as_str()?.trim().parse::<f64>().ok())?;
        (n >= 0.5 && n < u64::MAX as f64).then(|| n.round() as u64)
    }).unwrap_or(0)
}

fn address_text(value: &Value) -> Option<&str> {
    value.as_str().or_else(|| value["src"].as_str()).or_else(|| value["url"].as_str())
}

// 同一地址对象里的主备 URL 始终属于同一个流。保留站点原始顺序及查询串。
fn media_urls(addr: &Value, video: bool) -> Vec<String> {
    let list = profile_field(addr, "url_list", "urlList");
    let list = if list.is_null() { addr } else { list };
    let mut urls = Vec::new();
    let mut add = |v: &Value| {
        for entry in v.as_array().map_or(std::slice::from_ref(v), Vec::as_slice) {
            if urls.len() >= MAX_MIRRORS {
                break;
            }
            let Some(raw) = address_text(entry).map(str::trim) else {
                continue;
            };
            // 公开页面中的 src 可能省略协议。只解析已有的网络路径引用。
            let absolute;
            let raw = if raw.starts_with("//") && !raw.starts_with("///") {
                absolute = format!("https:{raw}");
                absolute.as_str()
            } else {
                raw
            };
            if !Url::parse(raw).is_ok_and(|u| matches!(u.scheme(), "https" | "http") && u.has_host()) {
                continue;
            }
            let url = if video { raw.replace("playwm", "play") } else { raw.to_owned() };
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    };
    if list.is_object() {
        for key in ["main_url", "mainUrl", "src", "url", "backup_url", "backupUrl", "fallback_url", "fallbackUrl"] {
            add(&list[key]);
        }
    } else {
        add(list);
    }
    urls
}

/// 从抖音 `bit_rate[]` 项提取 `(是否纯视频DASH, 音频等级, 音频码率 bps)`。
/// 音频等级：`0=未知/无音频`，`1=HE-AAC/低码率`，`2=>=96kbps未知profile`，`3=AAC-LC/无损`。
fn extract_bit_rate_audio_profile(br: &Value) -> (bool, u8, u64) {
    let ve = parse_extra_json(profile_field(br, "video_extra", "videoExtra"));
    let ae = parse_extra_json(profile_field(br, "audio_extra", "audioExtra"));
    let meta = [ae.as_ref(), ve.as_ref(), Some(br)];
    let pick_str = |key: &str, camel: &str| {
        meta.iter().flatten().find_map(|v| profile_field(v, key, camel).as_str())
            .unwrap_or("").trim().to_ascii_lowercase()
    };
    if meta.iter().flatten().any(|v| v["format"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("dash"))) {
        return (true, 0, 0);
    }
    let abr = meta.iter().flatten().map(|v| number(v, &["audio_bitrate", "audioBitrate", "audioBitRate"]))
        .find(|&rate| rate > 0).unwrap_or(0);
    let prof = pick_str("audio_profile", "audioProfile");
    let gear = pick_str("audio_gear_name", "audioGearName");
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

fn extract_dash_audio_candidates(videos: &[&Value]) -> Vec<String> {
    let mut best_rate = 0;
    let mut best_urls = Vec::new();
    for item in videos.iter().flat_map(|v| rows(v, &["bit_rate_audio", "bitRateAudio"])) {
        let meta = profile_field(item, "audio_meta", "audioMeta");
        let rate = number(meta, &["bitrate", "bit_rate", "bitRate"]);
        if best_urls.is_empty() || rate > best_rate {
            let urls = media_urls(meta, false);
            if !urls.is_empty() {
                best_rate = rate;
                best_urls = urls;
            }
        }
    }
    best_urls
}

fn item_id(item: &Value) -> Option<String> {
    ["aweme_id", "awemeId", "item_id", "itemId"].iter().find_map(|key| match item.get(*key)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Number(n) => n.as_u64().map(|id| id.to_string()),
        _ => None,
    })
}

// 优先保留码率表的独立主地址，同档描述可以补充备链。
const MAX_MIRRORS: usize = 32;
const MAX_STREAMS: usize = 256;

struct VideoStream {
    urls: Vec<String>,
    width: u64,
    height: u64,
    fps: u64,
    rate: u64,
    size: u64,
    gear: String,
    codec: &'static str,
    dash: bool,
    audio: (u8, u64),
}

impl VideoStream {
    fn rank(&self) -> (u64, u64, u64, u64, u64) {
        let long = self.width.max(self.height);
        let short = self.width.min(self.height);
        (if short > 0 { short } else { long }, long, self.fps, self.rate, self.size)
    }

    fn label(&self) -> String {
        let mut parts = Vec::new();
        match (self.width, self.height) {
            (0, 0) if !self.gear.is_empty() => parts.push(self.gear.clone()),
            (0, 0) => {}
            (0, h) => parts.push(format!("{h}p")),
            (w, 0) => parts.push(format!("宽 {w}px")),
            (w, h) => parts.push(format!("{w}×{h}")),
        }
        if self.rate >= 1000 {
            parts.push(format!("{}kbps", self.rate / 1000));
        } else if self.rate > 0 {
            parts.push(format!("{}bps", self.rate));
        }
        if self.fps > 0 {
            parts.push(format!("{}fps", self.fps));
        }
        if parts.is_empty() {
            parts.push("默认画质".into());
        }
        if !self.codec.is_empty() {
            parts.push(self.codec.into());
        }
        parts.join(" · ")
    }

    // 主地址相同才视为同一条显式分档。普通播放地址可补数据，但不能串联两个分档。
    fn compatible_mirror(&self, other: &Self) -> bool {
        let agrees = |a: u64, b: u64| a == 0 || b == 0 || a == b;
        agrees(self.width, other.width)
            && agrees(self.height, other.height)
            && agrees(self.fps, other.fps)
            && agrees(self.rate, other.rate)
            && agrees(self.size, other.size)
            && (self.codec.is_empty() || other.codec.is_empty() || self.codec == other.codec)
            && (self.gear.is_empty() || other.gear.is_empty() || self.gear == other.gear)
    }

    fn merge(&mut self, other: Self) {
        // 明确的分档先于默认地址入表。后续同源描述只补全缺项。
        if self.width == 0 { self.width = other.width; }
        if self.height == 0 { self.height = other.height; }
        if self.fps == 0 { self.fps = other.fps; }
        if self.rate == 0 { self.rate = other.rate; }
        if self.size == 0 { self.size = other.size; }
        if self.gear.is_empty() { self.gear = other.gear; }
        if self.codec.is_empty() { self.codec = other.codec; }
        self.dash |= other.dash;
        self.audio = self.audio.max(other.audio);
        for url in other.urls {
            if self.urls.len() >= MAX_MIRRORS { break; }
            if !self.urls.contains(&url) { self.urls.push(url); }
        }
    }
}

fn video_codec(row: &Value) -> &'static str {
    let format = profile_field(row, "video_format", "videoFormat").as_str().unwrap_or_default();
    match format.trim().to_ascii_lowercase().as_str() {
        "av1" | "av01" => "AV1",
        "h265" | "h.265" | "hevc" | "hvc1" | "hev1" => "H.265",
        "h264" | "h.264" | "avc" | "avc1" => "H.264",
        _ => match profile_flag(profile_field(row, "is_h265", "isH265")) {
            Some(true) => "H.265",
            Some(false) => "H.264",
            None => "",
        },
    }
}

fn video_streams(videos: &[&Value]) -> Vec<VideoStream> {
    let mut streams: Vec<VideoStream> = Vec::new();
    let mut explicit_count = 0;
    let bit_rates = videos.iter().flat_map(|v| rows(v, BIT_RATES)).map(|v| (v, true));
    for (row, explicit) in bit_rates.chain(videos.iter().map(|&v| (v, false))) {
        for &(key, codec) in PLAY_ADDRS {
            let Some(addr) = row.get(key) else { continue };
            let urls = media_urls(addr, true);
            if urls.is_empty() { continue; }
            let read = |keys: &[&str]| {
                let n = number(addr, keys);
                if n > 0 { n } else { number(row, keys) }
            };
            let (dash, tier, abr) = extract_bit_rate_audio_profile(row);
            let next = VideoStream {
                urls,
                width: read(&["width"]),
                height: read(&["height"]),
                fps: read(&["FPS", "fps", "frame_rate", "frameRate"]),
                rate: read(&["bit_rate", "bitRate", "bitrate"]),
                size: read(&["data_size", "dataSize"]),
                gear: profile_field(row, "gear_name", "gearName").as_str()
                    .unwrap_or("").trim().replace('_', " "),
                codec: if codec.is_empty() { video_codec(row) } else { codec },
                dash,
                audio: (tier, abr),
            };
            if let Some(existing) = streams.iter_mut().find(|s| s.urls[0] == next.urls[0]) {
                existing.merge(next);
            } else if streams.len() < MAX_STREAMS {
                streams.push(next);
            }
        }
        if explicit { explicit_count = streams.len(); }
    }
    // 普通地址仅在能唯一关联时补入某一档。
    let mut i = explicit_count;
    while i < streams.len() {
        let mut matches = (0..i).filter(|&j| {
            let (a, b) = (&streams[i], &streams[j]);
            a.compatible_mirror(b) && a.urls.iter().any(|u| b.urls.contains(u))
        });
        if let (Some(j), None) = (matches.next(), matches.next()) {
            let alias = streams.remove(i);
            streams[j].merge(alias);
        } else {
            i += 1;
        }
    }
    // 多个主地址共用的备用 URL 无法确定所属档位，不给下载器用于换源。
    let mut counts = HashMap::new();
    for url in streams.iter().flat_map(|s| &s.urls) {
        *counts.entry(url.clone()).or_insert(0usize) += 1;
    }
    for s in &mut streams {
        let primary = s.urls[0].clone();
        s.urls.retain(|url| *url == primary || counts[url] == 1);
    }
    streams.sort_by_key(|s| std::cmp::Reverse(s.rank()));
    streams
}

fn build_video_info(item: &Value, fallback_id: &str) -> Result<VideoInfo, String> {
    build_with_videos(item, fallback_id, &[&item["video"]])
}

fn build_with_videos(item: &Value, fallback_id: &str, videos: &[&Value]) -> Result<VideoInfo, String> {
    let aweme_id = item_id(item).unwrap_or_else(|| fallback_id.to_owned());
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
    let sec_uid = profile_field(&item["author"], "sec_uid", "secUid").as_str().unwrap_or("").to_string();
    let music_title = item["music"]["title"].as_str().unwrap_or("").to_string();
    let duration = item["video"]["duration"]
        .as_u64()
        .or_else(|| item["duration"].as_u64())
        .unwrap_or(0);
    let create_time = item["create_time"].as_u64().unwrap_or(0);
    let digg_count = item["statistics"]["digg_count"].as_u64().unwrap_or(0);
    let comment_count = item["statistics"]["comment_count"].as_u64().unwrap_or(0);
    let share_count = item["statistics"]["share_count"].as_u64().unwrap_or(0);

    let video = &item["video"];
    let cover_url = [profile_field(video, "origin_cover", "originCover"), &video["cover"]]
        .into_iter()
        .find_map(|c| profile_field(c, "url_list", "urlList").as_array()?.first()?.as_str())
        .unwrap_or_default()
        .to_owned();

    if let Some(images) = item["images"].as_array() {
        if !images.is_empty() {
            let mut image_urls = Vec::new();
            let mut image_live_url_groups = Vec::new();
            for img in images {
                let urls: Vec<String> = profile_field(img, "url_list", "urlList")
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
                    let addr = profile_field(&img["video"], "play_addr", "playAddr");
                    let live: Vec<String> = profile_field(addr, "url_list", "urlList")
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

    let streams = video_streams(videos);
    if streams.is_empty() {
        return Err("作品数据中无有效下载地址".into());
    }
    let mut extra = HashMap::new();
    if streams.len() == 1 {
        let entries = videos.iter().flat_map(|v| rows(v, BIT_RATES)).count();
        let notice = match entries {
            0 => "只解析到一个视频流，未读到分档表。".into(),
            1 => "分档表包含 1 条记录，本次只有一个可用视频流。".into(),
            _ => format!("分档表包含 {entries} 条记录，本次只识别出一个可用视频流。"),
        };
        extra.insert("quality_notice".into(), notice);
    }

    let best_mp4_audio = streams.iter()
        .filter(|s| !s.dash && (s.audio.0 >= 2 || s.audio.1 >= 96_000))
        .max_by_key(|s| (s.audio, std::cmp::Reverse(if s.size > 0 { s.size } else { u64::MAX })));
    let dash_audio = extract_dash_audio_candidates(videos);
    for stream in &streams {
        let primary = &stream.urls[0];
        quality_options.push((stream.label(), primary.clone()));
        if stream.size > 0 {
            quality_sizes.insert(primary.clone(), stream.size);
        }
        if stream.urls.len() > 1 {
            url_backups.insert(primary.clone(), stream.urls[1..].to_vec());
        }
        if stream.dash {
            if let Some(best) = best_mp4_audio {
                audio_map.insert(primary.clone(), best.urls[0].clone());
            } else if let Some(audio) = dash_audio.first() {
                audio_map.insert(primary.clone(), audio.clone());
                if dash_audio.len() > 1 {
                    audio_backups.insert(audio.clone(), dash_audio[1..].to_vec());
                }
            }
        } else if let Some(best) = best_mp4_audio {
            if &best.urls[0] != primary && should_upgrade_audio(stream.audio, best.audio) {
                audio_upgrade_map.insert(primary.clone(), best.urls[0].clone());
            }
        }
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
        extra,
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

fn merge_enrichment(info: &mut VideoInfo, rich: VideoInfo) -> bool {
    if info.aweme_id != rich.aweme_id || !info.is_image || !rich.is_image
        || !rich.image_live_url_groups.iter().any(|group| !group.is_empty())
        || rich.image_live_url_groups.len() != rich.image_urls.len()
        || rich.image_urls.len() < info.image_urls.len()
    {
        return false;
    }
    if rich.image_urls.len() == info.image_urls.len() {
        info.image_live_url_groups = rich.image_live_url_groups;
    } else {
        *info = rich;
    }
    true
}

pub(crate) fn cookie_has_ttwid(cookie: &str) -> bool {
    cookie.split(';').any(|kv| {
        kv.trim()
            .split_once('=')
            .is_some_and(|(k, v)| k.trim().eq_ignore_ascii_case("ttwid") && !v.trim().is_empty())
    })
}

pub(crate) fn cookie_has_uifid(cookie: &str) -> bool {
    cookie.split(';').any(|kv| {
        kv.trim().split_once('=').is_some_and(|(k, v)| {
            let low = k.trim().to_ascii_lowercase();
            matches!(low.as_str(), "uifid" | "uifid_temp" | "uifidtemp") && !v.trim().is_empty()
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDouyinUser {
    pub sec_uid: String,
    pub resolved_url: String,
}

fn extract_canonical_user_url(html: &str) -> Option<String> {
    static TAGS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)<(?:link|meta)\b[^>]*?\s(?:rel\s*=\s*["']canonical["']|property\s*=\s*["']og:url["'])[^>]*>"#).unwrap()
    });
    static ADDRESS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)\s(?:href|content)\s*=\s*["']([^"']+)["']"#).unwrap());
    TAGS.find_iter(html).find_map(|tag| {
        let candidate = ADDRESS.captures(tag.as_str())?.get(1)?.as_str().trim();
        matches!(parse_douyin_ids(candidate), Some(("user", _))).then(|| candidate.to_owned())
    })
}

/// 一次公开主页响应。没有可用的下一页时，游标归零。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UserPostsPage {
    pub items: Vec<VideoInfo>,
    pub next_cursor: i64,
    pub has_more: bool,
    pub nickname: String,
    pub limited: bool,
}

fn valid_sec_uid(uid: &str) -> bool {
    (1..=256).contains(&uid.len())
        && uid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn public_user_id(url: &Url) -> Result<Option<String>, String> {
    let host = url.host_str().unwrap_or_default();
    if !(host_is(host, "douyin.com") || host_is(host, "iesdouyin.com"))
        || !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return Err("暂不支持该链接，请提供抖音公开主页链接".into());
    }
    check_douyin_url(url)?;
    if matches!(parse_douyin_ids(url.as_str()), Some(("video" | "note", _))) {
        return Err("该链接不是用户主页链接，请在「首页」解析单个作品".into());
    }
    let path = url.path().trim_end_matches('/');
    let path = path
        .strip_prefix("/share/")
        .or_else(|| path.strip_prefix('/'))
        .unwrap_or(path);
    let query_uid = url
        .query_pairs()
        .find(|(key, v)| key == "sec_uid" && !v.is_empty());
    let uid = match path {
        "user" | "" => query_uid.map(|(_, v)| v.into_owned()),
        _ if path.starts_with("user/") => {
            let value = &path[5..];
            if let Some((_, q)) = query_uid {
                if q != value && !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("链接中的作者信息不一致，请重新复制公开主页链接".into());
                }
                Some(q.into_owned())
            } else {
                Some(value.to_owned())
            }
        }
        _ if host == "v.douyin.com" && valid_sec_uid(path) => return Ok(None),
        _ => return Err("该链接不是用户主页链接，请在「首页」解析单个作品".into()),
    };
    uid.filter(|v| valid_sec_uid(v))
        .map(Some)
        .ok_or_else(|| "无效的抖音作者 ID".into())
}

fn profile_number(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

fn profile_flag(value: &Value) -> Option<bool> {
    match value.as_str() {
        Some("true" | "1") => Some(true),
        Some("false" | "0") => Some(false),
        _ => value.as_bool().or_else(|| match value.as_i64()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }),
    }
}

// 只检查页面提示和响应状态，作品文案中的“请登录”等字样不影响公开列表。
fn check_profile_notice(notice: &str) -> Result<(), String> {
    if notice.contains("访问频繁") || notice.contains("过于频繁") || notice == "rate_limited" {
        return Err(ParseBlockReason::RateLimited.error("抖音请求过于频繁，已停止读取主页"));
    }
    if notice.contains("安全验证") || notice.contains("验证码") || notice == "captcha" {
        return Err(ParseBlockReason::VerificationRequired.error("抖音要求安全验证，已停止读取主页"));
    }
    if notice.contains("登录") || notice == "login_required" {
        return Err(ParseBlockReason::LoginRequired.error("抖音要求登录，无法公开读取该主页"));
    }
    if notice.contains("私密账号") || notice.contains("无权访问") || notice.contains("拒绝访问") {
        return Err(ParseBlockReason::AccessDenied.error("该主页未公开，已停止读取"));
    }
    Ok(())
}

fn profile_field<'a>(data: &'a Value, snake: &str, camel: &str) -> &'a Value {
    data.get(snake).unwrap_or(&data[camel])
}

fn public_post_list(data: &Value, rows: &[Value], sec_uid: &str, cursor: i64) -> Option<UserPostsPage> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    let mut incomplete = false;
    for row in rows {
        // 列表可能混入推荐作品。缺少明确作者或作品 ID 时不推测归属。
        if profile_field(&row["author"], "sec_uid", "secUid").as_str() != Some(sec_uid)
            || profile_flag(profile_field(row, "is_private", "isPrivate")) == Some(true)
            || profile_flag(profile_field(&row["status"], "is_delete", "isDelete")) == Some(true)
        {
            incomplete = true;
            continue;
        }
        let Some(id) = item_id(row) else {
            incomplete = true;
            continue;
        };
        if seen.contains(&id) {
            continue;
        }
        let Ok(mut info) = build_video_info(row, &id) else {
            incomplete = true;
            continue;
        };
        info.sec_uid = sec_uid.to_owned();
        seen.insert(id);
        items.push(info);
    }
    let first = items.first()?;
    let user = &data["user"];
    let nickname = user["nickname"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&first.author)
        .to_owned();
    let total = profile_number(profile_field(user, "aweme_count", "awemeCount"));
    let more = profile_flag(profile_field(data, "has_more", "hasMore"));
    let next = profile_number(profile_field(data, "max_cursor", "maxCursor"))
        .or_else(|| profile_number(profile_field(data, "next_cursor", "nextCursor")))
        .filter(|&next| more == Some(true) && next > 0 && next != cursor && !incomplete);
    // 只有首页能用总作品数判断缺项。后续页的条数不能和整站总数比较。
    let limited = next.is_none()
        && (incomplete
            || more != Some(false)
            || (cursor == 0 && total.is_some_and(|n| n > items.len() as i64)));
    Some(UserPostsPage {
        items,
        nickname,
        limited,
        next_cursor: next.unwrap_or(0),
        has_more: next.is_some(),
    })
}

fn scan_public_lists(
    node: &Value,
    uid: &str,
    cursor: i64,
    depth: u8,
    page: &mut Option<UserPostsPage>,
) -> Result<(), String> {
    if depth == 0 {
        return Ok(());
    }
    if let Some(map) = node.as_object() {
        let user = &node["user"];
        if profile_field(user, "sec_uid", "secUid")
            .as_str()
            .is_some_and(|id| id != uid)
        {
            return Ok(());
        }
        if let Some(msg) = profile_field(node, "status_msg", "statusMsg").as_str() {
            check_profile_notice(msg)?;
        }
        let status = profile_number(profile_field(node, "status_code", "statusCode"));
        if status == Some(429) {
            return Err(ParseBlockReason::RateLimited.error("抖音请求过于频繁，已停止读取主页"));
        }
        if profile_flag(profile_field(node, "need_verify", "needVerify")) == Some(true) {
            return Err(ParseBlockReason::VerificationRequired.error("抖音要求安全验证，已停止读取主页"));
        }
        if status == Some(401)
            || profile_flag(profile_field(node, "need_login", "needLogin")) == Some(true)
            || profile_flag(profile_field(node, "login_required", "loginRequired")) == Some(true)
        {
            return Err(ParseBlockReason::LoginRequired.error("抖音要求登录，无法公开读取该主页"));
        }
        if status == Some(403) || profile_flag(profile_field(user, "is_private", "isPrivate")) == Some(true) {
            return Err(ParseBlockReason::AccessDenied.error("该主页未公开，已停止读取"));
        }

        const LISTS: [&str; 6] = [
            "aweme_list",
            "awemeList",
            "item_list",
            "itemList",
            "post_list",
            "postList",
        ];
        if page.is_none() {
            *page = LISTS.iter().find_map(|key| {
                let rows = node[*key].as_array()?;
                public_post_list(node, rows, uid, cursor)
            });
        }
        for (key, value) in map {
            if LISTS.contains(&key.as_str())
                || matches!(
                    key.as_str(),
                    "recommend" | "recommendations" | "favorites" | "likes"
                )
            {
                continue;
            }
            scan_public_lists(value, uid, cursor, depth - 1, page)?;
        }
    } else if let Some(list) = node.as_array() {
        for value in list {
            scan_public_lists(value, uid, cursor, depth - 1, page)?;
        }
    }
    Ok(())
}

fn embedded_user_posts(html: &str, sec_uid: &str, cursor: i64) -> Result<UserPostsPage, String> {
    // 选中列表后仍检查同页其他数据块，避免遗漏后面的登录或验证提示。
    let mut page = None;
    for payload in page_payloads(html) {
        scan_public_lists(&payload, sec_uid, cursor, 12, &mut page)?;
    }
    page.ok_or_else(|| "该主页没有可读取的公开作品，或页面未提供作品列表和媒体地址".into())
}

/// 保留只解析主页地址的调用方式。
pub async fn resolve_douyin_user(
    pool: &HttpPool,
    share_text: &str,
    cookie: &str,
) -> Result<ResolvedDouyinUser, String> {
    resolve_douyin_user_with_posts(pool, share_text, cookie)
        .await
        .map(|(user, _)| user)
}

/// 直链只识别作者，短链若已返回主页正文则立即复用，不另取首页。
pub async fn resolve_douyin_user_with_posts(
    pool: &HttpPool,
    share_text: &str,
    _cookie: &str,
) -> Result<(ResolvedDouyinUser, Option<UserPostsPage>), String> {
    let raw = extract_first_url(share_text)
        .ok_or_else(|| "未在文本中检测到链接，请粘贴包含抖音链接的分享文案".to_string())?;
    let url = Url::parse(&raw).map_err(|_| "抖音主页链接无效")?;
    public_profile(pool, url, None).await
}

/// 每次调用仅读取指定的一页，不自动请求下一页或补抓单个作品。
pub async fn fetch_public_posts(
    pool: &HttpPool,
    sec_uid: &str,
    max_cursor: i64,
) -> Result<UserPostsPage, String> {
    if !valid_sec_uid(sec_uid) || max_cursor < 0 {
        return Err("无效的抖音作者 ID 或分页游标".into());
    }
    let mut url =
        Url::parse(&format!("https://www.douyin.com/user/{sec_uid}")).map_err(|_| "抖音主页链接无效")?;
    if max_cursor > 0 {
        url.query_pairs_mut()
            .append_pair("max_cursor", &max_cursor.to_string());
    }
    let (_, page) = public_profile(pool, url, Some((sec_uid, max_cursor))).await?;
    page.ok_or_else(|| "该主页没有可读取的公开作品".into())
}

async fn public_profile(
    pool: &HttpPool,
    mut url: Url,
    requested: Option<(&str, i64)>,
) -> Result<(ResolvedDouyinUser, Option<UserPostsPage>), String> {
    let mut visited = HashSet::new();
    for _ in 0..4 {
        url.set_fragment(None);
        if !visited.insert(url.clone()) {
            return Err("抖音主页重复跳转，已停止读取".into());
        }
        let uid = public_user_id(&url)?;
        if let Some((expected, cursor)) = requested {
            if uid.as_deref() != Some(expected) {
                return Err("主页跳转到了其他作者，已停止读取".into());
            }
            if cursor > 0
                && !url
                    .query_pairs()
                    .any(|(k, v)| k == "max_cursor" && v.parse() == Ok(cursor))
            {
                return Err("该主页没有提供对应的公开分页，已停止读取".into());
            }
        } else if let Some(sec_uid) = uid {
            return Ok((
                ResolvedDouyinUser {
                    sec_uid,
                    resolved_url: url.into(),
                },
                None,
            ));
        }

        let mut resp = request_public_profile(pool, &url).await?;
        if resp.status().is_redirection() {
            let next = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|loc| url.join(loc).ok())
                .filter(|next| next != &url)
                .ok_or("抖音主页跳转无效")?;
            url = next;
            continue;
        }
        let html = read_public_html(&mut resp).await?;
        let canonical = extract_canonical_user_url(&html)
            .map(|s| url.join(&s).map_err(|_| "主页中的作者链接无效"))
            .transpose()?;
        let url = canonical.unwrap_or(url);
        let sec_uid = public_user_id(&url)?.ok_or("无法从抖音分享页确认作者，请粘贴公开主页链接")?;
        if requested.is_some_and(|(expected, _)| expected != sec_uid) {
            return Err("页面中的作者信息不一致，已停止读取".into());
        }
        let page = embedded_user_posts(&html, &sec_uid, requested.map_or(0, |(_, cursor)| cursor))?;
        return Ok((
            ResolvedDouyinUser {
                sec_uid,
                resolved_url: url.into(),
            },
            Some(page),
        ));
    }
    Err("抖音主页跳转过多，已停止读取".into())
}

async fn request_public_profile(pool: &HttpPool, url: &Url) -> Result<reqwest::Response, String> {
    // 不沿用共享连接池中的 Cookie，也不在重定向间传递会话。
    let client = pool
        .isolated_fork()
        .no_redirect_client_for(url.as_str())
        .map_err(|_| "无法初始化抖音主页请求")?;
    let resp = client
        .get(url.clone())
        .header("Accept", "text/html,application/xhtml+xml")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|_| "无法读取抖音公开主页，请检查网络连接")?;
    check_http_block(&resp, Platform::Douyin)?;
    Ok(resp)
}

const MAX_PROFILE_BYTES: usize = 8 * 1024 * 1024;

async fn read_public_html(resp: &mut reqwest::Response) -> Result<String, String> {
    if !resp.status().is_success() {
        return Err(format!("无法读取抖音公开主页（HTTP {}）", resp.status().as_u16()));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|_| "抖音主页读取中断")? {
        if chunk.len() > MAX_PROFILE_BYTES - buf.len() {
            return Err("抖音主页数据过大，已停止读取".into());
        }
        buf.extend_from_slice(&chunk);
    }
    let html = String::from_utf8(buf).map_err(|_| "无法识别抖音主页编码")?;
    check_cloudflare_page(&html, Platform::Douyin)?;
    static NOTICE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<(?:title|h1)\b[^>]*>\s*([^<]{1,160})<").unwrap());
    for cap in NOTICE.captures_iter(&html) {
        check_profile_notice(cap[1].trim())?;
    }
    Ok(html)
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
        let html = read_post_html(resp).await?;
        return Ok((final_url, html));
    }
    Ok((cur, String::new()))
}

async fn read_post_html(mut resp: reqwest::Response) -> Result<String, String> {
    check_http_block(&resp, Platform::Douyin)?;
    check_douyin_url(resp.url())?;
    if resp.status().is_redirection() {
        if let Some(next) = resp.headers().get(reqwest::header::LOCATION)
            .and_then(|s| s.to_str().ok()).and_then(|s| resp.url().join(s).ok())
        {
            check_douyin_url(&next)?;
        }
        return Err("作品页未直接提供画质信息".into());
    }
    if !resp.status().is_success() {
        return Err(format!("抖音作品页返回 HTTP {}", resp.status().as_u16()));
    }
    let mut bytes = Vec::new();
    while let Some(part) = resp.chunk().await.map_err(|_| "读取抖音作品页中断")? {
        if part.len() > MAX_PROFILE_BYTES - bytes.len() {
            return Err("抖音作品页过大，已停止读取".into());
        }
        bytes.extend_from_slice(&part);
    }
    let html = String::from_utf8(bytes).map_err(|_| "无法识别抖音作品页编码")?;
    check_cloudflare_page(&html, Platform::Douyin)?;
    static NOTICE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<title[^>]*>\s*([^<]{1,120})<").unwrap()
    });
    if let Some(cap) = NOTICE.captures(&html) {
        let title = cap[1].trim();
        if title.starts_with("安全验证") || title.starts_with("抖音安全验证") {
            return Err(ParseBlockReason::VerificationRequired.error("抖音要求安全验证"));
        }
        if title.starts_with("登录抖音") || title.starts_with("抖音登录") {
            return Err(ParseBlockReason::LoginRequired.error("抖音要求登录"));
        }
    }
    Ok(html)
}

async fn fetch_share_page(
    client: &reqwest::Client,
    kind: &str,
    aweme_id: &str,
    auth_cookie: Option<&str>,
) -> Result<String, String> {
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
    let resp = sreq.send().await.map_err(|_| "读取抖音分享页失败")?;
    read_post_html(resp).await
}

#[cfg(test)]
fn page_video_info(html: &str, aweme_id: &str) -> Option<VideoInfo> {
    // 保留同一作品各数据块的原始字段，所有分档到齐后再选主视频和伴音。
    let payloads: Vec<_> = page_payloads(html).collect();
    video_from_payloads(&payloads, aweme_id)
}

fn video_from_payloads(payloads: &[Value], aweme_id: &str) -> Option<VideoInfo> {
    let mut selected_id = aweme_id.to_owned();
    let mut matching = Vec::new();
    let mut unidentified = None;
    let mut ambiguous = false;
    for data in payloads {
        visit_media_items(data, 0, &mut |item| {
            let Some(id) = item_id(item) else {
                if unidentified.replace(item).is_some() { ambiguous = true; }
                return false;
            };
            if selected_id.is_empty() { selected_id = id; }
            else if selected_id != id {
                ambiguous = true;
                return false;
            }
            matching.push(item);
            false
        });
    }
    if ambiguous && (aweme_id.is_empty() || matching.is_empty()) {
        return None;
    }
    if matching.is_empty() {
        return if aweme_id.is_empty() { None } else { build_video_info(unidentified?, aweme_id).ok() };
    }

    let mut gallery = None;
    for item in &matching {
        if !item["images"].as_array().is_some_and(|a| !a.is_empty()) { continue; }
        if let Ok(info) = build_video_info(item, &selected_id) {
            if !info.is_image { continue; }
            if let Some(current) = &mut gallery {
                merge_enrichment(current, info);
            } else {
                gallery = Some(info);
            }
            if gallery.as_ref().is_some_and(|v| !can_enrich(v)) { break; }
        }
    }
    if gallery.is_some() { return gallery; }
    let videos: Vec<_> = matching.iter().map(|item| &item["video"]).collect();
    build_with_videos(matching[0], &selected_id, &videos).ok()
}

/// 只在单作品缺档时尝试一次同 ID 的公开页面。批量入口不产生补充请求。
async fn complete_single_video(
    pool: &HttpPool,
    mut payloads: Vec<Value>,
    id: &str,
    interactive: bool,
    url: &str,
) -> Result<VideoInfo, String> {
    let original = video_from_payloads(&payloads, id);
    let missing = || "未能从抖音公开页面读到本作品的视频地址，无法列出画质".to_string();
    if !interactive || original.as_ref().is_some_and(|v| v.is_image || v.quality_options.len() > 1) {
        return original.ok_or_else(missing);
    }
    // 不用分享页的登录数据，不跟随跳转，不为猜测分辨率请求视频文件。
    let response = async {
        let client = pool.isolated_fork().no_redirect_client_for(url).ok()?;
        client.get(url)
            .header("Accept", "text/html,application/xhtml+xml")
            .timeout(Duration::from_secs(4))
            .send().await.ok()
    }.await;
    let Some(response) = response else { return original.ok_or_else(missing) };
    let html = match read_post_html(response).await {
        Ok(html) => html,
        Err(e) if crate::parse_block_reason(&e).is_some() => return Err(e),
        Err(_) => return original.ok_or_else(missing),
    };
    let details = checked_post_payloads(&html)?;
    if details.iter().any(|data| visit_media_items(data, 0, &mut |item| item_id(item).as_deref() == Some(id))) {
        payloads.extend(details);
        if let Some(merged) = video_from_payloads(&payloads, id).filter(|v| !v.is_image) {
            return Ok(merged);
        }
    }
    original.ok_or_else(missing)
}

fn checked_post_payloads(html: &str) -> Result<Vec<Value>, String> {
    let data: Vec<_> = page_payloads(html).collect();
    for block in &data { check_post_access(block, 0)?; }
    Ok(data)
}

fn check_post_access(data: &Value, depth: usize) -> Result<(), String> {
    if depth > 12 { return Ok(()); }
    if let Value::Object(map) = data {
        if let Some(msg) = profile_field(data, "status_msg", "statusMsg").as_str() {
            check_profile_notice(msg)?;
        }
        match profile_number(profile_field(data, "status_code", "statusCode")) {
            Some(429) => return Err(ParseBlockReason::RateLimited.error("抖音要求暂停请求")),
            Some(401) => return Err(ParseBlockReason::LoginRequired.error("抖音要求登录")),
            Some(403) => return Err(ParseBlockReason::AccessDenied.error("抖音拒绝访问")),
            _ => {}
        }
        if profile_flag(profile_field(data, "need_verify", "needVerify")) == Some(true) {
            return Err(ParseBlockReason::VerificationRequired.error("抖音要求安全验证"));
        }
        if profile_flag(profile_field(data, "login_required", "loginRequired")) == Some(true)
            || profile_flag(profile_field(data, "need_login", "needLogin")) == Some(true)
        {
            return Err(ParseBlockReason::LoginRequired.error("抖音要求登录"));
        }
        for (key, child) in map {
            if child.is_object() && !matches!(key.as_str(), "author" | "recommend" | "recommendations" | "video" | "music") {
                check_post_access(child, depth + 1)?;
            }
        }
    }
    Ok(())
}

pub async fn parse_douyin_fast(pool: &HttpPool, url: &str, cookie: &str) -> Result<VideoInfo, String> {
    parse_douyin_post(pool, url, cookie, false).await
}

pub(crate) async fn parse_douyin_post(
    pool: &HttpPool, url: &str, cookie: &str, interactive: bool,
) -> Result<VideoInfo, String> {
    let client = pool.client_for(url).map_err(|e| e.to_string())?;
    let ck = clean_cookie(cookie);
    // 手动 Cookie 头会覆盖 reqwest CookieJar 中刚拿到的 ttwid；仅当用户显式携带 ttwid 时才附带，
    // 否则交由会话 CookieStore 自动收集并回传 ttwid，防止 iesdouyin 分享页回传空壳页触发无效重试。
    let auth_cookie = cookie_has_ttwid(&ck).then_some(ck.as_str());

    let (final_url, direct_html) = resolve_douyin_target(pool, url, auth_cookie).await?;
    let Some((kind, aweme_id)) = parse_douyin_ids(&final_url) else {
        let data = checked_post_payloads(&direct_html)?;
        if let Some(info) = video_from_payloads(&data, "") {
            return Ok(info);
        }
        return Err(format!("未能识别抖音作品 ID: {final_url}"));
    };
    if kind == "user" {
        return Err("检测到用户主页链接，请在「批量抓拍」页面解析作者作品".into());
    }
    if aweme_id.len() > 24 || !aweme_id.bytes().all(|b| b.is_ascii_digit()) {
        return Err("抖音作品 ID 无效".into());
    }
    let mut payloads = checked_post_payloads(&direct_html)?;
    if let Some(info) = video_from_payloads(&payloads, &aweme_id) {
        return Ok(info);
    }
    let html = fetch_share_page(&client, kind, &aweme_id, auth_cookie).await?;
    payloads.extend(checked_post_payloads(&html)?);
    let detail = format!("https://www.douyin.com/video/{aweme_id}");
    complete_single_video(pool, payloads, &aweme_id, interactive && kind == "video", &detail).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn single_video_checks_one_public_page_and_keeps_matching_streams() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use vdl_core::proxy::{ProxyManager, ProxyMode};
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/video/42", listener.local_addr().unwrap());
        let data = vec![serde_json::json!({"aweme_id":"42", "video": {
            "width":720, "height":1280, "play_addr":{"url_list":["https://cdn.invalid/low"]}
        }})];
        let original = video_from_payloads(&data, "42").unwrap();
        let same = complete_single_video(&pool, data.clone(), "42", false, &url).await.unwrap();
        assert_eq!(same.quality_options.len(), 1);
        assert!(complete_single_video(&pool, vec![], "42", false, &url).await.is_err());
        let album = vec![serde_json::json!({"aweme_id":"42","images":[{"url_list":["image.jpg"]}]})];
        assert!(complete_single_video(&pool, album, "42", true, &url).await.unwrap().is_image);
        let server = tokio::spawn(async move {
            for (status, body) in [
                ("200 OK", r#"<script id="RENDER_DATA">{"detail":{"awemeId":"42","video":{"bitRateList":[{"width":1080,"height":1920,"bitRate":3000000,"playAddr":[{"src":"//cdn.invalid/top"}]}]}}}</script>"#),
                ("200 OK", r#"<script id="RENDER_DATA">{"detail":{"awemeId":"42","video":{"bitRateList":[{"width":1080,"height":1920,"bitRate":3000000,"playAddr":[{"src":"//cdn.invalid/top"}]}]}}}</script>"#),
                ("200 OK", r#"<script id="RENDER_DATA">{"awemeId":"77","video":{"playAddr":"https://cdn.invalid/wrong"}}</script>"#),
                ("404 Not Found", ""),
                ("429 Too Many Requests", ""),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                assert!(request.starts_with("get /video/42 "));
                assert!(!request.contains("cookie:"));
                let msg = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
                stream.write_all(msg.as_bytes()).await.unwrap();
            }
        });
        let query = |blocks| complete_single_video(&pool, blocks, "42", true, &url);
        let recovered = query(vec![]).await.unwrap();
        assert_eq!(recovered.play_url, "https://cdn.invalid/top");
        let all = query(data.clone()).await.unwrap();
        assert_eq!(all.play_url_candidates, ["https://cdn.invalid/top", "https://cdn.invalid/low"]);
        assert!(!all.extra.contains_key("quality_notice"));
        let mut multiple = data.clone();
        multiple.push(serde_json::json!({"awemeId":"42","video":{"playAddr":"https://cdn.invalid/mid"}}));
        assert_eq!(query(multiple).await.unwrap().quality_options.len(), 2);
        for _ in 0..2 {
            assert_eq!(query(data.clone()).await.unwrap().play_url_candidates, original.play_url_candidates);
        }
        let err = query(data).await.unwrap_err();
        assert_eq!(crate::parse_block_reason(&err), Some(ParseBlockReason::RateLimited));
        server.await.unwrap();
    }

    #[test]
    fn public_render_data_distinguishes_streams_from_their_mirrors() {
        // 与公开页面的 bitRateList 结构一致，测试中只使用本地构造的地址。
        let rates: Vec<_> = (0..15).map(|n| {
            let height = [576, 1080, 720][n % 3];
            serde_json::json!({
                "width": height * 16 / 9, "height":height,
                "bitRate": 1_000_000 + n * 10_000, "dataSize":2_000_000+n,
                "isH265":n%2, "videoFormat":"mp4",
                "playAddr":[{"src":format!("//a.invalid/{n}")}, {"src":format!("//b.invalid/{n}")}]
            })
        }).collect();
        let block = serde_json::json!({"detail":{"awemeId":"91","video":{
            "bitRateList": rates, "playAddr":[{"src":"//a.invalid/1"}]
        }}});
        let info = video_from_payloads(&[block], "91").unwrap();
        assert_eq!(info.quality_options.len(), 15);
        assert_eq!(info.play_url, "https://a.invalid/13");
        assert!(info.quality.starts_with("1920×1080"));
        assert_eq!(info.backups_of(&info.play_url), ["https://b.invalid/13"]);
    }

    #[test]
    fn embedded_restrictions_prevent_optional_request() {
        for (code, reason) in [(401, ParseBlockReason::LoginRequired), (403, ParseBlockReason::AccessDenied), (429, ParseBlockReason::RateLimited)] {
            let html = format!(r#"<script id="RENDER_DATA">{{"detail":{{"statusCode":{code}}}}}</script>"#);
            let error = checked_post_payloads(&html).unwrap_err();
            assert_eq!(crate::parse_block_reason(&error), Some(reason));
        }
        assert!(checked_post_payloads(r#"<script id="RENDER_DATA">{"desc":"要求登录"}</script>"#).is_ok());
    }

    #[test]
    fn page_combines_only_matching_items_without_a_second_request() {
        let initial = serde_json::json!({"item_list": [
            {"aweme_id":"other", "images":[{"url_list":["other.jpg"]}]},
            {"aweme_id":42, "images":[{"url_list":["first.jpg"]}]}
        ]});
        let detail = serde_json::json!({"aweme_detail": {
            "aweme_id":"42", "images":[{"url_list":["alt.jpg"],
                "video":{"play_addr":{"url_list":["motion.mp4"]}}}]
        }});
        let html = format!(r#"<script id="RENDER_DATA" type="application/json">{initial}</script><script>window._ROUTER_DATA = {detail};</script>"#);
        let info = page_video_info(&html, "42").unwrap();
        assert_eq!(info.aweme_id, "42");
        assert_eq!(info.image_urls, ["first.jpg"]);
        assert_eq!(info.image_live_url_groups[0], ["motion.mp4"]);
        assert!(page_video_info(&html, "unrelated").is_none());
        assert!(page_video_info(&html, "").is_none());
    }

    #[test]
    fn same_post_keeps_earlier_rates_and_selects_later_high_fps_with_audio() {
        let first = serde_json::json!({"aweme_detail": {
            "aweme_id":42, "desc":"同一作品", "video":{"bit_rate":[
                {"bit_rate":4_000_000,"FPS":30,"play_addr":{"width":1080,"height":1920,
                    "url_list":["https://v.test/30"]}},
                {"bit_rate":2_000_000,"FPS":30,"play_addr":{"width":1080,"height":1920,
                    "url_list":["https://v.test/slow"]}}
            ]}
        }});
        let later = serde_json::json!({"loaderData":{"video_(id)/page":{"videoInfoRes":{"itemList":[
            {"awemeId":"99","video":{"playAddr":{"width":3840,"height":2160,
                "urlList":["https://v.test/other"]}}},
            {"awemeId":"42","video":{"bitRateList":[
                {"bitRate":"3000000","fps":"59.94","videoExtra":{"format":"dash"},
                    "playAddr":{"width":"1080","height":"1920","dataSize":"7000000",
                        "urlList":["https://v.test/60","https://v.test/mirror"]}}
            ]}}
        ]}}}});
        let audio = serde_json::json!({"awemeDetail":{"awemeId":"42","video":{"bitRateAudio":[
            {"audioMeta":{"bitrate":64000,"urlList":{"mainUrl":"https://a.test/low"}}},
            {"audioMeta":{"bitrate":"128000","urlList":{"mainUrl":"https://a.test/high",
                "backupUrl":"https://a.test/high2","fallbackUrl":"https://a.test/high2"}}},
            {"audioMeta":{"bitrate":256000,"urlList":{}}}
        ]}}});
        let html = format!(r#"<script id="RENDER_DATA">{first}</script>
            <script>window._ROUTER_DATA={later};</script>
            <script>window._ROUTER_DATA = {audio};</script>"#);
        let info = page_video_info(&html, "42").unwrap();
        assert_eq!(info.title, "同一作品");
        assert_eq!(info.play_url_candidates, ["https://v.test/60", "https://v.test/30", "https://v.test/slow"]);
        assert_eq!(info.raw_play_url, info.play_url_candidates[0]);
        assert_eq!(info.play_url, info.raw_play_url);
        assert_eq!(info.quality, "1080×1920 · 3000kbps · 60fps");
        assert_eq!(info.size_of(&info.play_url), 7_000_000);
        assert_eq!(info.backups_of(&info.play_url), ["https://v.test/mirror"]);
        assert_eq!(info.audio_map[&info.play_url], "https://a.test/high");
        assert_eq!(info.audio_backups_of(&info.audio_map[&info.play_url]), ["https://a.test/high2"]);
        assert_eq!(info.audio_map.len(), 1);
        assert!(!info.extra.contains_key("quality_notice"));
        assert!(page_video_info(&html, "").is_none());
        assert!(page_video_info(&html, "777").is_none());
    }

    #[test]
    fn single_stream_notice_distinguishes_missing_table_and_repeated_addresses() {
        let mut item = serde_json::json!({"aweme_id":"1", "video":{
            "play_addr":{"url_list":["https://v.test/default"]}
        }});
        let info = build_video_info(&item, "1").unwrap();
        assert!(info.extra["quality_notice"].contains("未读到分档表"));
        item["video"]["bit_rate"] = serde_json::json!([
            {"play_addr":{"url_list":["https://v.test/default"]}},
            {"play_addr":{"url_list":["https://v.test/default","https://v.test/backup"]}}
        ]);
        let info = build_video_info(&item, "1").unwrap();
        assert_eq!(info.quality_options.len(), 1);
        assert_eq!(info.backups_of(&info.play_url), ["https://v.test/backup"]);
        assert!(info.extra["quality_notice"].contains("2 条记录"));
    }

    #[test]
    fn different_bitrates_with_a_shared_backup_stay_separate() {
        let row = |rate, tag: &str| serde_json::json!({
            "width":1920,"height":1080,"bitRate":rate, "fps":30,
            "playAddr":[{"src":format!("https://v.test/{tag}")},{"src":"https://v.test/shared"}]
        });
        for backwards in [false, true] {
            let mut rows = [row(4_000_000,"high"),row(2_000_000,"low")];
            if backwards { rows.reverse(); }
            let item = serde_json::json!({"awemeId":"42", "video":{
                "bitRateList": rows, "playAddr":{"urlList":["https://v.test/high", "https://v.test/low"]}
            }});
            let info = build_video_info(&item, "42").unwrap();
            assert_eq!(info.play_url_candidates,["https://v.test/high", "https://v.test/low"]);
            assert!(info.quality_options[0].0.contains("4000kbps"));
            assert!(info.quality_options[1].0.contains("2000kbps"));
            assert!(info.backups_of("https://v.test/high").is_empty());
            assert!(info.backups_of("https://v.test/low").is_empty());
            assert!(!info.extra.contains_key("quality_notice"));
        }
    }

    #[test]
    fn named_addresses_and_transitive_mirrors_preserve_real_streams() {
        let item = serde_json::json!({"awemeId":"7", "video":{
            "play_addr_h264":{"url_list":["https://v.test/c", "https://v.test/b"],"data_size":321},
            "play_addr_265":{"url_list":["https://v.test/h265"],"width":1080,"height":1920},
            "playAddr":{"urlList":["https://v.test/c", "https://v.test/d"]},
            "bitRate":[{"bitRate":"2500000", "FPS":30,"playAddr":{"width":720,"height":1280,
                "urlList":["https://v.test/a", "https://v.test/b","https://v.test/a"]}}],
            "bit_rate_list":[{"play_addr":{"url_list":["https://v.test/low"],"height":480}}]
        }});
        let info = build_video_info(&item, "").unwrap();
        assert_eq!(info.play_url_candidates, ["https://v.test/h265", "https://v.test/a", "https://v.test/low"]);
        assert_eq!(info.quality, "1080×1920 · H.265");
        assert_eq!(info.quality_options[1].0, "720×1280 · 2500kbps · 30fps · H.264");
        assert_eq!(info.size_of("https://v.test/a"), 321);
        assert_eq!(info.backups_of("https://v.test/a"), ["https://v.test/b", "https://v.test/c", "https://v.test/d"]);
        assert!(!info.extra.contains_key("quality_notice"));
    }

    #[test]
    fn lone_public_url_is_default_and_invalid_addresses_do_not_create_options() {
        let mut item = serde_json::json!({"awemeId":"7", "video":{
            "playAddr":{"urlList":["", "https://v.test/playwm/id?x=1%2B2", "https://v.test/play/id?x=1%2B2"]},
            "bitRateList":[{"gearName":"4k", "playAddr":{"uri":"video_identifier"}},
                {"playAddr":{"urlList":[null," ","file:///local.mp4","invalid"]}}]
        }});
        let info = build_video_info(&item, "").unwrap();
        assert_eq!(info.play_url, "https://v.test/play/id?x=1%2B2");
        assert_eq!(info.quality, "默认画质");
        assert_eq!(info.quality_options.len(), 1);
        assert!(info.url_backups.is_empty());
        assert!(info.extra["quality_notice"].contains("一个"));
        item["video"]["width"] = 720.into();
        item["video"]["height"] = 1280.into();
        item["video"]["dataSize"] = "987654".into();
        let with_size = build_video_info(&item, "").unwrap();
        assert_eq!(with_size.quality, "720×1280");
        assert_eq!(with_size.size_of(&with_size.play_url), 987654);
        assert!(with_size.extra.contains_key("quality_notice"));
        item["video"]["playAddr"] = Value::Null;
        assert!(build_video_info(&item, "").is_err());
    }

    #[test]
    fn explicit_page_data_is_bounded_and_gallery_keeps_live_images() {
        let gallery = serde_json::json!({"itemId":"8","images":[{"urlList":["still.jpg"],
            "video":{"playAddr":{"urlList":["motion.mp4"]}}}],
            "video":{"playAddrH264":{"urlList":["https://v.test/preview"]}}});
        let other = serde_json::json!({"awemeId":"9","video":{"playAddr265":"https://v.test/other"}});
        let html = format!(r#"<script id="__NEXT_DATA__">{gallery}</script>
            <script>window.__INITIAL_STATE__ = {other};</script>"#);
        let info = page_video_info(&html, "8").unwrap();
        assert!(info.is_image && info.quality_options.is_empty());
        assert_eq!(info.image_urls, ["still.jpg"]);
        assert_eq!(info.image_live_url_groups[0], ["motion.mp4"]);
        assert!(!info.extra.contains_key("quality_notice"));
        assert_eq!(page_video_info(&html, "9").unwrap().play_url, "https://v.test/other");
        assert!(page_video_info(&format!("<script>{other}</script>"), "9").is_none());
        let mut oversized = html.clone();
        oversized.push_str(&" ".repeat(MAX_PROFILE_BYTES + 1 - html.len()));
        assert!(page_video_info(&oversized, "8").is_none());
    }

    #[test]
    fn author_list_deduplicates_and_keeps_only_confirmed_public_posts() {
        let entry = serde_json::json!({"aweme_id":"1", "author":{"sec_uid":"user1", "nickname":"作者"},
            "video":{"bit_rate":[{"play_addr":{"url_list":["https://example.test/clip.mp4"]}}]}});
        let mut data = serde_json::json!({"aweme_list":[entry, entry], "has_more":0});
        let parse = |value: &Value| {
            let html = format!("<script>window._ROUTER_DATA={{\"loaderData\":{value}}};</script>");
            embedded_user_posts(&html, "user1", 0)
        };
        let page = parse(&data).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.nickname, "作者");
        assert_eq!(page.items[0].play_url, "https://example.test/clip.mp4");
        assert!(!page.has_more && !page.limited);
        data["user"]["aweme_count"] = 8.into();
        assert!(parse(&data).unwrap().limited);
        data["user"]["aweme_count"] = 1.into();
        data["aweme_list"][0]["author"]["sec_uid"] = "other".into();
        data["aweme_list"][0]["aweme_id"] = "99".into();
        let partial = parse(&data).unwrap();
        assert!(partial.limited && !partial.has_more);
        assert_eq!(partial.items.len(), 1);
        assert_eq!(partial.items[0].aweme_id, "1");
        data["user"]["sec_uid"] = "other".into();
        assert!(parse(&data).is_err());
        data["user"]["sec_uid"] = "user1".into();
        data["aweme_list"][1]["is_private"] = true.into();
        assert!(parse(&data).is_err());
        data["aweme_list"][1]["is_private"] = false.into();
        data["aweme_list"][1]["author"] = Value::Null;
        assert!(parse(&data).is_err());
        data["aweme_list"] = serde_json::json!([]);
        assert!(parse(&data).unwrap_err().contains("没有可读取的公开作品"));
    }

    #[test]
    fn author_pagination_requires_an_explicit_new_cursor() {
        let mut data = serde_json::json!({
            "itemList":[{"aweme_id":42, "author":{"secUid":"alice"}, "desc":"请先登录",
                "images":[{"url_list":["https://example.test/a%20b.jpg"]}]}],
            "hasMore":true, "user":{"awemeCount":3, "nickname":"小明"}
        });
        let parse = |value: &Value, cursor| {
            let html = format!("<script type='application/json' id='RENDER_DATA'>{value}</script>");
            embedded_user_posts(&html, "alice", cursor).unwrap()
        };
        let no_cursor = parse(&data, 0);
        assert!(no_cursor.limited && !no_cursor.has_more);
        assert_eq!(no_cursor.items[0].image_urls, ["https://example.test/a%20b.jpg"]);
        assert_eq!(no_cursor.items[0].sec_uid, "alice");
        data["maxCursor"] = "123".into();
        let page = parse(&data, 0);
        assert!(page.has_more && !page.limited);
        assert_eq!(page.next_cursor, 123);
        assert_eq!(page.nickname, "小明");
        for invalid in ["123", "0", "-5", "abc", "9223372036854775808"] {
            data["maxCursor"] = invalid.into();
            let page = parse(&data, 123);
            assert!(!page.has_more && page.limited);
            assert_eq!(page.next_cursor, 0);
        }
        data["hasMore"] = false.into();
        let last = parse(&data, 123);
        assert!(!last.has_more && !last.limited);
    }

    #[test]
    fn author_restrictions_take_priority_over_preview_data() {
        let preview = serde_json::json!({"aweme_list":[{
            "aweme_id":1, "author":{"sec_uid":"alice"},
            "images":[{"url_list":["https://example.test/image.jpg"]}]
        }]});
        for (status, reason) in [
            (
                serde_json::json!({"need_login":true}),
                ParseBlockReason::LoginRequired,
            ),
            (
                serde_json::json!({"status_msg":"请求过于频繁"}),
                ParseBlockReason::RateLimited,
            ),
            (
                serde_json::json!({"status_msg":"请完成安全验证"}),
                ParseBlockReason::VerificationRequired,
            ),
            (
                serde_json::json!({"user":{"is_private":true}}),
                ParseBlockReason::AccessDenied,
            ),
            (
                serde_json::json!({"status_code":"403"}),
                ParseBlockReason::AccessDenied,
            ),
        ] {
            let html = format!(
                r#"<script id="RENDER_DATA">{preview}</script>
                <script>window._ROUTER_DATA = {status};</script>"#
            );
            let error = embedded_user_posts(&html, "alice", 0).unwrap_err();
            assert_eq!(crate::parse_block_reason(&error), Some(reason));
        }
    }

    #[tokio::test]
    async fn author_invalid_requests_fail_before_sending() {
        use vdl_core::proxy::{ProxyManager, ProxyMode};
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        for (uid, cursor) in [("", 0), ("../bob", 0), ("alice?x=y", 0), ("alice", -1)] {
            assert!(fetch_public_posts(&pool, uid, cursor).await.is_err());
        }
        for bad in [
            "https://www.douyin.com/user/alice?sec_uid=bob",
            "https://www.douyin.com/user/alice/other",
            "https://www.douyin.com/user/alice?modal_id=42",
            "https://www.douyin.com.example.test/user/alice",
            "https://example.test/?next=https://www.douyin.com/user/alice",
        ] {
            assert!(resolve_douyin_user_with_posts(&pool, bad, "").await.is_err());
        }
        let direct = "https://www.iesdouyin.com/share/user/123?sec_uid=alice";
        let (user, page) = resolve_douyin_user_with_posts(&pool, direct, "").await.unwrap();
        assert_eq!(user.sec_uid, "alice");
        assert!(page.is_none());
    }

    #[tokio::test]
    async fn public_profile_http_is_anonymous_bounded_and_stops_on_restrictions() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use vdl_core::proxy::{ProxyManager, ProxyMode};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/user/alice", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            for (status, body) in [
                ("200 OK", String::new()),
                ("200 OK", "<title>请先登录</title>".to_owned()),
                ("200 OK", "x".repeat(MAX_PROFILE_BYTES + 1)),
                ("429 Too Many Requests", String::new()),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0; 2048];
                let n = socket.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                assert!(!request.contains("\r\ncookie:"));
                let headers = format!(
                    "HTTP/1.1 {status}\r\nSet-Cookie: sample=1; Path=/\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                socket.write_all(headers.as_bytes()).await.unwrap();
                socket.write_all(body.as_bytes()).await.unwrap();
            }
        });
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        // 让共享客户端先收到本地测试 Cookie，后续主页请求不得回传。
        let shared = pool.no_redirect_client_for(url.as_str()).unwrap();
        shared.get(url.clone()).send().await.unwrap();
        let mut resp = request_public_profile(&pool, &url).await.unwrap();
        let err = read_public_html(&mut resp).await.unwrap_err();
        assert_eq!(
            crate::parse_block_reason(&err),
            Some(ParseBlockReason::LoginRequired)
        );
        let mut resp = request_public_profile(&pool, &url).await.unwrap();
        assert!(read_public_html(&mut resp)
            .await
            .unwrap_err()
            .contains("数据过大"));
        let err = request_public_profile(&pool, &url).await.unwrap_err();
        assert_eq!(
            crate::parse_block_reason(&err),
            Some(ParseBlockReason::RateLimited)
        );
        server.await.unwrap();
    }

    #[test]
    fn author_encoded_page_and_reversed_canonical_attributes() {
        let data = serde_json::json!({"item_list":[{
            "aweme_id":"1", "author":{"sec_uid":"alice"},
            "images":[{"url_list":["https://example.test/photo.jpg"]}]
        }]});
        let encoded: String = url::form_urlencoded::byte_serialize(data.to_string().as_bytes()).collect();
        let direct = "https://www.douyin.com/user/alice";
        let html =
            format!(r#"<link href="{direct}" rel="canonical"><script id="RENDER_DATA">{encoded}</script>"#);
        assert_eq!(extract_canonical_user_url(&html).as_deref(), Some(direct));
        let page = embedded_user_posts(&html, "alice", 0).unwrap();
        assert_eq!(page.items.len(), 1);
        assert!(page.limited && !page.has_more);
        assert!(embedded_user_posts(&html, "bob", 0).is_err());
    }

    #[tokio::test]
    async fn shortlink_with_one_embedded_post_only_reads_once() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use vdl_core::proxy::{ProxyManager, ProxyMode};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/short", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 2048];
            socket.read(&mut buf).await.unwrap();
            let html = r#"<script>window._ROUTER_DATA={"aweme_detail":{"aweme_id":"123","images":[{"url_list":["only.jpg"]}]}};</script>"#;
            let reply = format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{html}", html.len());
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        let info = parse_douyin_fast(&pool, &url, "").await.unwrap();
        assert_eq!(info.aweme_id, "123");
        assert_eq!(info.image_urls, ["only.jpg"]);
        server.await.unwrap();
    }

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
    fn render_data_src_arrays_use_parent_metadata_and_only_real_addresses() {
        let data = serde_json::json!({"app":{"videoDetail":{"awemeId":"77001","video":{
            "playAddr":[{"src":"//v.test/a?x=1%2B2&y=3"}],
            "playAddrH265":[{"src":"//v.test/h265"}, {"src":"//v.test/h265-backup"}],
            "playAddrH264":[{"src":"//v.test/low"}],
            "bitRateList":[
                {"width":720,"height":1280,"dataSize":1234,"bitRate":1000000,
                    "videoFormat":"mp4","isH265":0,"playAddr":[{"src":"//v.test/a?x=1%2B2&y=3"},
                        {"src":"//mirror.test/a"}],"playApi":"https://v.test/api"},
                {"width":1080,"height":1920,"dataSize":4321,"bitRate":2000000,
                    "videoFormat":"mp4","isH265":true,"playAddr":[{"src":"//v.test/h265"}]},
                {"width":540,"height":960,"videoFormat":"h264","playAddr":[{"src":"//v.test/low"}]},
                {"width":2160,"height":3840,"playApi":"https://v.test/no-media"}
            ]
        }}}});
        let html = format!(r#"<script id="RENDER_DATA">{data}</script>"#);
        let info = page_video_info(&html, "77001").unwrap();
        assert_eq!(info.play_url_candidates, ["https://v.test/h265", "https://v.test/a?x=1%2B2&y=3", "https://v.test/low"]);
        assert_eq!(info.quality, "1080×1920 · 2000kbps · H.265");
        assert_eq!(info.size_of(&info.play_url), 4321);
        assert_eq!(info.quality_options[1].0, "720×1280 · 1000kbps · H.264");
        assert_eq!(info.size_of(&info.quality_options[1].1), 1234);
        assert_eq!(info.backups_of(&info.play_url), ["https://v.test/h265-backup"]);
        assert_eq!(info.backups_of(&info.quality_options[1].1), ["https://mirror.test/a"]);
        assert!(!info.extra.contains_key("quality_notice"));
    }

    #[test]
    fn detail_can_improve_a_single_quality_and_skips_native_multi_quality() {
        let html = r#"<script id="RENDER_DATA">{"aweme_id":"1234","video":{
            "play_addr":{"height":1080,"FPS":30,"url_list":["https://example.test/30.mp4"]}}}</script>"#;
        let native = page_video_info(html, "1234").unwrap();
        assert!(can_enrich(&native));
        let detail = r#"<script>window._ROUTER_DATA={"awemeId":"1234","video":{
            "playAddr":{"width":1920,"height":1080,"fps":60,"urlList":["https://example.test/60.mp4"]}}};</script>"#;
        let merged = page_video_info(&format!("{html}{detail}"), "1234").unwrap();
        assert_eq!(merged.quality_options[0].0, "1920×1080 · 60fps");
        assert_eq!(merged.quality_options[1], native.quality_options[0]);
        assert!(!can_enrich(&merged));
    }

    #[test]
    fn cookie_has_ttwid_detects_non_empty_ttwid_only() {
        assert!(!cookie_has_ttwid(""));
        assert!(!cookie_has_ttwid("sessionid=abc123; msToken=xyz"));
        assert!(!cookie_has_ttwid("sessionid=abc123; ttwid=; other=1"));
        assert!(cookie_has_ttwid("sessionid=abc123; ttwid=1%7Cabc; other=1"));
        assert!(cookie_has_ttwid("TTWID=val"));
    }

    #[test]
    fn id_priority_and_query_decoding() {
        for (url, expected) in [
            ("https://www.douyin.com/user/MS4abc?modal_id=1", Some(("user", "MS4abc"))),
            ("https://www.douyin.com/user/a-b?sec_uid=u&modal_id=1", Some(("user", "a-b"))),
            ("https://www.douyin.com/video/2?modal%5Fid=1%32", Some(("video", "12"))),
            ("https://www.douyin.com/user/test?modal_id=&modal_id=2", Some(("user", "test"))),
            ("/video/1/share/video/2/share/note/3", Some(("note", "3"))),
            ("/user/foo/note/３２", Some(("note", "３２"))),
            ("/user//user/first/user/other", Some(("user", "first"))),
            ("/video/video/123a/video/4", Some(("video", "123"))),
            ("/note/invalid/video/12３文", Some(("video", "12３"))),
            ("/videos/12/note/abc", None),
            ("/user/test_1", Some(("user", "test_1"))),
            ("https://www.douyin.com/?sec_uid=%20&sec_uid=a%2Bb", Some(("user", "a+b"))),
            ("https://v.douyin.com/abc/", None),
            ("/video/?modal_id=42", None),
        ] {
            assert_eq!(parse_douyin_ids(url), expected.map(|(k, v)| (k, v.to_owned())), "{url}");
        }
    }

    #[test]
    fn parse_douyin_ids_extracts_sec_uid_query_fallback() {
        assert_eq!(
            parse_douyin_ids("https://www.iesdouyin.com/share/user/?sec_uid=MS4wLjABAAAA_test_uid"),
            Some(("user", "MS4wLjABAAAA_test_uid".into()))
        );
        assert_eq!(
            parse_douyin_ids("https://www.douyin.com/video/7400000000000000001?sec_uid=MS4ignored"),
            Some(("video", "7400000000000000001".into()))
        );
    }

    #[tokio::test]
    async fn resolve_douyin_user_handles_direct_errors_and_blocks() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use vdl_core::proxy::{ProxyManager, ProxyMode};

        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));

        // 1) 直链零网络解析
        let direct = resolve_douyin_user(
            &pool,
            "主页分享 https://www.douyin.com/user/MS4wLjABAAAA_direct_123 看看",
            "",
        )
        .await
        .unwrap();
        assert_eq!(direct.sec_uid, "MS4wLjABAAAA_direct_123");

        // 2) 非用户主页视频直链拒绝
        let video_err = resolve_douyin_user(&pool, "https://www.douyin.com/video/7400000000000000001", "")
            .await
            .unwrap_err();
        assert!(video_err.contains("不是用户主页链接"));

        // 3) 非抖音域拒绝
        let host_err = resolve_douyin_user(&pool, "https://example.com/user/MS4wLjABAAAA123", "")
            .await
            .unwrap_err();
        assert!(host_err.contains("暂不支持该链接"));

        // 4) 短链 302 跳转（本地模拟 Host 校验边界，直接测试 resolve_douyin_target）
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for idx in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                if idx == 0 {
                    let _ = sock.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: https://www.douyin.com/user/MS4wLjABAAAA_hop1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    ).await;
                } else {
                    let _ = sock.write_all(
                        b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    ).await;
                }
            }
        });
        let (final_url, _) = resolve_douyin_target(&pool, &format!("http://127.0.0.1:{port}/short"), None)
            .await
            .unwrap();
        assert_eq!(
            parse_douyin_ids(&final_url),
            Some(("user", "MS4wLjABAAAA_hop1".into()))
        );
        let rate_err = resolve_douyin_target(&pool, &format!("http://127.0.0.1:{port}/short2"), None)
            .await
            .unwrap_err();
        assert_eq!(crate::parse_block_reason(&rate_err), Some(ParseBlockReason::RateLimited));
    }
}
