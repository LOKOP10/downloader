//! 域名、站点识别与域名边界匹配。
use url::Url;

pub const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

pub const MOBILE_USER_AGENT: &str =
    "Mozilla/5.0 (iPhone; CPU iPhone OS 16_6 like Mac OS X) \
     AppleWebKit/605.1.15 (KHTML, like Gecko) Version/16.6 Mobile/15E148 Safari/604.1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Platform {
    Douyin,
    X,
    Instagram,
    Bilibili,
    Xiaohongshu,
    Pornhub,
    Hanime1,
    Youtube,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformCapabilities {
    pub open_label: &'static str,
}

impl Platform {
    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Douyin => "douyin",
            Platform::X => "x",
            Platform::Instagram => "instagram",
            Platform::Bilibili => "bilibili",
            Platform::Xiaohongshu => "xiaohongshu",
            Platform::Pornhub => "pornhub",
            Platform::Hanime1 => "hanime1",
            Platform::Youtube => "youtube",
        }
    }

    pub fn capabilities(self) -> PlatformCapabilities {
        match self {
            Platform::Youtube => PlatformCapabilities {
                open_label: "观看",
            },
            _ => PlatformCapabilities {
                open_label: "分享",
            },
        }
    }

    pub fn referer(self) -> &'static str {
        match self {
            Platform::X => "https://x.com/",
            Platform::Instagram => "https://www.instagram.com/",
            Platform::Bilibili => "https://www.bilibili.com/",
            Platform::Xiaohongshu => "https://www.xiaohongshu.com/",
            Platform::Pornhub => "https://www.pornhub.com/",
            Platform::Hanime1 => "https://hanime1.me/",
            Platform::Youtube => "https://www.youtube.com/",
            Platform::Douyin => "https://www.douyin.com/",
        }
    }

    pub fn needs_cookie_for_cdn(self) -> bool {
        matches!(self, Platform::Instagram | Platform::Bilibili)
    }

    pub fn hosts(self) -> &'static [&'static str] {
        match self {
            Platform::Douyin => &["douyin.com", "iesdouyin.com", "douyinvod.com", "douyinpic.com"],
            Platform::X => &["twimg.com", "x.com", "twitter.com", "t.co"],
            Platform::Instagram => &["instagram", "cdninstagram", "fbcdn"],
            Platform::Bilibili => &["bilibili", "bilivideo", "hdslb", "akamaized", "b23.tv"],
            Platform::Xiaohongshu => &["xhscdn", "xiaohongshu", "xhslink"],
            Platform::Pornhub => &["pornhub.com", "phncdn.com"],
            Platform::Hanime1 => &["hanime1.me", "hembed.com"],
            Platform::Youtube => &[
                "youtube.com",
                "youtu.be",
                "youtube-nocookie.com",
                "googlevideo.com",
            ],
        }
    }
}

const ALL_PLATFORMS: [Platform; 8] = [
    Platform::Douyin,
    Platform::X,
    Platform::Instagram,
    Platform::Bilibili,
    Platform::Xiaohongshu,
    Platform::Pornhub,
    Platform::Hanime1,
    Platform::Youtube,
];

const OFFICIAL_TLDS: [&str; 7] = ["com", "cn", "tv", "me", "net", "org", "vip"];

#[inline]
fn authority_slice(raw_url: &str) -> &str {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return "";
    }
    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    without_scheme
        .split(['/', '\\', '?', '#'])
        .next()
        .unwrap_or("")
}

#[inline]
fn host_from_authority(authority: &str) -> &str {
    let host_port = authority.rsplit('@').next().unwrap_or("");
    if host_port.starts_with('[') {
        if let Some(end) = host_port.find(']') {
            return &host_port[..=end];
        }
    }
    host_port.split(':').next().unwrap_or("")
}

/// 零分配提取 URL 主机名切片（若含端口或 userinfo 则剥离；不创建堆字符串）。
#[inline]
pub fn host_slice(raw_url: &str) -> &str {
    host_from_authority(authority_slice(raw_url))
}

