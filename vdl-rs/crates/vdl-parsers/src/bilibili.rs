//! Bilibili 单作品解析（原生 Rust WBI MD5 签名 + DASH / durl + upos CDN 优选）。
use crate::{
    check_http_block, parse_block_reason, read_json_limited, ParseBlockReason, MAX_RESPONSE_BYTES,
};
use md5::{Digest, Md5};
use regex::Regex;
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;
use vdl_core::domain::{host_of, Platform, DEFAULT_USER_AGENT};
use vdl_core::http_pool::HttpPool;
use vdl_core::models::{clean_cookie, VideoInfo};

const BILI_API: &str = "https://api.bilibili.com";
const NAV_PATH: &str = "/x/web-interface/nav";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum LoginState {
    #[default]
    Unknown,
    SignedOut,
    SignedIn,
}

impl LoginState {
    fn from_nav(data: &Value) -> Self {
        match data["isLogin"].as_bool() {
            Some(true) => Self::SignedIn,
            Some(false) => Self::SignedOut,
            None => Self::Unknown,
        }
    }

    fn describe(self, info: &mut VideoInfo, configured: bool) {
        let (code, label) = match (self, configured) {
            (Self::SignedIn, _) => ("signed_in", "B 站已登录"),
            (Self::SignedOut, true) => ("signed_out", "B 站返回未登录，已保存的设置未生效"),
            (Self::SignedOut, false) => ("guest", "B 站未登录"),
            (Self::Unknown, true) => ("unknown", "已配置，登录状态未确认"),
            (Self::Unknown, false) => ("guest", "未配置 B 站账号"),
        };
        info.extra.insert("bili_login".into(), code.into());
        info.extra.insert("bili_login_label".into(), label.into());
    }
}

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
    stream_urls(stream, false)
}

fn stream_urls(stream: &Value, official: bool) -> Vec<String> {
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
        if official && !official_media_url(&u) { continue; }
        if !uniq.contains(&u) {
            uniq.push(u.clone());
        }
        if official { continue; }
        for m in bili_mirror_urls(&u) {
            if !uniq.contains(&m) {
                uniq.push(m);
            }
        }
    }
    uniq.sort_by_key(|u| bili_cdn_rank(u));
    uniq
}

fn play_number(value: &Value) -> u64 {
    value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .or_else(|| value.as_f64().filter(|n| n.fract() == 0.0).map(|n| n as u64))
        .unwrap_or(0)
}

