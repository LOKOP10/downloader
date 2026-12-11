//! Bilibili 单作品解析（原生 Rust WBI MD5 签名 + DASH / durl + upos CDN 优选）。
use crate::{check_http_block, parse_block_reason, ParseBlockReason};
use md5::{Digest, Md5};
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;
use vdl_core::domain::{host_of, Platform, DEFAULT_USER_AGENT};
use vdl_core::http_pool::HttpPool;
use vdl_core::models::{clean_cookie, VideoInfo};

const BILI_API: &str = "https://api.bilibili.com";
const MIXIN_TAB: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25,
    54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

#[derive(Clone)]
struct CachedWbi {
    img_key: String,
    sub_key: String,
    ts: Instant,
}

#[derive(Clone)]
struct CachedBuvid {
    cookie: String,
    ts: Instant,
}

static WBI_CACHE: OnceLock<Arc<RwLock<Option<CachedWbi>>>> = OnceLock::new();
static BUVID_CACHE: OnceLock<Arc<RwLock<Option<CachedBuvid>>>> = OnceLock::new();

fn wbi_cache() -> &'static Arc<RwLock<Option<CachedWbi>>> {
    WBI_CACHE.get_or_init(|| Arc::new(RwLock::new(None)))
}

fn buvid_cache() -> &'static Arc<RwLock<Option<CachedBuvid>>> {
    BUVID_CACHE.get_or_init(|| Arc::new(RwLock::new(None)))
}

/// CDN 排序权重（越小越优）：`upos-*` = 0，普通节点 = 1，PCDN/MCDN = 2。
pub fn bili_cdn_rank(raw_url: &str) -> u8 {
    let host = host_of(raw_url);
    let parsed = Url::parse(raw_url).ok();
    let query = parsed
        .as_ref()
        .and_then(|u| u.query().map(|q| q.to_ascii_lowercase()))
        .unwrap_or_default();
    // 8082 / 4483 这类非标准端口是 PCDN 节点的标志，官方 CDN 一律 443。
    let odd_port = parsed
        .as_ref()
        .and_then(|u| u.port())
        .is_some_and(|p| p != 80 && p != 443);
    if host.contains(".mcdn.")
        || host.starts_with("cn-")
        || host.starts_with("mcdn-")
        || odd_port
        || query.contains("os=bcache")
        || query.contains("os=mcdn")
    {
        2
    } else if host.starts_with("upos-") {
        0
    } else {
        1
    }
}

/// B 站官方 CDN 镜像域名。下载签名只绑定路径与查询参数、不绑定域名，
/// 把 host 换成这些官方镜像即可凭空多出几个可下源；镜像排在最前，失败会回退到原始地址。
const BILI_MIRRORS: [&str; 3] = [
    "upos-sz-mirrorali.bilivideo.com",
    "upos-sz-mirrorhw.bilivideo.com",
    "upos-sz-mirrorcos.bilivideo.com",
];

/// 对 /upgcxcode/ 路径的流地址派生官方镜像候选；其他路径不派生（避免造出无效地址）。
fn bili_mirror_urls(raw_url: &str) -> Vec<String> {
    let Ok(parsed) = Url::parse(raw_url) else {
        return Vec::new();
    };
    if !parsed.path().starts_with("/upgcxcode/") {
        return Vec::new();
    }
    BILI_MIRRORS
        .iter()
        .filter_map(|h| {
            let mut u = parsed.clone();
            u.set_host(Some(h)).ok()?;
            Some(u.to_string())
        })
        .collect()
}

pub fn bili_stream_urls(stream: &Value) -> Vec<String> {
    let mut raw = Vec::new();
    for k in ["baseUrl", "base_url", "url"] {
        if let Some(u) = stream.get(k).and_then(|v| v.as_str()) {
            if !u.is_empty() {
                raw.push(u.to_string());
            }
        }
    }
    for k in ["backupUrl", "backup_url"] {
        if let Some(arr) = stream.get(k).and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(u) = item.as_str() {
                    if !u.is_empty() {
                        raw.push(u.to_string());
                    }
                }
            }
        }
    }
    let mut uniq = Vec::new();
    for u in raw {
        if !uniq.contains(&u) {
            uniq.push(u.clone());
        }
        for m in bili_mirror_urls(&u) {
            if !uniq.contains(&m) {
                uniq.push(m);
            }
        }
    }
    uniq.sort_by_key(|u| bili_cdn_rank(u));
    uniq
}