/// 提取 URL 主机名（小写、去掉 userinfo 与端口）。
pub fn host_of(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    if let Ok(parsed) = Url::parse(&candidate) {
        if let Some(host) = parsed.host_str() {
            return host.trim_end_matches('.').to_ascii_lowercase();
        }
    }
    String::new()
}

/// 零堆分配域名标签边界匹配（防 `douyin.com.evil.cn`、`evilbilibili.com` 类钓鱼域泄露 Cookie）。
#[inline]
pub fn host_is(host: &str, keyword: &str) -> bool {
    let h = host.trim();
    let kw = keyword.trim().trim_matches('.');
    if h.is_empty() || kw.is_empty() {
        return false;
    }
    if h.eq_ignore_ascii_case(kw) {
        return true;
    }
    if kw.contains('.') {
        return h.len() > kw.len()
            && h.as_bytes()[h.len() - kw.len() - 1] == b'.'
            && h[h.len() - kw.len()..].eq_ignore_ascii_case(kw);
    }
    let bytes = h.as_bytes();
    // 找最后一段 TLD
    let Some(last_dot) = bytes.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    let tld = &h[last_dot + 1..];
    if !OFFICIAL_TLDS.iter().any(|&t| t.eq_ignore_ascii_case(tld)) {
        return false;
    }
    // 取紧邻 TLD 前的标签，必须完整相等。旧实现允许标签后缀匹配，
    // 会把 evilxiaohongshu.com、evilbilibili.com 这类域名误判为官方站点。
    let before_tld = &h[..last_dot];
    let label = before_tld.rsplit('.').next().unwrap_or("");
    label.eq_ignore_ascii_case(kw)
}

pub fn host_matches(raw_url: &str, keywords: &[&str]) -> bool {
    let host = host_of(raw_url);
    keywords.iter().any(|k| host_is(&host, k))
}

pub fn platform_of_host(raw_url: &str) -> Option<Platform> {
    let host = host_of(raw_url);
    if host.is_empty() {
        return None;
    }
    ALL_PLATFORMS
        .into_iter()
        .find(|p| p.hosts().iter().any(|kw| host_is(&host, kw)))
}

pub fn platform_of_source(source: &str) -> Option<Platform> {
    let src = source.trim().to_ascii_lowercase();
    match src.as_str() {
        "douyin" => Some(Platform::Douyin),
        "x" => Some(Platform::X),
        "instagram" | "ins" | "ig" => Some(Platform::Instagram),
        "bilibili" | "bili" => Some(Platform::Bilibili),
        "xiaohongshu" | "xhs" | "redbook" => Some(Platform::Xiaohongshu),
        "pornhub" | "ph" => Some(Platform::Pornhub),
        "hanime1" | "hanime" | "hanime1.me" | "hanime1me" => Some(Platform::Hanime1),
        "youtube" | "yt" => Some(Platform::Youtube),
        _ => None,
    }
}

pub fn platform_of(raw_url: &str, source: &str) -> Option<Platform> {
    platform_of_source(source).or_else(|| platform_of_host(raw_url))
}

pub fn needs_cookie_for_url(raw_url: &str) -> bool {
    platform_of_host(raw_url).is_some_and(Platform::needs_cookie_for_cdn)
}

pub fn needs_cookie_for_source(source: &str) -> bool {
    platform_of_source(source).is_some_and(Platform::needs_cookie_for_cdn)
}

pub fn referer_for(raw_url: &str) -> &'static str {
    platform_of_host(raw_url)
        .map(Platform::referer)
        .unwrap_or("https://www.douyin.com/")
}

pub fn capabilities_for(source: &str) -> PlatformCapabilities {
    platform_of_source(source)
        .map(Platform::capabilities)
        .unwrap_or(PlatformCapabilities {
            open_label: "分享",
        })
}