fn frame_rate(video: &Value) -> f64 {
    ["frameRate", "frame_rate"]
        .iter()
        .filter_map(|&key| {
            let rate = &video[key];
            rate.as_f64().or_else(|| {
                let text = rate.as_str()?.trim();
                let (num, den) = text.split_once('/').unwrap_or((text, "1"));
                let den = den.trim().parse::<f64>().ok()?;
                if den <= 0.0 {
                    return None;
                }
                Some(num.trim().parse::<f64>().ok()? / den)
            })
        })
        .find(|fps| fps.is_finite() && *fps > 0.0)
        .unwrap_or(0.0)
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
        Some(-101) if path != NAV_PATH => {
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
    let Ok(payload) = read_json_limited::<Value>(resp, MAX_RESPONSE_BYTES).await else {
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

async fn bili_playback(
    pool: &HttpPool,
    mut params: BTreeMap<String, String>,
    cookie: &str,
) -> Result<(Value, LoginState), String> {
    let (keys, login) = get_wbi_keys(pool, cookie).await?;
    if let Some((ik, sk)) = keys {
        let wts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        params = wbi_sign_with_keys(&params, &ik, &sk, wts);
    }
    let play = bili_get_raw(pool, "/x/player/wbi/playurl", params, cookie).await?;
    Ok((play, login))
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
    let body: Value = read_json_limited::<Value>(resp, MAX_RESPONSE_BYTES)
        .await
        .map_err(|e| format!("B 站返回非 JSON: {e}"))?;
    api_data(path, body)
}

fn api_data(path: &str, body: Value) -> Result<Value, String> {
    check_bili_api_block(path, &body)?;
    let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
    // nav 的 -101 是明确的匿名状态，无需为验证登录再次请求。
    if path == NAV_PATH && code == -101 {
        return Ok(serde_json::json!({"isLogin": false}));
    }
    if code != 0 {
        let msg = body.get("message").and_then(Value::as_str).unwrap_or("接口返回错误");
        return Err(format!("B 站接口返回 ({code}): {msg}"));
    }
    Ok(body.get("data").cloned().unwrap_or(Value::Null))
}

async fn get_wbi_keys(
    pool: &HttpPool,
    cookie: &str,
) -> Result<(Option<(String, String)>, LoginState), String> {
    if let Some(c) = wbi_cache().read().unwrap().as_ref() {
        if c.ts.elapsed() < Duration::from_secs(3600) {
            // 公共参数可复用，不能把另一次解析的账号状态套在本次作品上。
            return Ok((Some((c.img_key.clone(), c.sub_key.clone())), LoginState::Unknown));
        }
    }
    let data = match bili_get_raw(pool, NAV_PATH, BTreeMap::new(), cookie).await {
        Ok(data) => data,
        Err(error) if parse_block_reason(&error).is_some() => return Err(error),
        Err(_) => return Ok((None, LoginState::Unknown)),
    };
    let login = LoginState::from_nav(&data);
    let Some(wbi) = data.get("wbi_img") else {
        return Ok((None, login));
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
        return Ok((None, login));
    }
    *wbi_cache().write().unwrap() = Some(CachedWbi {
        img_key: ik.clone(),
        sub_key: sk.clone(),
        ts: Instant::now(),
    });
    Ok((Some((ik, sk)), login))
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
    static BV: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(BV[0-9A-Za-z]{10})").unwrap());
    static AV: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:^|/|\b)av(\d+)").unwrap());
    let mut view_params = BTreeMap::new();
    let id_str = if let Some(cap) = BV.captures(&resolved) {
        let bvid = cap[1].to_string();
        view_params.insert("bvid".to_string(), bvid.clone());
        bvid
    } else if let Some(cap) = AV.captures(&resolved) {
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

    let view = bili_get_raw(pool, "/x/web-interface/view", view_params, cookie).await?;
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
    play_params.insert("fnver".into(), "0".into());
    play_params.insert("fnval".into(), "4048".into());
    play_params.insert("fourk".into(), "1".into());
    play_params.insert("platform".into(), "pc".into());
    play_params.insert("otype".into(), "json".into());
    let (play, login) = bili_playback(pool, play_params, cookie).await?;

    let mut playback = parse_playurl(&play, duration_sec)?;
    login.describe(&mut playback, !cookie.trim().is_empty());
    playback.extra.insert("bili_cid".into(), cid.to_string());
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
        source: "bilibili".into(),
        duration: duration_sec * 1000,
        digg_count: view["stat"]["like"].as_u64().unwrap_or(0),
        comment_count: view["stat"]["reply"].as_u64().unwrap_or(0),
        share_count: view["stat"]["share"].as_u64().unwrap_or(0),
        create_time: view["pubdate"].as_u64().unwrap_or(0),
        ..playback
    })
}

/// 从 VDL 当前解析结果的 BV 号和分 P 号构造官网视频页。
pub fn official_page(id: &str) -> Result<String, String> {
    let (bv, part) = id.split_once("_p").unwrap_or((id, "1"));
    let page = part.parse::<u32>().ok().filter(|n| *n > 0).ok_or("B 站分 P 编号无效")?;
    if bv.len() != 12 || !bv.starts_with("BV") || !bv.bytes().all(|c| c.is_ascii_alphanumeric()) {
        return Err("请先解析一个有效的 B 站视频".into());
    }
    Ok(format!("https://www.bilibili.com/video/{bv}/?p={page}"))
}

/// 只允许独立窗口打开 B 站视频页和官网登录所需的页面。
pub fn official_origin(raw: &str) -> bool {
    Url::parse(raw).is_ok_and(|u| {
        u.scheme() == "https" && u.port().is_none() && u.username().is_empty()
            && u.password().is_none()
            && matches!(u.host_str(), Some("www.bilibili.com" | "passport.bilibili.com" | "account.bilibili.com"))
    })
}

pub fn same_official_page(id: &str, address: &str) -> bool {
    let Ok(expected) = official_page(id) else { return false };
    let (Ok(expected), Ok(page)) = (Url::parse(&expected), Url::parse(address)) else { return false };
    let mut parts = page.query_pairs().filter(|(k,_)| k == "p");
    let part = parts.next().map(|(_,v)|v.into_owned()).unwrap_or_else(|| "1".into());
    official_origin(address) && page.host_str() == expected.host_str()
        && page.path().trim_end_matches('/') == expected.path().trim_end_matches('/')
        && expected.query_pairs().any(|(key,value)| key == "p" && value == part) && parts.next().is_none()
}

fn official_media_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| {
        let host = u.host_str().unwrap_or("");
        u.scheme() == "https" && u.port().is_none() && u.username().is_empty() && u.password().is_none()
            && ["bilivideo.com", "bilivideo.cn", "bilivideo.net", "akamaized.net"].iter()
                .any(|domain| vdl_core::domain::host_is(host, domain))
    })
}