fn parse_fps_str(raw: &str) -> u32 {
    let s = raw.trim();
    if let Some((num_s, den_s)) = s.split_once('/') {
        let num = num_s.trim().parse::<f64>().unwrap_or(0.0);
        let den = den_s.trim().parse::<f64>().unwrap_or(0.0);
        if den > 0.0 && num > 0.0 {
            return (num / den).round() as u32;
        }
        return 0;
    }
    s.parse::<f64>()
        .ok()
        .filter(|&v| v > 0.0)
        .map(|v| v.round() as u32)
        .unwrap_or(0)
}

fn codec_label(codecs: &str, codecid: u64) -> &'static str {
    let c = codecs.to_ascii_lowercase();
    if c.starts_with("avc") || codecid == 7 {
        "AVC"
    } else if c.starts_with("hev") || c.starts_with("hvc") || codecid == 12 {
        "HEVC"
    } else if c.starts_with("av01") || codecid == 13 {
        "AV1"
    } else {
        ""
    }
}

fn wbi_sign_with_keys(params: &BTreeMap<String, String>, img_key: &str, sub_key: &str, wts: u64) -> BTreeMap<String, String> {
    let raw: Vec<char> = format!("{img_key}{sub_key}").chars().collect();
    let mixin: String = MIXIN_TAB
        .iter()
        .filter_map(|&idx| raw.get(idx).copied())
        .take(32)
        .collect();

    let mut signed = params.clone();
    signed.insert("wts".to_string(), wts.to_string());

    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in &signed {
        let filtered: String = v
            .chars()
            .filter(|c| !matches!(c, '!' | '\'' | '(' | ')' | '*'))
            .collect();
        serializer.append_pair(k, &filtered);
    }
    let query = serializer.finish();
    let mut hasher = Md5::new();
    hasher.update(format!("{query}{mixin}").as_bytes());
    let w_rid = format!("{:x}", hasher.finalize());
    signed.insert("w_rid".to_string(), w_rid);
    signed
}

fn check_bili_response(resp: &reqwest::Response) -> Result<(), String> {
    check_http_block(resp, Platform::Bilibili)?;
    let url = resp.url();
    if url.host_str() == Some("passport.bilibili.com")
        && url.path().trim_end_matches('/') == "/login"
    {
        return Err(ParseBlockReason::LoginRequired.error("B 站要求登录"));
    }
    Ok(())
}

fn check_bili_api_block(path: &str, body: &Value) -> Result<(), String> {
    match body["code"].as_i64() {
        // 游客读取 nav 可能正常报告未登录，它只是可选的 WBI 签名准备。
        Some(-101) if path != "/x/web-interface/nav" => {
            Err(ParseBlockReason::LoginRequired.error("B 站要求登录（接口错误 -101）"))
        }
        Some(code @ (-352 | -412)) => Err(ParseBlockReason::VerificationRequired
            .error(format_args!("B 站安全策略拒绝访问（接口错误 {code}）"))),
        _ => Ok(()),
    }
}

