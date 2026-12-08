//! Windows 系统代理探测、手动/直连切换与本地回环白名单（对齐 Python `proxy.py`）。
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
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
const PROBE_TIMEOUT: Duration = Duration::from_millis(400);

impl Default for ProxyManager {
    fn default() -> Self {
        Self::new(ProxyMode::System, "")
    }
}

impl ProxyManager {
    pub fn new(mode: ProxyMode, manual: &str) -> Self {
        Self {
            inner: Arc::new(RwLock::new(ProxyState {
                mode,
                manual: manual.to_string(),
                cache: None,
            })),
        }
    }

    pub fn configure(&self, mode: ProxyMode, manual: &str) {
        let mut g = self.inner.write().expect("proxy lock poisoned");
        g.mode = mode;
        g.manual = manual.to_string();
        g.cache = None;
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

    /// 返回当前生效的代理 URL（例如 `http://127.0.0.1:7897`），直连或不可达返回 `None`。
    pub fn active_proxy_for(&self, target_url: &str) -> Option<String> {
        if is_loopback(target_url) {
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
                if let Some(c) = cached {
                    if c.checked_at.elapsed() < SYSTEM_TTL {
                        return c.url;
                    }
                }
                let probed = read_windows_system_proxy().filter(|u| probe_reachable(u));
                let mut g = self.inner.write().expect("proxy lock poisoned");
                g.cache = Some(SystemCache {
                    url: probed.clone(),
                    checked_at: Instant::now(),
                });
                probed
            }
        }
    }

    pub fn describe(&self) -> (String, Option<String>) {
        let mode = self.mode();
        let active = self.active_proxy();
        let desc = match (mode, &active) {
            (ProxyMode::Off, _) => "直连（已关闭代理）".to_string(),
            (ProxyMode::Manual, Some(u)) => format!("手动代理：{u}"),
            (ProxyMode::Manual, None) => "手动代理：地址无效，按直连处理".to_string(),
            (ProxyMode::System, Some(u)) => format!("跟随系统：{u}"),
            (ProxyMode::System, None) => {
                "跟随系统：未检测到可用代理（未设置或端口不通），按直连处理".to_string()
            }
        };
        (desc, active)
    }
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
    host == "localhost"
        || host == "127.0.0.1"
        || host == "::1"
        || host == "[::1]"
        || host == "0.0.0.0"
        || host.starts_with("127.")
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
    fn loopback_never_uses_proxy() {
        assert!(is_loopback("http://127.0.0.1:54321/media?id=1"));
        assert!(is_loopback("http://localhost:8080/a"));
        assert!(!is_loopback("https://www.youtube.com/watch?v=1"));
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
