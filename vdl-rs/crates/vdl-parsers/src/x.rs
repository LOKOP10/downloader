//! X (Twitter) 单作品解析（Syndication / Guest Token + 多 GraphQL queryId 轮询 + 兜底）。
use crate::{check_http_block, read_json_limited, ParseBlockReason, MAX_RESPONSE_BYTES};
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, OnceLock, RwLock};
use std::time::Duration;
use vdl_core::domain::{host_is, Platform, DEFAULT_USER_AGENT};
use vdl_core::http_pool::HttpPool;
use vdl_core::models::{clean_cookie, VideoInfo};

const TW_BEARER: &str = "AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs=1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA";
const TW_GQL_QUERY_IDS: &[&str] = &[
    "Xl0tsHf4AzflMRjbw9e70A",
    "2ICDjqPd81tulZcYrtpTuQ",
    "nBS-WpgA6ZG0CyNHD517JQ",
    "xOhkmRac04YFZmOzU9PJHg",
];

static TW_GQL_ID_CACHE: OnceLock<RwLock<Option<String>>> = OnceLock::new();

fn gql_query_candidates() -> Vec<String> {
    let mut list = Vec::with_capacity(TW_GQL_QUERY_IDS.len() + 1);
    if let Some(cached) = TW_GQL_ID_CACHE
        .get_or_init(|| RwLock::new(None))
        .read()
        .ok()
        .and_then(|g| g.clone())
    {
        if !cached.is_empty() {
            list.push(cached);
        }
    }
    for &qid in TW_GQL_QUERY_IDS {
        if !list.iter().any(|x| x == qid) {
            list.push(qid.to_string());
        }
    }
    list
}

fn cache_working_gql_id(qid: &str) {
    if !qid.is_empty() {
        if let Ok(mut guard) = TW_GQL_ID_CACHE.get_or_init(|| RwLock::new(None)).write() {
            *guard = Some(qid.to_string());
        }
    }
}

pub fn extract_tweet_id(url: &str) -> Option<String> {
    // 常见链接只需按路径段扫描。非 ASCII 文本保留 Unicode 大小写和数字匹配。
    if url.is_ascii() {
        let mut expect_id = false;
        for part in url.split('/').skip(1) {
            if expect_id {
                let end = part.bytes().take_while(u8::is_ascii_digit).count();
                if end > 0 {
                    return Some(part[..end].to_owned());
                }
            }
            expect_id = part.eq_ignore_ascii_case("status") || part.eq_ignore_ascii_case("statuses");
        }
        return None;
    }
    static STATUS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)/(?:status|statuses)/(\d+)").unwrap());
    STATUS.captures(url).map(|c| c[1].to_string())
}

fn syndication_token(id: &str) -> String {
    let num: f64 = id.parse().unwrap_or(0.0);
    let val = (num / 1e15) * std::f64::consts::PI;
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let int_part = val.trunc() as u64;
    let mut frac = val - (int_part as f64);

    let mut out = if int_part == 0 {
        String::from("0")
    } else {
        let mut n = int_part;
        let mut rev = String::new();
        while n > 0 {
            rev.push(DIGITS[(n % 36) as usize] as char);
            n /= 36;
        }
        rev.chars().rev().collect()
    };

    if frac > 0.0 {
        for _ in 0..20 {
            frac *= 36.0;
            let d = (frac.floor() as usize).min(35);
            out.push(DIGITS[d] as char);
            frac -= d as f64;
            if frac <= 0.0 {
                break;
            }
        }
    }
    out.retain(|c| c != '0' && c != '.');
    out
}

fn json_u64(v: &Value) -> u64 {
    if let Some(n) = v.as_u64() {
        return n;
    }
    if let Some(n) = v.as_i64() {
        return n.max(0) as u64;
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<u64>().unwrap_or(0);
    }
    0
}

fn clean_x_title(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    static TCO: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\s*https?://t\.co/\w+").unwrap());
    let cleaned = TCO.split(trimmed).next().unwrap_or(trimmed).trim();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned.to_string()
    }
}

fn format_x_quality_label(url: &str, bitrate: u64) -> String {
    static DIMENSIONS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"/(\d{2,5})x(\d{2,5})/").unwrap());
    let dim = DIMENSIONS
        .captures(url)
        .map(|c| format!("{}×{}", &c[1], &c[2]))
        .unwrap_or_default();
    match (dim.is_empty(), bitrate > 0) {
        (false, true) => format!("{dim} · {}kbps MP4", bitrate / 1000),
        (false, false) => format!("{dim} MP4"),
        (true, true) => format!("{}kbps MP4", bitrate / 1000),
        (true, false) => "MP4".into(),
    }
}