/// 从分享文案里零正则字节扫描首个 `http://` 或 `https://` 链接并裁去末尾中文/英文标点。
#[inline]
pub fn extract_first_url_slice(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    if bytes.len() < 8 {
        return None;
    }
    let mut i = 0usize;
    while i + 7 <= bytes.len() {
        if (bytes[i] | 32) == b'h'
            && (bytes[i + 1] | 32) == b't'
            && (bytes[i + 2] | 32) == b't'
            && (bytes[i + 3] | 32) == b'p'
        {
            let rest = &bytes[i + 4..];
            let scheme_len = if rest.starts_with(b"://") {
                7
            } else if rest.len() >= 4
                && (rest[0] | 32) == b's'
                && rest[1..4] == *b"://"
            {
                8
            } else {
                0
            };
            if scheme_len > 0 {
                let slice = &text[i..];
                let end = slice
                    .find(|c: char| c.is_whitespace() || matches!(c, '，' | '。' | '；' | '"' | '\''))
                    .unwrap_or(slice.len());
                let cleaned = slice[..end].trim_end_matches(['。', '.', ',', ';']);
                return (cleaned.len() > scheme_len).then_some(cleaned);
            }
        }
        i += 1;
    }
    None
}

pub fn extract_first_url(text: &str) -> Option<String> {
    extract_first_url_slice(text).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_names_round_trip() {
        for platform in ALL_PLATFORMS {
            assert_eq!(platform_of_source(platform.as_str()), Some(platform));
        }
    }

    #[test]
    fn host_boundary_blocks_phishing() {
        assert!(host_is("www.douyin.com", "douyin.com"));
        assert!(host_is("v11-weba.douyinvod.com", "douyinvod.com"));
        assert!(!host_is("douyin.com.evil.cn", "douyin.com"));
        assert!(host_is("scontent.cdninstagram.com", "cdninstagram"));
        assert!(!host_is("instagram.com.evil.cn", "instagram"));
        assert!(!host_is("evilbilibili.com", "bilibili"));
        assert!(!host_is("myxiaohongshu.com", "xiaohongshu"));
        assert!(!host_is("a.evilxiaohongshu.com", "xiaohongshu"));
        assert!(!host_is("a.evilbilibili.com", "bilibili"));
        assert!(!host_is("evilcdninstagram.com", "cdninstagram"));
        assert_eq!(
            platform_of_host("https://www.xiaohongshu.com/explore/65a1b2c3d4e5f60708090a1b"),
            Some(Platform::Xiaohongshu)
        );
        assert_eq!(
            platform_of_host("https://scontent.cdninstagram.com/v/a.mp4"),
            Some(Platform::Instagram)
        );
        assert_eq!(platform_of_host("https://a.evilxiaohongshu.com/explore/1"), None);
        assert_eq!(
            platform_of_host(
                "https://evil.example\\@www.xiaohongshu.com/explore/65a1b2c3d4e5f60708090a1b"
            ),
            None
        );
        assert_eq!(
            host_of(
                "https://evil.example\\@www.xiaohongshu.com/explore/65a1b2c3d4e5f60708090a1b"
            ),
            "evil.example"
        );
    }

    #[test]
    fn extract_url_strips_trailing_punctuation() {
        let s = "4.10 复制此链接 https://v.douyin.com/rGSuBvJJtOk/。打开Dou音";
        assert_eq!(
            extract_first_url(s).as_deref(),
            Some("https://v.douyin.com/rGSuBvJJtOk/")
        );
    }

    #[test]
    fn chinese_semicolon_ends_a_shared_url() {
        let link = "https://www.xiaohongshu.com/explore/123?xsec_source=";
        let text = format!("{link}；https://www.youtube.com/watch?v=1abc_def-GH");
        assert_eq!(extract_first_url_slice(&text), Some(link));
    }

    #[test]
    fn referer_and_cookie_rules_match_expected_hosts() {
        assert_eq!(
            referer_for("https://upos-sz-mirrorcos.bilivideo.com/x.m4s"),
            "https://www.bilibili.com/"
        );
        assert!(needs_cookie_for_url("https://upos-sz-mirrorcos.bilivideo.com/x.m4s"));
        assert!(!needs_cookie_for_url("https://v11-weba.douyinvod.com/x.mp4"));
    }
}
