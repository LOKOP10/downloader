//! Windows 系统代理、手动代理与本地回环直连。
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyMode {
    System,
    Manual,
    Off,
}

impl ProxyMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "manual" => Self::Manual,
            "off" => Self::Off,
            _ => Self::System,
        }
    }

    /// 空白手动地址没有可用的代理配置，沿用系统网络设置。显式直连始终优先。
    pub fn effective(self, manual: &str) -> Self {
        if self == Self::Manual && manual.trim().is_empty() {
            Self::System
        } else {
            self
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Manual => "manual",
            Self::Off => "off",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Manual => "手动",
            Self::Off => "直连",
        }
    }
}

#[derive(Debug, Clone)]
struct SystemCache {
    url: Option<String>,
    checked_at: Instant,
}

#[derive(Clone)]
pub struct ProxyManager {
    inner: Arc<RwLock<ProxyState>>,
}

struct ProxyState {
    mode: ProxyMode,
    manual: String,
    cache: Option<SystemCache>,
}

const SYSTEM_TTL: Duration = Duration::from_secs(30);
// 探活是 TCP 握手，400ms 在系统繁忙或代理节点切换时很容易超时，
// 一旦误判就会让整个请求退回直连（YouTube 这类站必挂），故放宽到 1.5s。
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

impl Default for ProxyManager {
    fn default() -> Self {
        Self::new(ProxyMode::System, "")
    }
}

impl ProxyManager {
    pub fn new(mode: ProxyMode, manual: &str) -> Self {
        Self {
            inner: Arc::new(RwLock::new(ProxyState {
                mode: mode.effective(manual),
                manual: manual.to_string(),
                cache: None,
            })),
        }
    }

    pub fn configure(&self, mode: ProxyMode, manual: &str) {
        let mode = mode.effective(manual);
        let mut g = self.inner.write().expect("proxy lock poisoned");
        if g.mode != mode || g.manual != manual {
            g.mode = mode;
            g.manual = manual.to_string();
            g.cache = None;
        }
    }

    pub fn mode(&self) -> ProxyMode {
        self.inner.read().expect("proxy lock poisoned").mode
    }

    pub fn manual_value(&self) -> String {
        self.inner.read().expect("proxy lock poisoned").manual.clone()
    }

    pub fn invalidate_cache(&self) {
        self.inner.write().expect("proxy lock poisoned").cache = None;
    }

    /// 返回当前生效的代理 URL（例如 `http://127.0.0.1:7897`），本地回环或 PCDN 直连节点返回 `None`。
    pub fn active_proxy_for(&self, target_url: &str) -> Option<String> {
        if is_loopback(target_url) || is_pcdn_url(target_url) {
            return None;
        }
        self.active_proxy()
    }

    pub fn active_proxy(&self) -> Option<String> {
        let (mode, manual, cached) = {
            let g = self.inner.read().expect("proxy lock poisoned");
            (g.mode, g.manual.clone(), g.cache.clone())
        };
        match mode {
            ProxyMode::Off => None,
            ProxyMode::Manual => {
                let norm = normalize_manual(&manual);
                if norm.is_empty() {
                    None
                } else {
                    Some(format!("http://{norm}"))
                }
            }
            ProxyMode::System => {
                if let Some(c) = cached.as_ref() {
                    if c.checked_at.elapsed() < SYSTEM_TTL {
                        return c.url.clone();
                    }
                }
                let registered = read_windows_system_proxy();
                let probed = registered.clone().filter(|u| probe_reachable(u));
                // 关键：探活失败时绝不立刻退回直连。
                // 优先级：探测成功 > 上次成功的代理 > 注册表里登记的值 > 直连。
                // 否则一次握手抖动（Clash 切节点、系统忙）就会让 YouTube 这类请求走直连而必挂。
                let effective = match probed {
                    Some(u) => Some(u),
                    None => cached
                        .as_ref()
                        .and_then(|c| c.url.clone())
                        .or(registered),
                };
                let mut g = self.inner.write().expect("proxy lock poisoned");
                if g.mode == mode && g.manual == manual {
                    g.cache = Some(SystemCache {
                        url: effective.clone(),
                        checked_at: Instant::now(),
                    });
                }
                effective
            }
        }
    }

    pub fn describe_cached(&self) -> String {
        let g = self.inner.read().expect("proxy lock poisoned");
        match g.mode {
            ProxyMode::System => match &g.cache {
                Some(cache) => Self::format_description(g.mode, cache.url.as_deref()),
                None => "跟随系统：正在检测代理".to_string(),
            },
            ProxyMode::Manual => {
                let normalized = normalize_manual(&g.manual);
                let url = (!normalized.is_empty()).then(|| format!("http://{normalized}"));
                Self::format_description(g.mode, url.as_deref())
            }
            ProxyMode::Off => Self::format_description(g.mode, None),
        }
    }