fn extract_author_from_node(node: &Value) -> String {
    let candidates = [
        node["user"]["name"].as_str(),
        node["user"]["screen_name"].as_str(),
        node["core"]["user_results"]["result"]["core"]["name"].as_str(),
        node["core"]["user_results"]["result"]["core"]["screen_name"].as_str(),
        node["core"]["user_results"]["result"]["legacy"]["name"].as_str(),
        node["core"]["user_results"]["result"]["legacy"]["screen_name"].as_str(),
    ];
    candidates
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string()
}

fn extract_author_uid_from_node(node: &Value) -> String {
    let candidates = [
        node["user"]["id_str"].as_str(),
        node["core"]["user_results"]["result"]["rest_id"].as_str(),
        node["user_id_str"].as_str(),
    ];
    candidates
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string()
}

async fn fetch_guest_token(pool: &HttpPool) -> Result<Option<String>, String> {
    let url = "https://api.x.com/1.1/guest/activate.json";
    let Ok(client) = pool.client_for(url) else {
        return Ok(None);
    };
    let Ok(resp) = client
        .post(url)
        .header("User-Agent", DEFAULT_USER_AGENT)
        .header("Authorization", format!("Bearer {TW_BEARER}"))
        .timeout(Duration::from_secs(10))
        .send()
        .await
    else {
        return Ok(None);
    };
    Ok(read_x_json(resp).await?
        .and_then(|data| data["guest_token"].as_str().map(str::to_string)))
}

