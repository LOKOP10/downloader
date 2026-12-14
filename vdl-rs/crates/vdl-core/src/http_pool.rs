//! 共享 HTTP 连接池与 CDN 节点健康度追踪（坏节点自动降权置后）。
use crate::domain::{host_of, needs_cookie_for_url, referer_for, DEFAULT_USER_AGENT};
use crate::models::clean_cookie;
use crate::proxy::ProxyManager;
use reqwest::header::{HeaderMap, HeaderValue, COOKIE, REFERER, USER_AGENT};
use reqwest::{Client, Proxy};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 解析、预览和下载共用的上游停止信号。
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AccessRestriction {
    RateLimited,
    LoginRequired,
    VerificationRequired,
    AccessDenied,
}

impl AccessRestriction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::LoginRequired => "login_required",
            Self::VerificationRequired => "verification_required",
            Self::AccessDenied => "access_denied",
        }
    }

    pub fn error(self, detail: impl std::fmt::Display) -> String {
        format!("[{}] {detail}", self.as_str())
    }

    pub fn from_http(status: reqwest::StatusCode, headers: &HeaderMap) -> Option<Self> {
        use reqwest::{header, StatusCode};
        if status == StatusCode::TOO_MANY_REQUESTS
            || (status == StatusCode::SERVICE_UNAVAILABLE && headers.contains_key(header::RETRY_AFTER))
        {
            return Some(Self::RateLimited);
        }
        if headers.get("cf-mitigated").and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("challenge"))
        {
            return Some(Self::VerificationRequired);
        }
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::PROXY_AUTHENTICATION_REQUIRED)
            || (status == StatusCode::FORBIDDEN && headers.contains_key(header::WWW_AUTHENTICATE))
        {
            return Some(Self::LoginRequired);
        }
        (status == StatusCode::FORBIDDEN).then_some(Self::AccessDenied)
    }
}

#[derive(Clone)]
pub struct HostHealthTracker {
    entries: Arc<RwLock<HashMap<String, (u32, Instant)>>>,
    cooldown: Duration,
}

impl Default for HostHealthTracker {
    fn default() -> Self {
        Self::new(Duration::from_secs(300))
    }
}

impl HostHealthTracker {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            cooldown,
        }
    }

    pub fn report_bad(&self, url: &str) {
        let host = host_of(url);
        if host.is_empty() {
            return;
        }
        let mut g = self.entries.write().expect("health lock poisoned");
        let count = g.get(&host).map(|(c, _)| c.saturating_add(1)).unwrap_or(1);
        g.insert(host, (count, Instant::now()));
    }

    pub fn report_good(&self, url: &str) {
        let host = host_of(url);
        if host.is_empty() {
            return;
        }
        self.entries.write().expect("health lock poisoned").remove(&host);
    }

    pub fn bad_score(&self, url: &str) -> u32 {
        let host = host_of(url);
        if host.is_empty() {
            return 0;
        }
        let g = self.entries.read().expect("health lock poisoned");
        match g.get(&host) {
            Some((score, ts)) if ts.elapsed() < self.cooldown => *score,
            _ => 0,
        }
    }

    /// 稳定排序候选 URL：保持同健康度原始顺序，把刚报错/超时的 CDN 主机沉底。
    pub fn sort_candidates(&self, urls: Vec<String>) -> Vec<String> {
        let mut deduped = Vec::with_capacity(urls.len());
        for u in urls {
            if !u.is_empty() && !deduped.contains(&u) {
                deduped.push(u);
            }
        }
        deduped.sort_by_key(|u| self.bad_score(u));
        deduped
    }
}

#[derive(Clone)]
pub struct HttpPool {
    proxy_mgr: ProxyManager,
    clients: Arc<RwLock<HashMap<Option<String>, Client>>>,
    http1_clients: Arc<RwLock<HashMap<Option<String>, Client>>>,
    no_redirect_clients: Arc<RwLock<HashMap<Option<String>, Client>>>,
    pub health: HostHealthTracker,
}