    pub fn describe(&self) -> (String, Option<String>) {
        let mode = self.mode();
        let active = self.active_proxy();
        let desc = Self::format_description(mode, active.as_deref());
        (desc, active)
    }

    fn format_description(mode: ProxyMode, active: Option<&str>) -> String {
        match (mode, active) {
            (ProxyMode::Off, _) => "直连（已关闭代理）".to_string(),
            (ProxyMode::Manual, Some(u)) => format!("手动代理：{}", redact_proxy_url(u)),
            (ProxyMode::Manual, None) => "手动代理：地址无效，按直连处理".to_string(),
            (ProxyMode::System, Some(u)) => format!("跟随系统：{}", redact_proxy_url(u)),
            (ProxyMode::System, None) => {
                "跟随系统：未检测到可用代理（未设置或端口不通），按直连处理".to_string()
            }
        }
    }
}

pub fn redact_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let Ok(mut parsed) = url::Url::parse(&candidate) else {
        return trimmed.to_string();
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
    }
    let rendered = parsed.to_string();
    rendered.trim_end_matches('/').to_string()
}

pub fn normalize_manual(raw: &str) -> String {
    let mut text: String = raw.trim().chars().filter(|c| !c.is_whitespace()).collect();
    if text.is_empty() {
        return String::new();
    }
    let lowered = text.to_ascii_lowercase();
    for prefix in [
        "http://",
        "https://",
        "socks5h://",
        "socks5://",
        "socks4://",
    ] {
        if lowered.starts_with(prefix) {
            text = text[prefix.len()..].to_string();
            break;
        }
    }
    text = text.trim_end_matches('/').to_string();
    if text.is_empty() {
        return String::new();
    }
    if text.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(port) = text.parse::<u16>() {
            if port > 0 {
                return format!("127.0.0.1:{port}");
            }
        }
        return String::new();
    }
    let Some((host_raw, port_raw)) = text.rsplit_once(':') else {
        return String::new();
    };
    let host = host_raw.trim().trim_matches(['[', ']']);
    let port_str = port_raw.trim();
    if host.is_empty() {
        return String::new();
    }
    if let Ok(port) = port_str.parse::<u16>() {
        if port > 0 {
            return format!("{host}:{port}");
        }
    }
    String::new()
}

pub fn is_loopback(raw_url: &str) -> bool {
    let host = crate::domain::host_of(raw_url);
    if host == "localhost" {
        return true;
    }
    host.trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .is_ok_and(|addr| addr.is_loopback())
}

/// 识别 B 站等国内家宽 PCDN / MCDN 边缘节点：这类节点经由系统本地代理往往直接超时，强制走直连。
pub fn is_pcdn_url(raw_url: &str) -> bool {
    let host = crate::domain::host_of(raw_url);
    let is_bili_cdn = ["bilivideo.com", "bilivideo.cn", "bilivideo.net", "hdslb.com"]
        .iter()
        .any(|domain| crate::domain::host_is(&host, domain));
    if !is_bili_cdn {
        return false;
    }
    if host.contains(".mcdn.")
        || ((host.starts_with("cn-") || host.starts_with("mcdn-")) && host.contains("bilivideo"))
    {
        return true;
    }
    // PCDN / MCDN 节点普遍跑在 8082、4483 这类非标准端口上，官方 CDN 走 443；
    // 显式端口不是 80/443 的一律按边缘节点处理，免得经由本地代理直接超时。
    if let Ok(parsed) = url::Url::parse(raw_url) {
        if matches!(parsed.port(), Some(p) if p != 80 && p != 443) {
            return true;
        }
    }
    if let Some((_, q)) = raw_url.split_once('?') {
        let ql = q.to_ascii_lowercase();
        if ql.contains("os=bcache") || ql.contains("os=mcdn") {
            return true;
        }
    }
    false
}

pub fn probe_reachable(proxy_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(proxy_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let port = parsed.port_or_known_default().unwrap_or(8080);
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    for addr in addrs {
        if matches!(addr, SocketAddr::V4(_) | SocketAddr::V6(_))
            && TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).is_ok()
        {
            return true;
        }
    }
    false
}

#[cfg(windows)]
pub fn read_windows_system_proxy() -> Option<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .ok()?;
    let enabled: u32 = key.get_value("ProxyEnable").unwrap_or(0);
    if enabled == 0 {
        return None;
    }
    let server: String = key.get_value("ProxyServer").ok()?;
    parse_wininet_proxy_server(&server)
}

#[cfg(not(windows))]
pub fn read_windows_system_proxy() -> Option<String> {
    None
}