pub fn parse_tweet_media_json(tweet_id: &str, data: &Value) -> Option<VideoInfo> {
    let raw_text = data["full_text"]
        .as_str()
        .or_else(|| data["text"].as_str())
        .unwrap_or(tweet_id);
    let title = clean_x_title(raw_text, tweet_id);
    let author = extract_author_from_node(data);
    let author_uid = extract_author_uid_from_node(data);

    let digg_count = json_u64(&data["favorite_count"]);
    let comment_count = json_u64(&data["reply_count"]).max(json_u64(&data["conversation_count"]));
    let share_count = json_u64(&data["retweet_count"]).saturating_add(json_u64(&data["quote_count"]));

    let mut duration_ms = json_u64(&data["video"]["durationMs"]);
    let mut mp4s: Vec<(u64, String)> = Vec::new();
    let mut clips = Vec::new();
    let mut image_urls: Vec<String> = Vec::new();
    let mut cover_url = String::new();

    if let Some(media_arr) = data["mediaDetails"]
        .as_array()
        .or_else(|| data["extended_entities"]["media"].as_array())
        .or_else(|| data["entities"]["media"].as_array())
    {
        for m in media_arr {
            let mtype = m["type"].as_str().unwrap_or("");
            if cover_url.is_empty() {
                if let Some(cu) = m["media_url_https"].as_str() {
                    cover_url = cu.to_string();
                }
            }
            if mtype == "video" || mtype == "animated_gif" {
                // 同一条推文中不同视频使用各自的时长和变体，保持原帖顺序。
                let mut variants = Vec::new();
                for v in m["video_info"]["variants"].as_array().into_iter().flatten() {
                    if !v["content_type"].as_str().unwrap_or("").starts_with("video/mp4") {
                        continue;
                    }
                    if let Some(u) = v["url"].as_str().filter(|u| !u.is_empty()) {
                        variants.push((json_u64(&v["bitrate"]), u.replace("\\u0026", "&")));
                    }
                }
                if !variants.is_empty() {
                    let ms = json_u64(&m["video_info"]["duration_millis"]);
                    if clips.is_empty() {
                        if ms > 0 { duration_ms = ms; }
                        if let Some(url) = m["media_url_https"].as_str() { cover_url = url.into(); }
                    }
                    clips.push((ms, variants));
                }
            } else if let Some(iu) = m["media_url_https"].as_str() {
                let orig = if iu.contains('?') {
                    iu.to_string()
                } else {
                    format!("{iu}?name=orig")
                };
                image_urls.push(orig);
            }
        }
    }

    // 兼容 Syndication 顶层 `video.variants` / `photos` 字段
    if clips.is_empty() {
        if let Some(variants) = data["video"]["variants"].as_array() {
            for v in variants {
                let ct = v["type"]
                    .as_str()
                    .or_else(|| v["content_type"].as_str())
                    .unwrap_or("");
                if ct.starts_with("video/mp4") {
                    if let Some(u) = v["src"].as_str().or_else(|| v["url"].as_str()) {
                        let br = json_u64(&v["bitrate"]);
                        mp4s.push((br, u.replace("\\u0026", "&")));
                    }
                }
            }
        }
        if cover_url.is_empty() {
            if let Some(poster) = data["video"]["poster"].as_str() {
                cover_url = poster.to_string();
            }
        }
    }
    if image_urls.is_empty() {
        if let Some(photos) = data["photos"].as_array() {
            for p in photos {
                if let Some(pu) = p["url"].as_str() {
                    let orig = if pu.contains('?') {
                        pu.to_string()
                    } else {
                        format!("{pu}?name=orig")
                    };
                    image_urls.push(orig);
                }
            }
        }
        if cover_url.is_empty() {
            if let Some(first) = image_urls.first() {
                cover_url = first.clone();
            }
        }
    }

    if !mp4s.is_empty() {
        clips.push((duration_ms, mp4s));
    }
    let mut seen_urls = HashSet::new();
    let mut quality_options = Vec::new();
    let mut quality_sizes = HashMap::new();
    let mut clip_groups = HashMap::new();
    let mut extra = HashMap::new();
    let multi = clips.len() > 1;
    if multi {
        extra.insert("quality_notice".into(), format!("这条帖子有 {} 段视频，请按视频编号选择画质。", clips.len()));
    }
    for (index, (ms, mut variants)) in clips.into_iter().enumerate() {
        variants.sort_by_key(|x| std::cmp::Reverse(x.0));
        for (br, url) in variants {
            if url.is_empty() || !seen_urls.insert(url.clone()) { continue; }
            let mut label = format_x_quality_label(&url, br);
            if multi {
                clip_groups.insert(url.clone(), index + 1);
                label = format!("视频 {} · {label}", index + 1);
            }
            let ms = if !multi { duration_ms } else { ms };
            if br > 0 && ms > 0 {
                quality_sizes.insert(url.clone(), br.saturating_mul(ms) / 8000);
            }
            quality_options.push((label, url));
        }
    }

    if quality_options.is_empty() && image_urls.is_empty() {
        return None;
    }

    let is_image = quality_options.is_empty();
    let play_url = quality_options
        .first()
        .map(|x| x.1.clone())
        .unwrap_or_default();
    let quality = quality_options
        .first()
        .map(|x| x.0.clone())
        .unwrap_or_default();

    Some(VideoInfo {
        aweme_id: tweet_id.to_string(),
        title,
        author,
        author_uid,
        cover_url,
        play_url,
        play_url_candidates: quality_options.iter().map(|(_, u)| u.clone()).collect(),
        quality,
        quality_options,
        quality_sizes,
        clip_groups,
        extra,
        image_urls,
        is_image,
        duration: duration_ms,
        digg_count,
        comment_count,
        share_count,
        source: "x".into(),
        ..Default::default()
    })
}

pub fn parse_tweet_graphql_result(tweet_id: &str, raw_result: &Value) -> Option<VideoInfo> {
    let result = if raw_result["__typename"].as_str() == Some("TweetWithVisibilityResults") {
        raw_result.get("tweet").unwrap_or(raw_result)
    } else {
        raw_result
    };
    let legacy = result.get("legacy").unwrap_or(result);
    let mut info = parse_tweet_media_json(tweet_id, legacy)?;
    if info.author.is_empty() {
        info.author = extract_author_from_node(result);
    }
    if info.author_uid.is_empty() {
        info.author_uid = extract_author_uid_from_node(result);
    }
    Some(info)
}

fn check_x_api_errors(data: &Value) -> Result<(), String> {
    if data["errors"].as_array().is_some_and(|errors| {
        errors.iter().any(|error| error["code"].as_i64() == Some(88))
    }) {
        return Err(ParseBlockReason::RateLimited.error("X 请求过于频繁（接口错误 88）"));
    }
    let result = &data["data"]["tweetResult"]["result"];
    if result["__typename"].as_str() == Some("TweetUnavailable")
        && result["reason"].as_str().is_some_and(|reason| reason.contains("Nsfw"))
    {
        return Err(ParseBlockReason::LoginRequired.error("X 要求登录查看受限推文"));
    }
    Ok(())
}