/// 解析已打开视频页提供的播放数据。登录页面和用户资料不参与媒体解析。
pub fn from_official_page(id: &str, current: &VideoInfo, data: &Value) -> Result<VideoInfo, String> {
    if data["blocked"] == true {
        return Err(ParseBlockReason::VerificationRequired.error("B 站页面要求验证，已停止"));
    }
    let bv = id.split_once("_p").map_or(id, |(bv, _)| bv);
    if !same_official_page(id, data["address"].as_str().unwrap_or(""))
        || current.source != "bilibili" || current.aweme_id != id
        || data["bvid"].as_str() != Some(bv)
        || current.extra.get("bili_cid").map(String::as_str) != data["cid"].as_str()
        || data["cid"].as_str().is_none_or(|s| s.is_empty() || s == "0")
    {
        return Err("请在 B 站窗口打开刚才解析的同一视频和分 P。".into());
    }
    let play = &data["play"];
    if data["loginRequired"] == true {
        return Err(ParseBlockReason::LoginRequired.error("请在 B 站官网窗口完成登录"));
    }
    if play.is_null() {
        return Err("此页面未给出播放档位。请在官网确认该视频可以播放。".into());
    }
    if play["durl"].as_array().is_some_and(|a| a.len() > 1) && play["dash"]["video"].as_array().is_none_or(|v| v.is_empty()) {
        return Err("官网只提供分段视频，当前不支持完整保存。".into());
    }
    if ["is_preview", "is_drm", "drm_tech_type"].iter().any(|&key| {
        play[key] == true || play[key] == "true" || play_number(&play[key]) != 0
    }) {
        return Err("此页面只提供试看或受保护内容，已停止。".into());
    }
    let info = parse_playurl_inner(play, current.duration / 1000, true)?;
    if play["dash"]["video"].as_array().is_some_and(|v| !v.is_empty()) && info.audio_map.is_empty() {
        return Err("网页没有提供可配对的伴音，已保留之前的选项。".into());
    }
    let mut result = current.clone();
    result.play_url = info.play_url;
    result.raw_play_url = result.play_url.clone();
    result.play_url_candidates = info.play_url_candidates;
    result.quality = info.quality;
    result.quality_options = info.quality_options;
    result.quality_sizes = info.quality_sizes;
    result.url_backups = info.url_backups;
    result.audio_map = info.audio_map;
    result.audio_backups = info.audio_backups;
    result.audio_upgrade_map.clear();
    let cid = current.extra["bili_cid"].clone();
    result.extra = info.extra;
    result.extra.insert("bili_cid".into(), cid);
    result.extra.insert("bili_page".into(), "1".into());
    result.extra.insert("bili_login_label".into(), "B 站官网返回的画质".into());
    Ok(result)
}