async fn guest_buvid(pool: &HttpPool) -> Result<String, String> {
    if let Some(cached) = buvid_cache().read().unwrap().as_ref() {
        if cached.ts.elapsed() < Duration::from_secs(43200) {
            return Ok(cached.cookie.clone());
        }
    }
    let url = format!("{BILI_API}/x/frontend/finger/spi");
    let Ok(client) = pool.client_for(&url) else {
        return Ok(String::new());
    };
    let Ok(resp) = client
        .get(&url)
        .header("User-Agent", DEFAULT_USER_AGENT)
        .header("Referer", "https://www.bilibili.com/")
        .timeout(Duration::from_secs(8))
        .send()
        .await
    else {
        return Ok(String::new());
    };
    check_bili_response(&resp)?;
    let Ok(payload) = resp.json::<Value>().await else {
        return Ok(String::new());
    };
    check_bili_api_block("/x/frontend/finger/spi", &payload)?;
    if payload.get("code").and_then(|v| v.as_i64()) != Some(0) {
        return Ok(String::new());
    }
    let b3 = payload["data"]["b_3"].as_str().unwrap_or("");
    let b4 = payload["data"]["b_4"].as_str().unwrap_or("");
    if b3.is_empty() {
        return Ok(String::new());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut val = format!("buvid3={b3}; b_nut={now}");
    if !b4.is_empty() {
        val.push_str(&format!("; buvid4={b4}"));
    }
    *buvid_cache().write().unwrap() = Some(CachedBuvid {
        cookie: val.clone(),
        ts: Instant::now(),
    });
    Ok(val)
}

async fn bili_get(
    pool: &HttpPool,
    path: &str,
    mut params: BTreeMap<String, String>,
    cookie: &str,
    signed: bool,
) -> Result<Value, String> {
    if signed {
        if let Some((ik, sk)) = get_wbi_keys(pool, cookie).await? {
            let wts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            params = wbi_sign_with_keys(&params, &ik, &sk, wts);
        }
    }
    bili_get_raw(pool, path, params, cookie).await
}

async fn bili_get_raw(
    pool: &HttpPool,
    path: &str,
    params: BTreeMap<String, String>,
    cookie: &str,
) -> Result<Value, String> {
    let eff_cookie = if cookie.trim().is_empty() {
        guest_buvid(pool).await?
    } else {
        clean_cookie(cookie)
    };
    let full_url = if params.is_empty() {
        format!("{BILI_API}{path}")
    } else {
        Url::parse_with_params(&format!("{BILI_API}{path}"), &params)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| format!("{BILI_API}{path}"))
    };
    let client = pool.client_for(&full_url).map_err(|e| format!("B 站连接失败: {e}"))?;
    let mut req = client
        .get(&full_url)
        .header("User-Agent", DEFAULT_USER_AGENT)
        .header("Referer", "https://www.bilibili.com/")
        .header("Origin", "https://www.bilibili.com")
        .header("Accept", "application/json, text/plain, */*")
        .timeout(Duration::from_secs(15));
    if !eff_cookie.is_empty() {
        req = req.header("Cookie", eff_cookie);
    }
    let resp = req.send().await.map_err(|e| format!("B 站接口请求失败: {e}"))?;
    check_bili_response(&resp)?;
    let body: Value = resp.json().await.map_err(|e| format!("B 站返回非 JSON: {e}"))?;
    check_bili_api_block(path, &body)?;
    let code = body.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
    if code != 0 {
        let msg = body
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("接口返回错误");
        return Err(format!("B 站接口返回 ({code}): {msg}"));
    }
    Ok(body.get("data").cloned().unwrap_or(Value::Null))
}

async fn get_wbi_keys(pool: &HttpPool, cookie: &str) -> Result<Option<(String, String)>, String> {
    if let Some(c) = wbi_cache().read().unwrap().as_ref() {
        if c.ts.elapsed() < Duration::from_secs(3600) {
            return Ok(Some((c.img_key.clone(), c.sub_key.clone())));
        }
    }
    let data = match bili_get_raw(pool, "/x/web-interface/nav", BTreeMap::new(), cookie).await {
        Ok(data) => data,
        Err(error) if parse_block_reason(&error).is_some() => return Err(error),
        Err(_) => return Ok(None),
    };
    let Some(wbi) = data.get("wbi_img") else {
        return Ok(None);
    };
    let extract = |key: &str| -> String {
        wbi.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .rsplit('/')
            .next()
            .unwrap_or("")
            .split('.')
            .next()
            .unwrap_or("")
            .to_string()
    };
    let ik = extract("img_url");
    let sk = extract("sub_url");
    if ik.is_empty() || sk.is_empty() {
        return Ok(None);
    }
    *wbi_cache().write().unwrap() = Some(CachedWbi {
        img_key: ik.clone(),
        sub_key: sk.clone(),
        ts: Instant::now(),
    });
    Ok(Some((ik, sk)))
}