async fn read_x_json(resp: reqwest::Response) -> Result<Option<Value>, String> {
    check_http_block(&resp, Platform::X)?;
    let url = resp.url();
    let host = url.host_str().unwrap_or_default();
    if (host_is(host, "x.com") || host_is(host, "twitter.com"))
        && matches!(url.path().trim_end_matches('/'), "/login" | "/i/flow/login")
    {
        return Err(ParseBlockReason::LoginRequired.error("X 要求登录"));
    }
    let success = resp.status().is_success();
    let Ok(data) = read_json_limited::<Value>(resp, MAX_RESPONSE_BYTES).await else {
        return Ok(None);
    };
    check_x_api_errors(&data)?;
    Ok(success.then_some(data))
}

async fn fetch_x_syndication(pool: &HttpPool, tid: &str) -> Result<Option<VideoInfo>, String> {
    let syn_url = format!(
        "https://cdn.syndication.twimg.com/tweet-result?id={tid}&token={}",
        syndication_token(tid)
    );
    let Ok(client) = pool.client_for(&syn_url) else {
        return Ok(None);
    };
    let Ok(resp) = client
        .get(&syn_url)
        .header("User-Agent", DEFAULT_USER_AGENT)
        .header("Referer", "https://platform.twitter.com/")
        .timeout(Duration::from_secs(10))
        .send()
        .await
    else {
        return Ok(None);
    };
    let Some(data) = read_x_json(resp).await? else {
        return Ok(None);
    };
    if data["__typename"].as_str() == Some("TweetTombstone") {
        return Ok(None);
    }
    Ok(parse_tweet_media_json(tid, &data))
}

async fn fetch_x_graphql(pool: &HttpPool, tid: &str, ck: &str, has_auth: bool) -> Result<Option<VideoInfo>, String> {
    let guest = if has_auth {
        None
    } else {
        fetch_guest_token(pool).await?
    };
    let csrf = ck
        .split(';')
        .find_map(|p| {
            let (k, v) = p.trim().split_once('=')?;
            (k.trim() == "ct0").then(|| v.trim().to_string())
        })
        .unwrap_or_default();

    let vars = serde_json::json!({
        "tweetId": tid,
        "withCommunity": false,
        "includePromotedContent": false,
        "withVoice": false
    });
    let features = serde_json::json!({
        "creator_subscriptions_tweet_preview_api_enabled": true,
        "tweetypie_unmention_optimization_enabled": true,
        "responsive_web_edit_tweet_api_enabled": true,
        "graphql_is_translatable_rweb_tweet_is_translatable_enabled": true,
        "view_counts_everywhere_api_enabled": true,
        "longform_notetweets_consumption_enabled": true,
        "responsive_web_twitter_article_tweet_consumption_enabled": false,
        "tweet_awards_web_tipping_enabled": false,
        "freedom_of_speech_not_reach_fetch_enabled": true,
        "standardized_nudges_misinfo": true,
        "tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled": true,
        "longform_notetweets_rich_text_read_enabled": true,
        "longform_notetweets_inline_media_enabled": true,
        "responsive_web_graphql_exclude_directive_enabled": true,
        "verified_phone_label_enabled": false,
        "responsive_web_media_download_video_enabled": false,
        "responsive_web_graphql_skip_user_profile_image_extensions_enabled": false,
        "responsive_web_graphql_timeline_navigation_enabled": true,
        "responsive_web_enhance_cards_enabled": false
    });
    let field_toggles = serde_json::json!({
        "withArticleRichContentState": false
    });

    for qid in gql_query_candidates() {
        let base_ep = format!("https://api.x.com/graphql/{qid}/TweetResultByRestId");
        let ep = url::Url::parse_with_params(
            &base_ep,
            [
                ("variables", vars.to_string()),
                ("features", features.to_string()),
                ("fieldToggles", field_toggles.to_string()),
            ],
        )
        .map(|u| u.to_string())
        .unwrap_or(base_ep);
        let Ok(client) = pool.client_for(&ep) else {
            continue;
        };
        let mut req = client
            .get(&ep)
            .header("User-Agent", DEFAULT_USER_AGENT)
            .header("Authorization", format!("Bearer {TW_BEARER}"))
            .header("Referer", "https://x.com/")
            .timeout(Duration::from_secs(10));
        if has_auth {
            req = req.header("Cookie", ck);
        }
        if !csrf.is_empty() {
            req = req.header("x-csrf-token", &csrf);
        }
        if let Some(gt) = &guest {
            req = req.header("x-guest-token", gt);
        }
        if let Ok(resp) = req.send().await {
            if let Some(data) = read_x_json(resp).await? {
                let result = &data["data"]["tweetResult"]["result"];
                if let Some(info) = parse_tweet_graphql_result(tid, result) {
                    cache_working_gql_id(&qid);
                    return Ok(Some(info));
                }
            }
        }
    }
    Ok(None)
}