fn quality_names(play: &Value) -> BTreeMap<u64, String> {
    // 即使描述缺失，也要保留声明的档位，用于与实际返回的视频流对照。
    let mut names = BTreeMap::new();
    if let Some(qns) = play["accept_quality"].as_array() {
        for (index, qn) in qns.iter().enumerate() {
            let description = play["accept_description"][index].as_str().unwrap_or("");
            names.insert(play_number(qn), description.trim().to_string());
        }
    }
    for format in play["support_formats"].as_array().into_iter().flatten() {
        let name = names.entry(play_number(&format["quality"])).or_default();
        let text = |key: &str| format[key].as_str().unwrap_or("").trim();
        let display = text("display_desc");
        let suffix = text("superscript");
        if !text("new_description").is_empty() {
            *name = text("new_description").to_string();
        } else if !display.is_empty() && !suffix.is_empty() {
            *name = format!("{display} {suffix}");
        } else if name.is_empty() {
            let description = text("description");
            *name = if description.is_empty() { display } else { description }.to_string();
        }
    }
    names.remove(&0);
    names
}

fn quality_name(names: &BTreeMap<u64, String>, qn: u64) -> String {
    if let Some(name) = names.get(&qn).filter(|s| !s.is_empty()) {
        return name.clone();
    }
    match qn {
        0 => "默认清晰度",
        6 => "240P",
        16 => "360P",
        32 => "480P",
        64 => "720P",
        74 => "720P 60fps",
        80 => "1080P",
        112 => "1080P 高码率",
        116 => "1080P 60fps",
        120 => "4K 超清",
        125 => "HDR",
        126 => "杜比视界",
        127 => "8K 超高清",
        _ => return format!("qn{qn}"),
    }
    .to_string()
}

fn parse_playurl(play: &Value, duration_sec: u64) -> Result<VideoInfo, String> {
    parse_playurl_inner(play, duration_sec, false)
}