impl HttpPool {
    pub fn new(proxy_mgr: ProxyManager) -> Self {
        Self {
            proxy_mgr,
            clients: Arc::new(RwLock::new(HashMap::new())),
            http1_clients: Arc::new(RwLock::new(HashMap::new())),
            no_redirect_clients: Arc::new(RwLock::new(HashMap::new())),
            health: HostHealthTracker::default(),
        }
    }

    /// 创建连接池完全隔离的独立副本（共享同一代理配置与节点健康度，但避免预览流与并发下载复用同一 H2/TCP 池）。
    pub fn isolated_fork(&self) -> Self {
        Self {
            proxy_mgr: self.proxy_mgr.clone(),
            clients: Arc::new(RwLock::new(HashMap::new())),
            http1_clients: Arc::new(RwLock::new(HashMap::new())),
            no_redirect_clients: Arc::new(RwLock::new(HashMap::new())),
            health: self.health.clone(),
        }
    }

    pub fn client_for(&self, target_url: &str) -> Result<Client, reqwest::Error> {
        let proxy_key = self.proxy_mgr.active_proxy_for(target_url);
        self.get_or_build(&self.clients, proxy_key, true, false)
    }

    /// 返回强制 HTTP/1.1 的独立通道客户端，避免通过代理对同一 CDN 多路并发时出现 H2 单连接头阻/背压互锁。
    pub fn http1_client_for(&self, target_url: &str) -> Result<Client, reqwest::Error> {
        let proxy_key = self.proxy_mgr.active_proxy_for(target_url);
        self.get_or_build(&self.http1_clients, proxy_key, true, true)
    }

    pub fn no_redirect_client_for(&self, target_url: &str) -> Result<Client, reqwest::Error> {
        let proxy_key = self.proxy_mgr.active_proxy_for(target_url);
        self.get_or_build(&self.no_redirect_clients, proxy_key, false, false)
    }

    fn get_or_build(
        &self,
        cache: &RwLock<HashMap<Option<String>, Client>>,
        proxy_key: Option<String>,
        follow_redirects: bool,
        http1_only: bool,
    ) -> Result<Client, reqwest::Error> {
        if let Some(existing) = cache.read().expect("pool lock poisoned").get(&proxy_key) {
            return Ok(existing.clone());
        }
        let mut builder = Client::builder()
            .cookie_store(true)
            .referer(false)
            .connect_timeout(Duration::from_secs(6))
            .pool_max_idle_per_host(16)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30))
            .tcp_nodelay(true);
        if http1_only {
            builder = builder.http1_only();
        }
        if !follow_redirects {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        }
        match &proxy_key {
            Some(p) => {
                builder = builder.proxy(Proxy::all(p)?);
            }
            None => {
                builder = builder.no_proxy();
            }
        }
        let client = builder.build()?;
        cache
            .write()
            .expect("pool lock poisoned")
            .insert(proxy_key, client.clone());
        Ok(client)
    }

    pub fn media_headers(url: &str, cookie: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(USER_AGENT, HeaderValue::from_static(DEFAULT_USER_AGENT));
        if let Ok(v) = HeaderValue::from_str(referer_for(url)) {
            h.insert(REFERER, v);
        }
        if !cookie.is_empty() && needs_cookie_for_url(url) {
            let cleaned = clean_cookie(cookie);
            if !cleaned.is_empty() {
                if let Ok(v) = HeaderValue::from_str(&cleaned) {
                    h.insert(COOKIE, v);
                }
            }
        }
        h
    }
}

/// 读取浏览器持久化 profile 目录下 `.cookie_cache_<domain>.json`（对齐 `http_pool.py`）。
pub fn read_profile_cookie_cache(profile_dir: &Path, domain_key: &str) -> String {
    if !profile_dir.is_dir() {
        return String::new();
    }
    let safe: String = domain_key
        .trim_matches('.')
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let path = profile_dir.join(format!(".cookie_cache_{safe}.json"));
    let Ok(raw) = fs::read_to_string(path) else {
        return String::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return String::new();
    };
    let ts = val["ts"].as_f64().unwrap_or(0.0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    if now - ts > 30.0 * 86400.0 {
        return String::new();
    }
    clean_cookie(val["cookie"].as_str().unwrap_or(""))
}