pub async fn fill_real_x_quality_sizes(pool: &HttpPool, info: &mut VideoInfo) -> Result<(), String> {
    let mut seen = HashSet::new();
    let mut probed = false;
    for (_, url) in &info.quality_options {
        if url.is_empty() || !seen.insert(url.as_str()) {
            continue;
        }
        // 按画质顺序逐个请求，收到访问限制后不再启动后续探测。
        if let Some(real_size) = probe_single_url_size(pool, url).await? {
            info.quality_sizes.insert(url.clone(), real_size);
            probed = true;
        }
    }

    // 多视频的总时长只描述第一段，不能用来重写其他段的码率和编号。
    if probed && info.duration > 0 && info.clip_groups.is_empty() {
        let dur_ms = info.duration as u128;
        for (label, url) in &mut info.quality_options {
            if let Some(&sz) = info.quality_sizes.get(url) {
                if sz > 0 {
                    let avg_bps = ((sz as u128).saturating_mul(8000) / dur_ms) as u64;
                    *label = format_x_quality_label(url, avg_bps);
                }
            }
        }
        if !info.play_url.is_empty() {
            if let Some((updated_label, _)) = info.quality_options.iter().find(|(_, u)| u == &info.play_url) {
                info.quality = updated_label.clone();
            }
        }
    }
    Ok(())
}

async fn probe_single_url_size(pool: &HttpPool, url: &str) -> Result<Option<u64>, String> {
    use reqwest::StatusCode;

    let Ok(client) = pool.http1_client_for(url) else {
        return Ok(None);
    };
    let headers = HttpPool::media_headers(url, "");
    let Ok(Ok(head)) = tokio::time::timeout(
        Duration::from_millis(2000),
        client.head(url).headers(headers.clone()).send(),
    ).await else {
        return Ok(None);
    };
    check_http_block(&head, Platform::X)?;
    if head.status().is_success() {
        if let Some(length) = head.headers().get(reqwest::header::CONTENT_LENGTH) {
            let size = length.to_str().ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|&n| n > 0);
            return Ok(size);
        }
    }

    // 仅在正常响应未提供长度或明确不支持 HEAD 时补发一次 Range。
    if !matches!(
        head.status(),
        StatusCode::OK | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
    ) {
        return Ok(None);
    }

    let mut range_headers = headers;
    range_headers.insert(reqwest::header::RANGE, "bytes=0-0".parse().unwrap());
    let Ok(Ok(resp)) = tokio::time::timeout(
        Duration::from_millis(2000),
        client.get(url).headers(range_headers).send(),
    ).await else {
        return Ok(None);
    };
    check_http_block(&resp, Platform::X)?;
    if resp.status() == StatusCode::PARTIAL_CONTENT {
        let total = resp.headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .map(vdl_core::transport::content_range_total)
            .unwrap_or(0);
        return Ok((total > 0).then_some(total));
    }
    Ok(None)
}

pub async fn parse_x_fast(pool: &HttpPool, url: &str, cookie: &str) -> Result<VideoInfo, String> {
    let mut info = parse_x_media(pool, url, cookie).await?;
    fill_real_x_quality_sizes(pool, &mut info).await?;
    Ok(info)
}