async fn resolve_bili_url(pool: &HttpPool, raw_url: &str) -> Result<String, String> {
    let host = host_of(raw_url);
    if !matches!(host.as_str(), "b23.tv" | "bili2233.cn") {
        return Ok(raw_url.to_string());
    }
    let Ok(client) = pool.client_for(raw_url) else {
        return Ok(raw_url.to_string());
    };
    if let Ok(resp) = client
        .get(raw_url)
        .header("User-Agent", DEFAULT_USER_AGENT)
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        check_bili_response(&resp)?;
        return Ok(resp.url().to_string());
    }
    Ok(raw_url.to_string())
}

pub async fn parse_bilibili(pool: &HttpPool, url: &str, cookie: &str) -> Result<VideoInfo, String> {
    let resolved = resolve_bili_url(pool, url).await?;
    let bv_re = Regex::new(r"(BV[0-9A-Za-z]{10})").unwrap();
    let av_re = Regex::new(r"(?:^|/|\b)av(\d+)").unwrap();
    let mut view_params = BTreeMap::new();
    let id_str = if let Some(cap) = bv_re.captures(&resolved) {
        let bvid = cap[1].to_string();
        view_params.insert("bvid".to_string(), bvid.clone());
        bvid
    } else if let Some(cap) = av_re.captures(&resolved) {
        let aid = cap[1].to_string();
        view_params.insert("aid".to_string(), aid.clone());
        format!("av{aid}")
    } else {
        return Err("未能识别 B 站视频 BV / av 号".into());
    };

    let page_num: usize = Url::parse(&resolved)
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "p")
                .and_then(|(_, v)| v.parse::<usize>().ok())
        })
        .unwrap_or(1)
        .max(1);

    let view = bili_get(pool, "/x/web-interface/view", view_params, cookie, false).await?;
    let bvid = view["bvid"].as_str().unwrap_or(&id_str).to_string();
    let mut title = view["title"].as_str().unwrap_or("").to_string();
    let pages = view["pages"].as_array().cloned().unwrap_or_default();
    let page = pages.get(page_num - 1).or_else(|| pages.first());
    let cid = page
        .and_then(|p| p.get("cid"))
        .and_then(|v| v.as_u64())
        .or_else(|| view.get("cid").and_then(|v| v.as_u64()))
        .ok_or_else(|| "B 站视频缺少 cid".to_string())?;
    if pages.len() > 1 {
        if let Some(part) = page.and_then(|p| p.get("part")).and_then(|v| v.as_str()) {
            if !part.is_empty() && part != title {
                title = format!("{title} - P{page_num} {part}");
            }
        }
    }

    let duration_sec = page
        .and_then(|p| p.get("duration"))
        .and_then(|v| v.as_u64())
        .or_else(|| view.get("duration").and_then(|v| v.as_u64()))
        .unwrap_or(0);

    let mut play_params = BTreeMap::new();
    play_params.insert("bvid".into(), bvid.clone());
    play_params.insert("cid".into(), cid.to_string());
    play_params.insert("qn".into(), "127".into());
    play_params.insert("fnval".into(), "4048".into());
    play_params.insert("fourk".into(), "1".into());
    play_params.insert("platform".into(), "pc".into());
    play_params.insert("otype".into(), "json".into());
    let play = bili_get(pool, "/x/player/wbi/playurl", play_params, cookie, true).await?;

    let mut quality_options: Vec<(String, String)> = Vec::new();
    let mut quality_sizes: HashMap<String, u64> = HashMap::new();
    let mut audio_map: HashMap<String, String> = HashMap::new();
    let mut url_backups: HashMap<String, Vec<String>> = HashMap::new();
    let mut audio_backups: HashMap<String, Vec<String>> = HashMap::new();

    // 音频流（取最高带宽）
    let mut best_audio_cands: Vec<String> = Vec::new();
    if let Some(audios) = play["dash"]["audio"].as_array() {
        let mut sorted_a = audios.clone();
        sorted_a.sort_by_key(|a| std::cmp::Reverse(a["bandwidth"].as_u64().unwrap_or(0)));
        if let Some(best_a) = sorted_a.first() {
            best_audio_cands = bili_stream_urls(best_a);
        }
    }

    let mut accept_map: HashMap<u64, String> = HashMap::new();
    if let (Some(qns), Some(descs)) = (
        play["accept_quality"].as_array(),
        play["accept_description"].as_array(),
    ) {
        for (q, d) in qns.iter().zip(descs.iter()) {
            if let (Some(qv), Some(dv)) = (q.as_u64(), d.as_str()) {
                accept_map.insert(qv, dv.to_string());
            }
        }
    }

    if let Some(videos) = play["dash"]["video"].as_array() {
        let mut sorted_v = videos.clone();
        sorted_v.sort_by_key(|v| {
            let id = v["id"].as_u64().unwrap_or(0);
            let bw = v["bandwidth"].as_u64().unwrap_or(0);
            let codec_prio: u64 = match codec_label(v["codecs"].as_str().unwrap_or(""), v["codecid"].as_u64().unwrap_or(0)) {
                "AVC" => 3,
                "HEVC" => 2,
                "AV1" => 1,
                _ => 0,
            };
            std::cmp::Reverse((id, codec_prio, bw))
        });

        for v in sorted_v {
            let cands = bili_stream_urls(&v);
            let Some(primary) = cands.first().cloned() else {
                continue;
            };
            let qid = v["id"].as_u64().unwrap_or(0);
            let w = v["width"].as_u64().unwrap_or(0);
            let h = v["height"].as_u64().unwrap_or(0);
            let bw_kbps = v["bandwidth"].as_u64().unwrap_or(0) / 1000;
            let fps = parse_fps_str(
                v["frameRate"]
                    .as_str()
                    .or_else(|| v["frame_rate"].as_str())
                    .unwrap_or(""),
            );
            let codec = codec_label(
                v["codecs"].as_str().unwrap_or(""),
                v["codecid"].as_u64().unwrap_or(0),
            );
            let mut label = if w > 0 && h > 0 {
                format!("{w}×{h}")
            } else {
                accept_map
                    .get(&qid)
                    .cloned()
                    .unwrap_or_else(|| format!("qn{qid}"))
            };
            if bw_kbps > 0 {
                label.push_str(&format!(" · {bw_kbps}kbps"));
            }
            if fps > 0 {
                label.push_str(&format!(" · {fps}fps"));
            }
            if !codec.is_empty() {
                label.push_str(&format!(" · {codec}"));
            }
            if duration_sec > 0 && bw_kbps > 0 {
                quality_sizes.insert(primary.clone(), (bw_kbps * 1000 / 8) * duration_sec);
            }
            if cands.len() > 1 {
                url_backups.insert(primary.clone(), cands[1..].to_vec());
            }
            if let Some(a_primary) = best_audio_cands.first() {
                audio_map.insert(primary.clone(), a_primary.clone());
                if best_audio_cands.len() > 1 {
                    audio_backups.insert(a_primary.clone(), best_audio_cands[1..].to_vec());
                }
            }
            quality_options.push((label, primary));
        }
    }

    // 兜底 durl
    if quality_options.is_empty() {
        if let Some(durl) = play["durl"].as_array().and_then(|a| a.first()) {
            let cands = bili_stream_urls(durl);
            if let Some(primary) = cands.first().cloned() {
                let sz = durl["size"].as_u64().unwrap_or(0);
                if sz > 0 {
                    quality_sizes.insert(primary.clone(), sz);
                }
                if cands.len() > 1 {
                    url_backups.insert(primary.clone(), cands[1..].to_vec());
                }
                quality_options.push(("默认清晰度".into(), primary));
            }
        }
    }

    if quality_options.is_empty() {
        return Err("未能从 B 站提取任何可用视频流地址".into());
    }

    let play_url = quality_options[0].1.clone();
    let quality = quality_options[0].0.clone();
    let play_url_candidates = quality_options.iter().map(|(_, u)| u.clone()).collect();
    let mut cover = view["pic"].as_str().unwrap_or("").to_string();
    if cover.starts_with("http://") {
        cover = cover.replacen("http://", "https://", 1);
    }

    Ok(VideoInfo {
        aweme_id: if page_num > 1 {
            format!("{bvid}_p{page_num}")
        } else {
            bvid
        },
        title,
        author: view["owner"]["name"].as_str().unwrap_or("").to_string(),
        author_uid: view["owner"]["mid"]
            .as_u64()
            .map(|m| m.to_string())
            .unwrap_or_default(),
        cover_url: cover,
        play_url,
        play_url_candidates,
        quality_options,
        quality_sizes,
        audio_map,
        url_backups,
        audio_backups,
        quality,
        source: "bilibili".into(),
        duration: duration_sec * 1000,
        digg_count: view["stat"]["like"].as_u64().unwrap_or(0),
        comment_count: view["stat"]["reply"].as_u64().unwrap_or(0),
        share_count: view["stat"]["share"].as_u64().unwrap_or(0),
        create_time: view["pubdate"].as_u64().unwrap_or(0),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdn_ranking_prioritizes_official_and_demotes_pcdn() {
        let stream = serde_json::json!({
            "baseUrl": "https://cn-jsnj-fx-01-12.bilivideo.com/upgcxcode/a.m4s",
            "backupUrl": [
                "https://xy123.mcdn.bilivideo.cn/b.m4s",
                "https://upos-sz-mirrorcos.bilivideo.com/c.m4s"
            ]
        });
        let ranked = bili_stream_urls(&stream);
        // /upgcxcode/ 地址会派生官方镜像；镜像与 backup 里的官方节点同为 rank 0，全部排在 PCDN 之前
        assert_eq!(bili_cdn_rank(&ranked[0]), 0);
        let pcdn_pos = ranked
            .iter()
            .position(|u| u.contains("mcdn.bilivideo.cn"))
            .expect("PCDN 地址应保留在候选列表里");
        assert!(pcdn_pos > 0);
        // 原始 cn- 地址本身属 PCDN（rank 2），但它派生出的官方镜像（rank 0）排在最前
        let official_pos = ranked
            .iter()
            .position(|u| u.contains("upos-sz-mirrorcos.bilivideo.com/c.m4s"))
            .expect("backup 里的官方节点应保留");
        assert!(official_pos < pcdn_pos);
        assert!(ranked.iter().any(|u| u.contains("cn-jsnj-fx-01-12")));
    }

    #[test]
    fn pcdn_rank_flags_nonstandard_ports() {
        assert_eq!(bili_cdn_rank("https://xy123.mcdn.bilivideo.cn:8082/b.m4s"), 2);
        assert_eq!(bili_cdn_rank("https://cn-jsnj-fx-01-12.bilivideo.com:4483/a.m4s"), 2);
        assert_eq!(bili_cdn_rank("https://upos-sz-mirrorhwo1.bilivideo.com:443/upgcxcode/a.m4s"), 0);
        assert_eq!(bili_cdn_rank("https://upos-sz-mirrorhwo1.bilivideo.com/upgcxcode/a.m4s"), 0);
    }

    #[test]
    fn mirror_urls_derive_official_hosts_for_upgcxcode() {
        let src = "https://upos-sz-mirrorhwo1.bilivideo.com/upgcxcode/12/34/a.m4s?e=1&deadline=2";
        let mirrors = bili_mirror_urls(src);
        assert_eq!(mirrors.len(), 3);
        assert!(mirrors.iter().all(|m| m.contains("/upgcxcode/") && m.contains("e=1") && m.contains("deadline=2")));
        assert!(mirrors.iter().any(|m| m.contains("upos-sz-mirrorali.bilivideo.com")));
        assert!(mirrors.iter().any(|m| m.contains("upos-sz-mirrorhw.bilivideo.com")));
        assert!(mirrors.iter().any(|m| m.contains("upos-sz-mirrorcos.bilivideo.com")));
        // 非 /upgcxcode/ 路径不派生镜像
        assert!(bili_mirror_urls("https://upos-sz-mirrorhwo1.bilivideo.com/other/a.m4s").is_empty());
    }

    #[test]
    fn wbi_signing_produces_deterministic_md5() {
        let mut p = BTreeMap::new();
        p.insert("bvid".into(), "BV1xx411c7mD".into());
        let signed = wbi_sign_with_keys(&p, "7cd084941338484aae1ad9425b84077c", "4932caff0ff746eab6f01bf08b70ac45", 1700000000);
        assert_eq!(signed["wts"], "1700000000");
        assert_eq!(signed["w_rid"].len(), 32);
    }
}