fn parse_wininet_proxy_server(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // 支持 `http=127.0.0.1:7897;https=127.0.0.1:7897` 与纯 `127.0.0.1:7897`
    let mut picked = trimmed;
    if trimmed.contains('=') {
        let mut https_cand = None;
        let mut http_cand = None;
        for part in trimmed.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "https" => https_cand = Some(v.trim()),
                    "http" => http_cand = Some(v.trim()),
                    _ => {}
                }
            }
        }
        picked = https_cand.or(http_cand)?;
    }
    if picked.contains("://") {
        Some(picked.to_string())
    } else {
        Some(format!("http://{picked}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_handles_port_only_and_scheme() {
        assert_eq!(normalize_manual("7897"), "127.0.0.1:7897");
        assert_eq!(normalize_manual("http://127.0.0.1:7897/"), "127.0.0.1:7897");
        assert_eq!(normalize_manual("bad_port:99999"), "");
        assert_eq!(normalize_manual("localhost:7890"), "localhost:7890");
    }

    #[test]
    fn blank_manual_address_uses_system_and_explicit_off_stays_direct() {
        let pm = ProxyManager::new(ProxyMode::Manual, "  ");
        assert_eq!(pm.mode(), ProxyMode::System);
        pm.configure(ProxyMode::Manual, "8080");
        assert_eq!(pm.mode(), ProxyMode::Manual);
        assert_eq!(pm.active_proxy().as_deref(), Some("http://127.0.0.1:8080"));
        pm.configure(ProxyMode::Manual, "");
        assert_eq!(pm.mode(), ProxyMode::System);
        pm.configure(ProxyMode::Off, "");
        assert_eq!(pm.mode(), ProxyMode::Off);
        assert!(pm.active_proxy().is_none());
    }

    #[test]
    fn loopback_never_uses_proxy() {
        assert!(is_loopback("http://127.0.0.1:54321/media?id=1"));
        assert!(is_loopback("http://localhost:8080/a"));
        assert!(is_loopback("http://[::1]:8080/a"));
        assert!(!is_loopback("https://www.youtube.com/watch?v=1"));
        assert!(!is_loopback("https://127.attacker.example/a"));
        assert!(!is_loopback("https://evil.example\\@127.0.0.1/a"));
        assert!(is_pcdn_url("https://cn-jsnj-fx-02-02.bilivideo.com/upgcxcode/a.m4s?os=bcache"));
        assert!(is_pcdn_url("https://xy123.mcdn.bilivideo.cn/b.m4s"));
        assert!(!is_pcdn_url("https://upos-sz-mirrorhwo1.bilivideo.com/upgcxcode/a.m4s"));
        // 非标准端口即边缘节点：8082 / 4483 是 PCDN 常用端口
        assert!(is_pcdn_url("https://x.bilivideo.cn:8082/b.m4s"));
        assert!(is_pcdn_url("https://cn-jsnj-fx-02-02.bilivideo.com:4483/a.m4s"));
        assert!(!is_pcdn_url("https://upos-sz-mirrorhwo1.bilivideo.com:443/upgcxcode/a.m4s"));
        assert!(!is_pcdn_url("https://example.org:8443/video.mp4"));
        assert!(!is_pcdn_url("https://example.org/video.mp4?os=bcache"));

        let pm = ProxyManager::new(ProxyMode::Manual, "127.0.0.1:7897");
        assert_eq!(pm.active_proxy_for("https://www.youtube.com/watch?v=1").as_deref(), Some("http://127.0.0.1:7897"));
        assert_eq!(pm.active_proxy_for("https://cn-jsnj-fx-02-02.bilivideo.com/a.m4s"), None);
        assert_eq!(pm.active_proxy_for("https://example.org:8443/video.mp4").as_deref(), Some("http://127.0.0.1:7897"));
    }

    #[test]
    fn proxy_credentials_are_redacted_in_description() {
        assert_eq!(
            redact_proxy_url("http://user:secret@127.0.0.1:7897"),
            "http://127.0.0.1:7897"
        );
        let pm = ProxyManager::new(ProxyMode::Manual, "http://user:secret@127.0.0.1:7897");
        let desc = pm.describe_cached();
        assert!(!desc.contains("secret"));
        assert!(!desc.contains("user:"));
        assert!(desc.contains("127.0.0.1:7897"));
    }

    #[test]
    fn parse_wininet_variants() {
        assert_eq!(
            parse_wininet_proxy_server("127.0.0.1:7897").as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            parse_wininet_proxy_server("http=127.0.0.1:8080;https=127.0.0.1:7897").as_deref(),
            Some("http://127.0.0.1:7897")
        );
    }
}
