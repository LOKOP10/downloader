//! X (Twitter) 单作品解析（Syndication / Guest Token + 多 GraphQL queryId 轮询 + 兜底）。
use regex::Regex;
use serde_json::Value;
use std::time::Duration;
use vdl_core::domain::DEFAULT_USER_AGENT;
use vdl_core::http_pool::HttpPool;
use vdl_core::models::{clean_cookie, VideoInfo};

const TW_BEARER: &str = "AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs=1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA";
const TW_GQL_QUERY_IDS: &[&str] = &[
    "Xl0tsHf4AzflMRjbw9e70A",
    "2ICDjqPd81tulZcYrtpTuQ",
    "nBS-WpgA6ZG0CyNHD517JQ",
    "xOhkmRac04YFZmOzU9PJHg",
];

pub fn extract_tweet_id(url: &str) -> Option<String> {
    let re = Regex::new(r"(?i)/(?:status|statuses)/(\d+)").unwrap();
    re.captures(url).map(|c| c[1].to_string())
}

fn syndication_token(id: &str) -> String {
    let num: f64 = id.parse().unwrap_or(0.0);
    let val = (num / 1e15) * std::f64::consts::PI;
    // base-36 近似与固定字符清洗
    let s = format!("{val:.12}");
    s.replace('.', "").trim_start_matches('0').to_string()
}

async fn fetch_guest_token(pool: &HttpPool) -> Option<String> {
    let url = "https://api.x.com/1.1/guest/activate.json";
    let client = pool.client_for(url).ok()?;
    let resp = client
        .post(url)
        .header("User-Agent", DEFAULT_USER_AGENT)
        .header("Authorization", format!("Bearer {TW_BEARER}"))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    let v: Value = resp.json().await.ok()?;
    v["guest_token"].as_str().map(str::to_string)
}

pub fn parse_tweet_media_json(tweet_id: &str, data: &Value) -> Option<VideoInfo> {
    let title = data["text"]
        .as_str()
        .or_else(|| data["full_text"].as_str())
        .unwrap_or(tweet_id)
        .to_string();
    let author = data["user"]["name"]
        .as_str()
        .or_else(|| data["core"]["user_results"]["result"]["legacy"]["name"].as_str())
        .unwrap_or("")
        .to_string();

    let media_arr = data["mediaDetails"]
        .as_array()
        .or_else(|| data["extended_entities"]["media"].as_array())?;

    let mut quality_options: Vec<(String, String)> = Vec::new();
    let mut image_urls: Vec<String> = Vec::new();
    let mut cover_url = String::new();

    for m in media_arr {
        let mtype = m["type"].as_str().unwrap_or("");
        if cover_url.is_empty() {
            if let Some(cu) = m["media_url_https"].as_str() {
                cover_url = cu.to_string();
            }
        }
        if mtype == "video" || mtype == "animated_gif" {
            if let Some(variants) = m["video_info"]["variants"].as_array() {
                let mut mp4s: Vec<(u64, String)> = variants
                    .iter()
                    .filter(|v| v["content_type"].as_str() == Some("video/mp4"))
                    .filter_map(|v| {
                        let u = v["url"].as_str()?.to_string();
                        let br = v["bitrate"].as_u64().unwrap_or(0);
                        Some((br, u))
                    })
                    .collect();
                mp4s.sort_by_key(|x| std::cmp::Reverse(x.0));
                for (br, u) in mp4s {
                    let lbl = if br > 0 {
                        format!("{}kbps MP4", br / 1000)
                    } else {
                        "MP4".into()
                    };
                    quality_options.push((lbl, u));
                }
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
        cover_url,
        play_url,
        play_url_candidates: quality_options.iter().map(|(_, u)| u.clone()).collect(),
        quality,
        quality_options,
        image_urls,
        is_image,
        source: "x".into(),
        ..Default::default()
    })
}

pub async fn parse_x_fast(pool: &HttpPool, url: &str, cookie: &str) -> Result<VideoInfo, String> {
    let tid = extract_tweet_id(url).ok_or_else(|| "未能识别 X (Twitter) 推文 ID".to_string())?;

    // 1) Syndication 免登录快路径
    let syn_url = format!(
        "https://cdn.syndication.twimg.com/tweet-result?id={tid}&token={}",
        syndication_token(&tid)
    );
    if let Ok(client) = pool.client_for(&syn_url) {
        if let Ok(resp) = client
            .get(&syn_url)
            .header("User-Agent", DEFAULT_USER_AGENT)
            .header("Referer", "https://platform.twitter.com/")
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(info) = parse_tweet_media_json(&tid, &val) {
                        return Ok(info);
                    }
                }
            }
        }
    }

    // 2) GraphQL Guest / Cookie 查询
    let ck = clean_cookie(cookie);
    let guest = if ck.is_empty() {
        fetch_guest_token(pool).await
    } else {
        None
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
        "view_counts_everywhere_api_enabled": true,
        "longform_notetweets_consumption_enabled": true,
        "responsive_web_graphql_exclude_directive_enabled": true,
        "responsive_web_graphql_timeline_navigation_enabled": true
    });

    for qid in TW_GQL_QUERY_IDS {
        let base_ep = format!("https://api.x.com/graphql/{qid}/TweetResultByRestId");
        let ep = url::Url::parse_with_params(
            &base_ep,
            [
                ("variables", vars.to_string()),
                ("features", features.to_string()),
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
        if !ck.is_empty() {
            req = req.header("Cookie", &ck);
        }
        if !csrf.is_empty() {
            req = req.header("x-csrf-token", &csrf);
        }
        if let Some(gt) = &guest {
            req = req.header("x-guest-token", gt);
        }
        if let Ok(resp) = req.send().await {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>().await {
                    let result = &v["data"]["tweetResult"]["result"];
                    let legacy = result.get("legacy").unwrap_or(result);
                    if let Some(mut info) = parse_tweet_media_json(&tid, legacy) {
                        if info.author.is_empty() {
                            info.author = result["core"]["user_results"]["result"]["legacy"]["name"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                        }
                        return Ok(info);
                    }
                }
            }
        }
    }

    Err("X 纯 HTTP 快路径未能提取媒体（可能需要登录 Cookie 或刷新 queryId）".into())
}