fn parse_playurl_inner(play: &Value, duration_sec: u64, official: bool) -> Result<VideoInfo, String> {
    let names = quality_names(play);
    let mut info = VideoInfo::default();
    let usable_urls = |stream: &Value| {
        let mut urls = stream_urls(stream, official);
        urls.retain(|url| {
            Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
        });
        urls
    };

    let mut audios: Vec<_> = play["dash"]["audio"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    audios.sort_by_key(|a| Reverse(play_number(&a["bandwidth"])));
    let audio = audios
        .into_iter()
        .map(usable_urls)
        .find(|urls| !urls.is_empty())
        .unwrap_or_default();

    let mut videos = Vec::new();
    for v in play["dash"]["video"].as_array().into_iter().flatten() {
        let urls = usable_urls(v);
        let Some((primary, backups)) = urls.split_first() else {
            continue;
        };
        let qn = play_number(&v["id"]);
        let w = play_number(&v["width"]);
        let h = play_number(&v["height"]);
        let bw = play_number(&v["bandwidth"]);
        let fps = frame_rate(v);
        let codec = codec_label(v["codecs"].as_str().unwrap_or(""), play_number(&v["codecid"]));
        let codec_prio = match codec {
            "AVC" => 3,
            "HEVC" => 2,
            "AV1" => 1,
            _ => 0,
        };
        // 缺少 id 时只用分辨率辅助排序，不把推算的档位当成接口声明。
        let tier = if qn > 0 {
            qn
        } else {
            match w.min(h) {
                4320.. => 127,
                2160.. => 120,
                1080.. => 80,
                720.. => 64,
                480.. => 32,
                360.. => 16,
                240.. => 6,
                _ => 0,
            }
        };
        let rank = (
            tier,
            (fps * 1000.0).round() as u64,
            bw,
            w.saturating_mul(h),
            codec_prio,
        );
        let mut label = quality_name(&names, qn);
        if w > 0 && h > 0 {
            label = if qn == 0 {
                format!("{w}×{h}")
            } else {
                format!("{label} · {w}×{h}")
            };
        }
        if bw >= 1000 {
            label.push_str(&format!(" · {}kbps", bw / 1000));
        }
        let fps = fps.round() as u32;
        if fps > 0 && vdl_core::models::fps_in_label(&label) != fps {
            label.push_str(&format!(" · {fps}fps"));
        }
        if !codec.is_empty() {
            label.push_str(&format!(" · {codec}"));
        }
        if duration_sec > 0 && bw > 0 {
            info.quality_sizes
                .insert(primary.clone(), bw.saturating_mul(duration_sec) / 8);
        }
        if !backups.is_empty() {
            info.url_backups.insert(primary.clone(), backups.to_vec());
        }
        if let Some(a) = audio.first() {
            info.audio_map.insert(primary.clone(), a.clone());
        }
        videos.push((rank, qn, label, primary.clone()));
    }
    videos.sort_by_key(|(rank, ..)| Reverse(*rank));
    let mut seen = std::collections::HashSet::new();
    videos.retain(|(_, _, _, url)| seen.insert(url.clone()));
    if !info.quality_sizes.is_empty() {
        info.extra.insert("quality_size_estimated".into(), "1".into());
    }
    let mut best_qn = videos.first().map_or(0, |v| v.1);
    info.quality_options = videos.into_iter().map(|(_, _, label, url)| (label, url)).collect();
    if !info.audio_map.is_empty() && audio.len() > 1 {
        info.audio_backups
            .insert(audio[0].clone(), audio[1..].to_vec());
    }

    // durl 是合流分段，只用本次实际返回的 quality 标注，不能将分段当作不同档位。
    if info.quality_options.is_empty() {
        let durl = &play["durl"][0];
        let urls = usable_urls(durl);
        if let Some((primary, backups)) = urls.split_first() {
            best_qn = play_number(&play["quality"]);
            let sz = play_number(&durl["size"]);
            if sz > 0 {
                info.quality_sizes.insert(primary.clone(), sz);
            }
            if !backups.is_empty() {
                info.url_backups.insert(primary.clone(), backups.to_vec());
            }
            let mut label = quality_name(&names, best_qn);
            let codec = codec_label("", play_number(&play["video_codecid"]));
            if !codec.is_empty() {
                label.push_str(&format!(" · {codec}"));
            }
            info.quality_options.push((label, primary.clone()));
        }
    }

    let Some((label, primary)) = info.quality_options.first() else {
        return Err("未能从 B 站提取任何可用视频流地址".into());
    };
    info.play_url = primary.clone();
    info.quality = label.clone();
    info.play_url_candidates = info.quality_options.iter().map(|(_, u)| u.clone()).collect();
    let advertised = names.keys().next_back().copied().unwrap_or_default();
    if best_qn != 0 {
        info.extra.insert("bili_quality".into(), best_qn.to_string());
    }
    if advertised != 0 {
        info.extra.insert("bili_advertised".into(), advertised.to_string());
    }
    if best_qn > 0 && advertised > best_qn {
        info.extra.insert(
            "quality_notice".into(),
            format!(
                "{} 本次未提供可用流，当前最高为 {}。",
                quality_name(&names, advertised),
                quality_name(&names, best_qn)
            ),
        );
    }
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use vdl_core::models::{parse_preview_meta, select_preview_option};

    #[test]
    fn official_page_never_accepts_login_urls_as_video_or_another_part() {
        let id = "BV1y7411Q7Eq_p2";
        assert!(official_origin("https://passport.bilibili.com/login"));
        assert!(same_official_page(id, &official_page(id).unwrap()));
        assert!(same_official_page("BV1y7411Q7Eq", "https://www.bilibili.com/video/BV1y7411Q7Eq/"));
        for u in ["https://www.bilibili.com/video/BV1y7411Q7Eq/?p=3", "https://passport.bilibili.com/login",
            "https://www.bilibili.com.example.org/video/BV1y7411Q7Eq/?p=2", "http://www.bilibili.com/video/BV1y7411Q7Eq/?p=2"] {
            assert!(!same_official_page(id, u));
        }
        assert!(official_page("https://example.org").is_err());
    }

    #[test]
    fn official_video_replaces_guest_quality_without_old_tracks() {
        let id = "BV1y7411Q7Eq";
        let mut previous = VideoInfo { source:"bilibili".into(),aweme_id:id.into(),title:"样本".into(), ..Default::default() };
        previous.extra.insert("bili_cid".into(), "77".into());
        previous.extra.insert("quality_notice".into(), "最高 480P".into());
        previous.extra.insert("bili_login".into(), "signed_out".into());
        previous.audio_map.insert("stale".into(), "stale".into());
        let mut data = json!({"address":official_page(id).unwrap(),"bvid":id,"cid":"77",
            "play":{"accept_quality":[80,32],"dash":{"video":[
                {"id":80,"width":1920,"height":1080,"baseUrl":"https://cdn.bilivideo.com/hd"},
                {"id":32,"baseUrl":"https://cdn.bilivideo.com/low"}],
                "audio":[{"baseUrl":"https://cdn.bilivideo.com/a"}]}}});
        let info = from_official_page(id, &previous, &data).unwrap();
        assert_eq!(info.extra["bili_quality"], "80");
        assert!(info.quality.starts_with("1080P"));
        assert_eq!(info.audio_map[&info.play_url], "https://cdn.bilivideo.com/a");
        assert!(!info.audio_map.contains_key("stale"));
        assert!(!info.extra.contains_key("quality_notice") && !info.extra.contains_key("bili_login"));
        assert_eq!(info.title,"样本");
        data["cid"] = json!("78");
        assert!(from_official_page(id,&previous,&data).is_err());
        data["cid"] = json!("77");
        data["play"]["dash"]["video"][0]["baseUrl"] = json!("https://example.org/upgcxcode/other");
        let filtered = from_official_page(id, &previous, &data).unwrap();
        assert_eq!(filtered.quality_options.len(),1);
        assert_eq!(filtered.extra["bili_quality"], "32");
        data["play"]["dash"]["video"][1]["baseUrl"] = json!("https://unknown.test/other");
        assert!(from_official_page(id, &previous, &data).is_err());
        data["blocked"] = json!(true);
        assert_eq!(parse_block_reason(&from_official_page(id,&previous,&data).unwrap_err()), Some(ParseBlockReason::VerificationRequired));
    }

    #[test]
    fn official_page_stops_on_restrictions_and_has_no_cross_origin_backup() {
        let id = "BV1y7411Q7Eq";
        let mut previous = VideoInfo { source:"bilibili".into(), aweme_id:id.into(), ..Default::default() };
        previous.extra.insert("bili_cid".into(), "1234".into());
        let data = json!({"address":official_page(id).unwrap(),"bvid":id,"cid":"1234",
            "play":{"quality":80,"durl":[{"url":"https://cdn.bilivideo.com/video.mp4",
                "backup_url":["https://example.org/other","https://edge.bilivideo.com/a"]}]}});
        let accepted = from_official_page(id, &previous, &data).unwrap();
        assert_eq!(accepted.backups_of(&accepted.play_url), ["https://edge.bilivideo.com/a"]);
        for flag in ["is_preview","is_drm","drm_tech_type"] {
            let mut restricted=data.clone();
            restricted["play"][flag]=json!(1);
            assert!(from_official_page(id,&previous,&restricted).is_err());
        }
        let mut declined=data.clone();
        declined["loginRequired"] = json!(true);
        let error=from_official_page(id,&previous,&declined).unwrap_err();
        assert_eq!(parse_block_reason(&error),Some(ParseBlockReason::LoginRequired));
    }

    #[test]
    fn login_confirmation_does_not_advertise_a_better_tier_than_the_video() {
        for qn in [32, 80] {
            let mut info = parse_playurl(&json!({"accept_quality":[qn],
                "quality":qn, "durl":[{"url":"https://media.invalid/video"}]}),1).unwrap();
            LoginState::SignedIn.describe(&mut info,true);
            assert_eq!(info.extra["bili_login"], "signed_in");
            assert!(!info.extra.contains_key("quality_notice"));
        }
    }

    #[test]
    fn nav_distinguishes_saved_settings_from_confirmed_login() {
        for (reply, expected) in [
            (json!({"code":0,"data":{"isLogin":true}}), LoginState::SignedIn),
            (json!({"code":0,"data":{"isLogin":false}}), LoginState::SignedOut),
            (json!({"code":-101,"data":{"isLogin":true}}), LoginState::SignedOut),
            (json!({"code":0,"data":{}}), LoginState::Unknown),
        ] {
            let nav = api_data(NAV_PATH, reply).unwrap();
            assert_eq!(LoginState::from_nav(&nav), expected);
        }
        let denied = api_data("/x/player/wbi/playurl", json!({"code":-101})).unwrap_err();
        assert_eq!(parse_block_reason(&denied), Some(ParseBlockReason::LoginRequired));
        let verify = api_data(NAV_PATH, json!({"code":-352})).unwrap_err();
        assert_eq!(parse_block_reason(&verify), Some(ParseBlockReason::VerificationRequired));
    }

    #[test]
    fn account_labels_do_not_infer_login_from_video_resolution() {
        let play = json!({"accept_quality":[112,80,32],"dash":{"video":[
            {"id":32,"base_url":"https://v.invalid/low"}
        ]}});
        for (state, configured, code) in [
            (LoginState::SignedIn, true, "signed_in"),
            (LoginState::SignedOut, true, "signed_out"),
            (LoginState::SignedOut, false, "guest"),
            (LoginState::Unknown, true, "unknown"),
        ] {
            let mut info = parse_playurl(&play, 0).unwrap();
            state.describe(&mut info, configured);
            assert_eq!(info.extra["bili_login"], code);
            assert_eq!(info.extra["bili_quality"], "32");
            assert_eq!(info.extra["bili_advertised"], "112");
            assert!(info.extra["quality_notice"].contains("480P"));
            assert_eq!(info.quality_options.len(), 1);
        }
    }

    #[test]
    fn highest_dash_stream_wins_without_changing_preview_selection() {
        let play = json!({
            "accept_quality": [64, "120"],
            "support_formats": [{"quality": "120", "new_description": "4K 超高清"}],
            "dash": {
                "video": [
                    {"id": 64, "baseUrl": "https://v.invalid/preview", "codecid": 7,
                     "width": 1280, "height": 720, "frameRate": 30},
                    {"id": 120, "baseUrl": "https://v.invalid/slower", "codecid": 7,
                     "frameRate": "60000/1001", "bandwidth": 19000000},
                    {"id": 120.0, "baseUrl": "https://v.invalid/lower", "codecs": "hev1",
                     "width": 3840, "height": 2160, "frameRate": 60, "bandwidth": 8000000},
                    {"id": "120", "base_url": "https://v.invalid/best", "codecid": "13",
                     "backup_url": ["https://v.invalid/backup"], "width": "3840", "height": "2160",
                     "frame_rate": "60/1", "bandwidth": "8000001"}
                ],
                "audio": [
                    {"bandwidth": 300000},
                    {"bandwidth": 64000, "baseUrl": "https://a.invalid/small"},
                    {"bandwidth": "128000", "baseUrl": "https://a.invalid/best",
                     "backupUrl": ["https://a.invalid/backup"]}
                ]
            }
        });
        let info = parse_playurl(&play, 8).unwrap();
        assert_eq!(info.play_url, "https://v.invalid/best");
        assert_eq!(info.quality, info.quality_options[0].0);
        assert_eq!(
            info.play_url_candidates,
            [
                "https://v.invalid/best",
                "https://v.invalid/lower",
                "https://v.invalid/slower",
                "https://v.invalid/preview",
            ]
        );
        assert!(info.quality.starts_with("4K 超高清 · 3840×2160"));
        assert_eq!(parse_preview_meta(&info.quality), (2160, 60, true));
        let (_, preview, from) = select_preview_option(&info, 0);
        assert_eq!(preview, "https://v.invalid/preview");
        assert_eq!(from.as_ref(), Some(&info.quality));
        assert_eq!(info.size_of(&info.play_url), 8000001);
        assert_eq!(info.backups_of(&info.play_url), ["https://v.invalid/backup"]);
        let audio = &info.audio_map[&info.play_url];
        assert_eq!(audio, "https://a.invalid/best");
        assert_eq!(info.audio_backups_of(audio), ["https://a.invalid/backup"]);
        assert!(!info.extra.contains_key("quality_notice"));
    }

    #[test]
    fn advertised_tier_without_urls_is_only_a_notice() {
        let mut play = json!({
            "accept_quality": ["112", 120, "125"],
            "accept_description": ["高清 1080P+", "4K 超清"],
            "support_formats": [{"quality": 112, "display_desc": "1080P", "superscript": "高码率"}],
            "dash": {"video": [
                {"id": 125, "baseUrl": " ", "backupUrl": ["", "invalid"]},
                {"id": "112", "backup_url": ["https://v.invalid/only"], "codecid": "12"}
            ]}
        });
        let info = parse_playurl(&play, 0).unwrap();
        assert_eq!(info.play_url_candidates, ["https://v.invalid/only"]);
        assert_eq!(info.quality, "1080P 高码率 · HEVC");
        assert_eq!(
            info.extra["quality_notice"],
            "HDR 本次未提供可用流，当前最高为 1080P 高码率。"
        );
        play["dash"]["video"][1]["backup_url"] = json!([]);
        assert!(parse_playurl(&play, 0).is_err());
    }

    #[test]
    fn durl_uses_returned_quality_and_keeps_its_own_backups() {
        let play = json!({
            "quality": "116", "video_codecid": "7", "accept_quality": ["116", 80],
            "accept_description": ["高清 1080P60", "1080P"],
            "support_formats": [{"quality": "120", "description": "超清 4K"}],
            "dash": {"video": [{"id": 120}]},
            "durl": [{"url": "https://v.invalid/muxed", "size": "888",
                      "backup_url": ["https://v.invalid/muxed2"]}]
        });
        let info = parse_playurl(&play, 100).unwrap();
        assert_eq!(info.quality, "高清 1080P60 · AVC");
        assert_eq!(parse_preview_meta(&info.quality), (1080, 60, false));
        assert_eq!(info.size_of(&info.play_url), 888);
        assert_eq!(info.backups_of(&info.play_url), ["https://v.invalid/muxed2"]);
        assert!(info.audio_map.is_empty());
        assert!(info.extra["quality_notice"].contains("超清 4K"));
    }

    #[test]
    fn high_bitrate_and_ordinary_1080p_remain_distinct() {
        let info = parse_playurl(&json!({
            "accept_quality": [112,80,64],
            "support_formats": [{"quality":112,"new_description":"1080P 高码率"}],
            "dash":{"video":[
                {"id":80, "width":1920,"height":1080,"baseUrl":"https://cdn.invalid/normal"},
                {"id":"112","width":1920,"height":1080,"base_url":"https://cdn.invalid/high",
                    "bandwidth":5000000,"backupUrl":["https://cdn.invalid/high-2"]},
                {"id":80, "width":1920,"height":1080,"baseUrl":"https://cdn.invalid/normal"}
            ]}
        }),20).unwrap();
        assert!(info.quality.starts_with("1080P 高码率"));
        assert_eq!(info.play_url_candidates,["https://cdn.invalid/high","https://cdn.invalid/normal"]);
        assert_eq!(info.backups_of(&info.play_url),["https://cdn.invalid/high-2"]);
        assert_eq!(info.extra["quality_size_estimated"],"1");
        assert_eq!(info.size_of(&info.play_url),12_500_000);
    }

    #[test]
    fn missing_id_does_not_inherit_an_advertised_tier() {
        let play = json!({
            "accept_quality": [127],
            "dash": {"video": [
                {"id": 64, "url": "https://v.invalid/hd"},
                {"url": "https://v.invalid/large", "width": 3840, "height": "2160"}
            ]}
        });
        let info = parse_playurl(&play, 0).unwrap();
        assert_eq!(info.play_url, "https://v.invalid/large");
        assert_eq!(info.quality, "3840×2160");
        assert!(!info.extra.contains_key("quality_notice"));
    }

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