pub(super) async fn parse_x_media(pool: &HttpPool, url: &str, cookie: &str) -> Result<VideoInfo, String> {
    let tid = extract_tweet_id(url).ok_or_else(|| "未能识别 X (Twitter) 推文 ID".to_string())?;
    let ck = clean_cookie(cookie);
    let has_auth = ck.split(';').any(|p| {
        p.trim()
            .split_once('=')
            .is_some_and(|(k, v)| k.trim() == "auth_token" && !v.trim().is_empty())
    });

    let parsed = if has_auth {
        match fetch_x_graphql(pool, &tid, &ck, has_auth).await? {
            Some(info) => Some(info),
            None => fetch_x_syndication(pool, &tid).await?,
        }
    } else {
        match fetch_x_syndication(pool, &tid).await? {
            Some(info) => Some(info),
            None => fetch_x_graphql(pool, &tid, &ck, has_auth).await?,
        }
    };
    parsed.ok_or_else(|| "X 纯 HTTP 快路径未能提取媒体（可能需要登录 Cookie 或刷新 queryId）".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tweet_ids_support_status_variants_and_require_digits() {
        assert_eq!(extract_tweet_id("/name/STATUSES/042/photo/1").as_deref(), Some("042"));
        assert_eq!(extract_tweet_id("/status/５６?s=20").as_deref(), Some("５６"));
        assert_eq!(extract_tweet_id("/status/status/34a").as_deref(), Some("34"));
        assert_eq!(extract_tweet_id("/ſtatus/1２").as_deref(), Some("1２"));
        assert_eq!(extract_tweet_id("status/123"), None);
        assert_eq!(extract_tweet_id("/status/foo"), None);
        assert_eq!(extract_tweet_id("/nostatus/12"), None);
    }

    #[test]
    fn graphql_extracts_new_core_author_stats_and_visibility_wrapper() {
        let payload = json!({
            "__typename": "TweetWithVisibilityResults",
            "tweet": {
                "core": {
                    "user_results": {
                        "result": {
                            "rest_id": "384012345",
                            "core": { "name": "洞洞 原创", "screen_name": "dadadongda" },
                            "legacy": null
                        }
                    }
                },
                "legacy": {
                    "full_text": "战地测试视频 https://t.co/2BhBILNF79",
                    "favorite_count": 9358,
                    "reply_count": 10,
                    "retweet_count": 266,
                    "quote_count": 4,
                    "extended_entities": {
                        "media": [{
                            "type": "video",
                            "media_url_https": "https://pbs.twimg.com/thumb.jpg",
                            "video_info": {
                                "duration_millis": 72800,
                                "variants": [
                                    { "content_type": "video/mp4", "bitrate": 2176000, "url": "https://video.twimg.com/vid/avc1/720x1280/a.mp4?tag=14" },
                                    { "content_type": "application/x-mpegURL", "url": "https://video.twimg.com/a.m3u8" }
                                ]
                            }
                        }]
                    }
                }
            }
        });
        let info = parse_tweet_graphql_result("2129876547763077623", &payload).unwrap();
        assert_eq!(info.author, "洞洞 原创");
        assert_eq!(info.author_uid, "384012345");
        assert_eq!(info.title, "战地测试视频");
        assert_eq!(info.digg_count, 9358);
        assert_eq!(info.comment_count, 10);
        assert_eq!(info.share_count, 270);
        assert_eq!(info.duration, 72800);
        assert_eq!(info.quality_options[0].0, "720×1280 · 2176kbps MP4");
        assert!(info.quality_sizes[&info.play_url] > 10_000_000);
    }

    #[test]
    fn separate_videos_do_not_masquerade_as_quality_options() {
        let media = |key: &str,rate,ms| json!({
            "type":"video", "media_url_https":format!("https://img.test/{key}"),
            "video_info":{"duration_millis":ms, "variants":[
                {"bitrate":rate,"content_type":"video/mp4", "url":format!("https://video.test/{key}.mp4")}
            ]}
        });
        let tweet = json!({"mediaDetails":[media("first",1_000_000,1000), media("second",4_000_000,2000)]});
        let info = parse_tweet_media_json("10", &tweet).unwrap();
        assert_eq!(info.play_url, "https://video.test/first.mp4");
        assert_eq!(info.play_url_candidates.len(), 2);
        assert!(info.quality_options[0].0.starts_with("视频 1 · "));
        assert!(info.quality_options[1].0.starts_with("视频 2 · "));
        assert_eq!(info.duration, 1000);
        assert_eq!(info.cover_url, "https://img.test/first");
        assert_eq!(info.size_of(&info.play_url_candidates[1]), 1_000_000);
        assert!(info.extra["quality_notice"].contains("2 段视频"));
    }

    #[test]
    fn syndication_extracts_author_stats_and_top_level_video_photos() {
        let syn_vid = json!({
            "text": "Clip title https://t.co/abc123",
            "user": { "name": "Alice", "screen_name": "alice_x", "id_str": "42" },
            "favorite_count": 120,
            "conversation_count": 15,
            "retweet_count": 9,
            "video": {
                "durationMs": 10000,
                "poster": "https://pbs.twimg.com/p.jpg",
                "variants": [
                    { "type": "video/mp4", "bitrate": 800000, "src": "https://video.twimg.com/vid/480x852/v.mp4" }
                ]
            }
        });
        let info = parse_tweet_media_json("100", &syn_vid).unwrap();
        assert_eq!(info.author, "Alice");
        assert_eq!(info.digg_count, 120);
        assert_eq!(info.comment_count, 15);
        assert_eq!(info.share_count, 9);
        assert_eq!(info.duration, 10000);
        assert_eq!(info.cover_url, "https://pbs.twimg.com/p.jpg");
        assert_eq!(info.quality_sizes[&info.play_url], 1_000_000);

        let tok = syndication_token("2129876547763077623");
        assert!(!tok.is_empty() && tok.chars().all(|c| c.is_ascii_alphanumeric() && c != '0'));
    }

    #[test]
    fn graphql_distinguishes_restrictions_from_a_missing_result() {
        let error = check_x_api_errors(&json!({"errors": [{"code": 88}]})).unwrap_err();
        assert_eq!(crate::parse_block_reason(&error), Some(ParseBlockReason::RateLimited));
        let restricted = json!({"data": {"tweetResult": {"result": {
            "__typename": "TweetUnavailable", "reason": "NsfwLoggedOut"
        }}}});
        let error = check_x_api_errors(&restricted).unwrap_err();
        assert_eq!(crate::parse_block_reason(&error), Some(ParseBlockReason::LoginRequired));
        assert!(check_x_api_errors(&json!({"__typename": "TweetTombstone"})).is_ok());
    }

    #[tokio::test]
    async fn rate_limited_head_does_not_send_a_range_request() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;
        use vdl_core::proxy::{ProxyManager, ProxyMode};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/clip.mp4", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut reader = BufReader::new(&mut socket);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("HEAD "));
            loop {
                line.clear();
                let n = reader.read_line(&mut line).await.unwrap();
                if n == 0 || line == "\r\n" {
                    break;
                }
            }
            socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await.unwrap();
            socket.shutdown().await.unwrap();
            listener
        });
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        let error = probe_single_url_size(&pool, &url).await.unwrap_err();
        assert_eq!(crate::parse_block_reason(&error), Some(ParseBlockReason::RateLimited));
        let listener = server.await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(50), listener.accept()).await.is_err());
    }

    async fn check_size_requests(
        paths: &[&str],
        script: &[(&str, &str)],
    ) -> Result<Vec<Option<u64>>, String> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;
        use vdl_core::proxy::{ProxyManager, ProxyMode};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        let mut info = VideoInfo {
            quality_options: paths.iter()
                .map(|path| (String::new(), format!("http://{addr}/{path}")))
                .collect(),
            ..Default::default()
        };
        let mut count = 0;
        let serve = async {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut lines = BufReader::new(&mut socket).lines();
                let request = lines.next_line().await.unwrap().unwrap();
                let &(expected, reply) = script.get(count)
                    .unwrap_or_else(|| panic!("多余请求 {request}"));
                assert_eq!(request, format!("{expected} HTTP/1.1"));
                let mut range = None;
                while let Some(line) = lines.next_line().await.unwrap() {
                    if line.is_empty() {
                        break;
                    }
                    let line = line.to_ascii_lowercase();
                    if line.starts_with("range:") {
                        assert!(range.replace(line).is_none());
                    }
                }
                assert_eq!(range.as_deref(), expected.starts_with("GET ").then_some("range: bytes=0-0"));
                count += 1;
                // 空应答模拟对端读取请求后直接断开连接。
                if !reply.is_empty() {
                    let response = format!("HTTP/1.1 {reply}\r\nConnection: close\r\n\r\n");
                    socket.write_all(response.as_bytes()).await.unwrap();
                }
            }
        };
        let result = tokio::select! {
            biased;
            _ = serve => unreachable!(),
            result = fill_real_x_quality_sizes(&pool, &mut info) => result,
        };
        assert_eq!(count, script.len());
        result?;
        Ok(info.quality_options.iter()
            .map(|(_, url)| info.quality_sizes.get(url).copied())
            .collect())
    }

    #[tokio::test]
    async fn fill_real_x_quality_sizes_stops_on_blocked_head_or_range() {
        for (reply, reason) in [
            ("429 Too Many Requests", ParseBlockReason::RateLimited),
            ("503 Service Unavailable\r\nRetry-After: 60", ParseBlockReason::RateLimited),
            ("401 Unauthorized", ParseBlockReason::LoginRequired),
            ("403 Forbidden", ParseBlockReason::AccessDenied),
            ("403 Forbidden\r\ncf-mitigated: challenge", ParseBlockReason::VerificationRequired),
        ] {
            let error = check_size_requests(&["a", "b"], &[("HEAD /a", reply)]).await.unwrap_err();
            assert_eq!(crate::parse_block_reason(&error), Some(reason));
            let error = check_size_requests(&["a", "b"], &[
                ("HEAD /a", "405 Method Not Allowed"),
                ("GET /a", reply),
            ]).await.unwrap_err();
            assert_eq!(crate::parse_block_reason(&error), Some(reason));
        }
    }

    #[tokio::test]
    async fn fill_real_x_quality_sizes_skips_range_after_errors() {
        for reply in [
            "200 OK\r\nContent-Length: 0",
            "204 No Content",
            "404 Not Found",
            "500 Internal Server Error",
            "503 Service Unavailable",
            "",
        ] {
            let sizes = check_size_requests(&["a", "b"], &[
                ("HEAD /a", reply),
                ("HEAD /b", "200 OK\r\nContent-Length: 42"),
            ]).await.unwrap();
            assert_eq!(sizes, [None, Some(42)]);
        }
    }

    #[tokio::test]
    async fn fill_real_x_quality_sizes_probes_each_url_once_in_order() {
        let sizes = check_size_requests(&["a", "b", "a", "c"], &[
            ("HEAD /a", "200 OK\r\nContent-Length: 10"),
            ("HEAD /b", "200 OK"),
            ("GET /b", "206 Partial Content\r\nContent-Range: bytes 0-0/20"),
            ("HEAD /c", "501 Not Implemented"),
            ("GET /c", "206 Partial Content\r\nContent-Range: bytes 0-0/30"),
        ]).await.unwrap();
        assert_eq!(sizes, [Some(10), Some(20), Some(10), Some(30)]);
    }

    #[tokio::test]
    async fn fill_real_x_quality_sizes_replaces_bitrate_estimate_with_real_length() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use vdl_core::proxy::{ProxyManager, ProxyMode};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("HEAD /hd.mp4") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8999099\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if req.starts_with("HEAD /sd.mp4") {
                        // 模拟节点不支持 HEAD，验证 Range 0-0 兜底探测
                        let _ = sock
                            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if req.starts_with("GET /sd.mp4") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/4499541\r\nConnection: close\r\n\r\nA")
                            .await;
                    }
                });
            }
        });

        let u_hd = format!("http://127.0.0.1:{port}/hd.mp4");
        let u_sd = format!("http://127.0.0.1:{port}/sd.mp4");
        let mut info = VideoInfo {
            quality_options: vec![
                ("720×1280 · 2176kbps MP4".into(), u_hd.clone()),
                ("480×852 · 950kbps MP4".into(), u_sd.clone()),
            ],
            quality_sizes: HashMap::from([
                (u_hd.clone(), 19_806_223),
                (u_sd.clone(), 8_647_018),
            ]),
            ..Default::default()
        };

        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        fill_real_x_quality_sizes(&pool, &mut info).await.unwrap();
        assert_eq!(info.quality_sizes[&u_hd], 8_999_099);
        assert_eq!(info.quality_sizes[&u_sd], 4_499_541);
    }

    #[tokio::test]
    async fn fill_real_x_quality_sizes_updates_bitrate_labels_when_duration_known() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use vdl_core::proxy::{ProxyManager, ProxyMode};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 112800000\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });

        let u_hd = format!("http://127.0.0.1:{port}/vid/1080x1800/a.mp4");
        let mut info = VideoInfo {
            play_url: u_hd.clone(),
            quality: "1080×1800 · 10368kbps MP4".into(),
            duration: 204_300,
            quality_options: vec![("1080×1800 · 10368kbps MP4".into(), u_hd.clone())],
            quality_sizes: HashMap::from([(u_hd.clone(), 264_772_800)]),
            ..Default::default()
        };

        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        fill_real_x_quality_sizes(&pool, &mut info).await.unwrap();
        assert_eq!(info.quality_sizes[&u_hd], 112_800_000);
        // 112_800_000 * 8000 / 204_300 = 4_417_033 bps -> 4417kbps
        assert_eq!(info.quality_options[0].0, "1080×1800 · 4417kbps MP4");
        assert_eq!(info.quality, "1080×1800 · 4417kbps MP4");
    }

    #[test]
    fn gql_query_cache_prioritizes_last_working_id() {
        cache_working_gql_id("nBS-WpgA6ZG0CyNHD517JQ");
        let candidates = gql_query_candidates();
        assert_eq!(candidates.first().map(String::as_str), Some("nBS-WpgA6ZG0CyNHD517JQ"));
        assert_eq!(candidates.len(), TW_GQL_QUERY_IDS.len());
    }
}
