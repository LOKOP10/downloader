//! 只读公开网页。章节和图片必须由页面明确列出，不推测图片地址和页序。
use crate::other_sites::{html_unescape, try_parse_jm};
use crate::{check_cloudflare_page, check_http_block, parse_block_reason, ParseBlockReason};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use url::Url;
use vdl_core::domain::{extract_first_url_slice, host_is, Platform};
use vdl_core::http_pool::HttpPool;
use vdl_core::models::VideoInfo;

const MAX_HTML: usize = 2 * 1024 * 1024;
pub const MAX_IMAGE: usize = 24 * 1024 * 1024;
const MAX_PAGES: usize = 5000;
const NO_PAGES: &str = "公开网页未提供完整、有序的静态原图，无法预览或下载";
const BAD_ID: &str = "请使用禁漫公开作品链接或有效车号";

fn public_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some_and(|h| host_is(h, "18comic.vip"))
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

fn identifiers(raw: &str) -> Result<(&'static str, String), String> {
    let (kind, id) = if let Some(tail) = raw.trim().strip_prefix("jmcomic://") {
        let (kind, id) = tail.split_once('/').ok_or(BAD_ID)?;
        (
            match kind {
                "photo" => "photo",
                "album" => "album",
                _ => return Err(BAD_ID.into()),
            },
            id.to_string(),
        )
    } else if let Some(link) = extract_first_url_slice(raw) {
        let url = Url::parse(link).map_err(|_| BAD_ID)?;
        if !public_url(&url) || !matches!(url.host_str(), Some("18comic.vip" | "www.18comic.vip")) {
            return Err(BAD_ID.into());
        }
        let mut parts = url.path_segments().ok_or(BAD_ID)?;
        let kind = match parts.next() {
            Some("photo") => "photo",
            Some("album") => "album",
            _ => return Err(BAD_ID.into()),
        };
        (kind, parts.next().ok_or(BAD_ID)?.to_owned())
    } else {
        if raw.contains("://") || raw.contains('/') {
            return Err(BAD_ID.into());
        }
        try_parse_jm(raw).ok_or(BAD_ID)?
    };
    if !(2..=10).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_digit()) || id.starts_with('0') {
        return Err(BAD_ID.into());
    }
    Ok((kind, id))
}

pub fn spec(text: &str) -> Result<String, String> {
    let (kind, id) = identifiers(text)?;
    Ok(format!("jmcomic://{kind}/{id}"))
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct Picture {
    url: Url,
    pub extension: &'static str,
}

impl Picture {
    fn from_src(base: &Url, src: &str) -> Option<Self> {
        if src.is_empty() || src.len() > 2048 {
            return None;
        }
        let url = base.join(src).ok()?;
        if !public_url(&url) || url.query().is_some() || url.fragment().is_some() {
            return None;
        }
        let path = url.path().to_ascii_lowercase();
        if [
            "placeholder",
            "loading",
            "blank.",
            "logo.",
            "default.",
            "noimage",
            "thumbnail",
            "/thumb/",
            "/ads/",
        ]
        .iter()
        .any(|s| path.contains(s))
        {
            return None;
        }
        let extension = match path.rsplit_once('.')?.1 {
            "jpg" | "jpeg" => "jpg",
            "png" => "png",
            "webp" => "webp",
            _ => return None,
        };
        Some(Self { url, extension })
    }

    pub fn cache_name(&self) -> String {
        format!(
            "jm_public_{:x}.{}",
            Sha256::digest(self.url.as_str()),
            self.extension
        )
    }

    pub async fn fetch(&self, pool: &HttpPool) -> Result<Vec<u8>, String> {
        let mime = match self.extension {
            "jpg" => "image/jpeg",
            "png" => "image/png",
            _ => "image/webp",
        };
        request(pool, &self.url, Some(mime)).await
    }
}

fn check_page(html: &str) -> Result<(), String> {
    check_cloudflare_page(html, Platform::Jmcomic)?;
    let lower = html.to_ascii_lowercase();
    for (reason, terms, message) in [
        (
            ParseBlockReason::RateLimited,
            &[
                "too many requests",
                "請求過於頻繁",
                "请求过于频繁",
                "访问过于频繁",
            ][..],
            "站点限制访问频率",
        ),
        (
            ParseBlockReason::VerificationRequired,
            &[
                "人機驗證",
                "人机验证",
                "安全驗證",
                "安全验证",
                "verify you are human",
                "challenge-form",
            ],
            "站点要求验证",
        ),
        (
            ParseBlockReason::LoginRequired,
            &[
                "請先登入",
                "请先登录",
                "登入後才能",
                "登录后才能",
                "login required",
                "<title>登入",
                "<title>登录",
                "<title>login",
            ],
            "站点要求登录",
        ),
        (
            ParseBlockReason::AccessDenied,
            &[
                "access denied",
                "拒絕訪問",
                "拒绝访问",
                "無權查看",
                "无权查看",
                "僅限會員",
                "仅限会员",
            ],
            "站点拒绝访问",
        ),
    ] {
        if terms.iter().any(|word| lower.contains(word)) {
            return Err(reason.error(message));
        }
    }
    Ok(())
}

// 预览、列表与队列共用一条串行请求通道。受限后，已经排队的读取也直接停止。
#[derive(Default)]
struct RequestGate {
    finished: Option<Instant>,
    blocked: Option<String>,
}

async fn request(pool: &HttpPool, url: &Url, image_mime: Option<&str>) -> Result<Vec<u8>, String> {
    static GATE: LazyLock<Mutex<RequestGate>> = LazyLock::new(Mutex::default);
    let mut gate = GATE.lock().await;
    if let Some(end) = gate.finished {
        if let Some(error) = &gate.blocked {
            if end.elapsed() < Duration::from_secs(300) {
                return Err(error.clone());
            }
        }
        tokio::time::sleep(Duration::from_millis(750).saturating_sub(end.elapsed())).await;
    }
    let result = read_public(pool, url, image_mime).await;
    gate.finished = Some(Instant::now());
    gate.blocked = result
        .as_ref()
        .err()
        .filter(|e| parse_block_reason(e).is_some())
        .cloned();
    result
}

async fn read_public(pool: &HttpPool, url: &Url, image_mime: Option<&str>) -> Result<Vec<u8>, String> {
    // 每次只读一个明确的公开地址，不携带其他请求的会话、不跟随重定向。
    let client = pool
        .isolated_fork()
        .no_redirect_client_for(url.as_str())
        .map_err(|_| "无法创建公开网页连接")?;
    let mut response = client
        .get(url.clone())
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "读取公开网页超时"
            } else {
                "无法连接公开网页"
            }
        })?;
    check_http_block(&response, Platform::Jmcomic)?;
    let status = response.status();
    if status.is_redirection() {
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if location.contains("login") {
            return Err(ParseBlockReason::LoginRequired.error("禁漫要求登录"));
        }
        if location.contains("captcha") || location.contains("challenge") {
            return Err(ParseBlockReason::VerificationRequired.error("禁漫要求验证"));
        }
        return Err(ParseBlockReason::AccessDenied.error("禁漫公开地址返回重定向，已停止"));
    }
    if status != reqwest::StatusCode::OK || response.headers().contains_key(reqwest::header::CONTENT_RANGE) {
        return Err(format!("无法完整读取禁漫公开内容（HTTP {status}）"));
    }
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let html = matches!(mime.as_str(), "text/html" | "application/xhtml+xml");
    if !html && image_mime != Some(mime.as_str()) {
        return Err("站点未返回预期的公开网页或图片".into());
    }
    let limit = if html { MAX_HTML } else { MAX_IMAGE };
    let expected = response.content_length();
    if expected.is_some_and(|n| n > limit as u64) {
        return Err("公开内容过大，已停止".into());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "读取公开内容中断")? {
        if chunk.len() > limit - body.len() {
            return Err("公开内容过大，已停止".into());
        }
        body.extend_from_slice(&chunk);
    }
    if body.is_empty() || expected.is_some_and(|n| n != body.len() as u64) {
        return Err("公开内容为空或不完整".into());
    }
    if html {
        check_page(std::str::from_utf8(&body).map_err(|_| "公开网页编码无效")?)?;
        if image_mime.is_some() {
            return Err(ParseBlockReason::AccessDenied.error("图片地址返回网页，已停止"));
        }
    }
    Ok(body)
}

pub struct Book {
    pub info: VideoInfo,
    pub session_id: String,
    pub cover: Option<Picture>,
    pub page_count: Option<usize>,
    chapters: Result<Vec<Chapter>, String>,
}

pub struct Chapter {
    pub title: String,
    source: ChapterSource,
}

enum ChapterSource {
    Direct(Arc<[Picture]>),
    Link(String),
}

impl Book {
    pub fn chapters(&self) -> Result<&[Chapter], String> {
        self.chapters.as_deref().map_err(Clone::clone)
    }

    pub async fn pages(&self, pool: &HttpPool, index: usize) -> Result<Arc<[Picture]>, String> {
        let chapter = self.chapters()?.get(index).ok_or("章节序号超出范围")?;
        match &chapter.source {
            ChapterSource::Direct(pages) => Ok(pages.clone()),
            ChapterSource::Link(link) => {
                let child = open(pool, link).await?;
                let [Chapter {
                    source: ChapterSource::Direct(pages),
                    ..
                }] = child.chapters()?
                else {
                    return Err(NO_PAGES.into());
                };
                Ok(pages.clone())
            }
        }
    }

    // 下载前先对齐各话目录和整本声明的页数，任意一话缺页时不发起图片请求。
    pub async fn download_pages(&self, pool: &HttpPool) -> Result<Vec<Picture>, String> {
        let mut pages = Vec::new();
        let mut seen = HashSet::new();
        for index in 0..self.chapters()?.len() {
            let chapter = self.pages(pool, index).await?;
            if pages.len() + chapter.len() > self.page_count.unwrap_or(MAX_PAGES)
                || chapter.iter().any(|p| !seen.insert(p.clone()))
            {
                return Err("漫画页数超限或出现重复图片，已停止".into());
            }
            pages.extend_from_slice(&chapter);
        }
        if pages.is_empty() || self.page_count.is_some_and(|n| n != pages.len()) {
            return Err("章节页数与整本页数不符，已停止".into());
        }
        Ok(pages)
    }
}

// 避免打开预览、取封面、逐页阅读和下载时反复抓取同一个公开网页。
type Books = VecDeque<(Instant, Arc<Book>)>;
static BOOKS: Mutex<Books> = Mutex::const_new(VecDeque::new());
const CACHE_FOR: Duration = Duration::from_secs(600);

fn cached_book(books: &mut Books, matches: impl Fn(&Book) -> bool) -> Option<Arc<Book>> {
    books.retain(|(t, _)| t.elapsed() < CACHE_FOR);
    let index = books.iter().position(|(_, book)| matches(book))?;
    let (_, book) = books.remove(index)?;
    books.push_back((Instant::now(), book.clone()));
    Some(book)
}

pub async fn session(id: &str) -> Result<Arc<Book>, String> {
    let mut books = BOOKS.lock().await;
    cached_book(&mut books, |book| book.session_id == id)
        .ok_or_else(|| "漫画预览已过期，请重新打开".to_owned())
}

pub async fn open(pool: &HttpPool, text: &str) -> Result<Arc<Book>, String> {
    let (kind, id) = identifiers(text)?;
    let spec = format!("jmcomic://{kind}/{id}");
    let mut books = BOOKS.lock().await;
    if let Some(book) = cached_book(&mut books, |book| book.info.play_url == spec) {
        return Ok(book);
    }
    let url = Url::parse(&format!("{}{kind}/{id}", Platform::Jmcomic.referer())).map_err(|_| BAD_ID)?;
    let body = request(pool, &url, None).await?;
    let html = std::str::from_utf8(&body).map_err(|_| "公开网页编码无效")?;
    let book = Arc::new(parse_document(&url, html)?);
    if books.len() >= 16 {
        books.pop_front();
    }
    books.push_back((Instant::now(), book.clone()));
    Ok(book)
}

pub async fn parse(pool: &HttpPool, text: &str) -> Result<VideoInfo, String> {
    Ok(open(pool, text).await?.info.clone())
}

// 只识别页面直接声明的元素和属性，不读取脚本内的变量或拼凑资源链接。
static NON_CONTENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?is)<!--.*?-->|<script\b.*?</script\s*>|<style\b.*?</style\s*>",
        r"|<template\b.*?</template\s*>|<noscript\b.*?</noscript\s*>|<textarea\b.*?</textarea\s*>",
    ))
    .unwrap()
});
static TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<(meta|link|img|a|div|main|section|article|body)\b((?:[^<>"']|"[^"]*"|'[^']*')*)>"#)
        .unwrap()
});
static ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)\s+([a-z_:][a-z0-9_:.-]*)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'<>`=]+)))?"#).unwrap()
});
static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<h1\b[^>]*>([^<>]+)</h1>").unwrap());
static PAGE_LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:第\s*([0-9]+)\s*[頁页]|page\s+([0-9]+))$").unwrap());

#[derive(Default)]
struct PageList {
    page_count: Option<usize>,
    chapter_count: Option<usize>,
    images: Vec<Picture>,
    links: Vec<Chapter>,
    seen: HashSet<String>,
    invalid: bool,
}

impl PageList {
    fn count(&mut self, chapters: bool, value: &str) {
        let (slot, limit) = if chapters {
            (&mut self.chapter_count, 100)
        } else {
            (&mut self.page_count, MAX_PAGES)
        };
        let Some(n) = value
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=limit).contains(n))
        else {
            self.invalid = true;
            return;
        };
        if slot.replace(n).is_some_and(|old| old != n) {
            self.invalid = true;
        }
    }

    fn image(&mut self, base: &Url, attrs: &HashMap<String, String>) {
        let label = attrs.get("alt").and_then(|alt| PAGE_LABEL.captures(alt.trim()));
        let label_no = label
            .as_ref()
            .and_then(|c| c.get(1).or_else(|| c.get(2)))
            .map(|m| m.as_str());
        let numbers = [
            attrs.get("data-page").map(String::as_str),
            attrs.get("data-page-number").map(String::as_str),
            label_no,
        ];
        if numbers.iter().all(Option::is_none) {
            return;
        }
        let expected = self.images.len() + 1;
        if expected > MAX_PAGES
            || numbers
                .into_iter()
                .flatten()
                .any(|v| v.parse::<usize>() != Ok(expected))
            || attrs.get("class").is_some_and(|class| {
                class
                    .split_whitespace()
                    .any(|name| matches!(name, "hidden" | "d-none" | "lazyload"))
            })
            || attrs.keys().any(|k| {
                k.starts_with("on")
                    || matches!(
                        k.as_str(),
                        "srcset"
                            | "data-src"
                            | "data-srcset"
                            | "data-original"
                            | "style"
                            | "hidden"
                            | "aria-hidden"
                    )
            })
        {
            self.invalid = true;
            return;
        }
        let Some(picture) = attrs.get("src").and_then(|s| Picture::from_src(base, s)) else {
            self.invalid = true;
            return;
        };
        // 短数字文件名与显式页码冲突时不猜测顺序。
        let file_no = picture
            .url
            .path()
            .rsplit('/')
            .next()
            .and_then(|s| s.split_once('.'))
            .filter(|(n, _)| n.len() <= 5)
            .and_then(|(n, _)| n.parse::<usize>().ok());
        if file_no.is_some_and(|n| n != expected) || !self.seen.insert(picture.url.to_string()) {
            self.invalid = true;
            return;
        }
        self.images.push(picture);
    }

    fn chapter(&mut self, base: &Url, attrs: &HashMap<String, String>) {
        let Some(index) = attrs.get("data-chapter") else {
            return;
        };
        let expected = self.links.len() + 1;
        let Some(link) = attrs.get("href").and_then(|href| base.join(href).ok()) else {
            self.invalid = true;
            return;
        };
        let Ok(("photo", id)) = identifiers(link.as_str()) else {
            self.invalid = true;
            return;
        };
        if expected > 100
            || index.parse::<usize>() != Ok(expected)
            || !self.seen.insert(id.clone())
            || link.query().is_some()
            || link.fragment().is_some()
            || link.path().trim_end_matches('/') != format!("/photo/{id}")
        {
            self.invalid = true;
            return;
        }
        let title = attrs
            .get("title")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("第 {expected} 话"));
        self.links.push(Chapter {
            title,
            source: ChapterSource::Link(format!("jmcomic://photo/{id}")),
        });
    }

    fn finish(self, kind: &str, title: &str) -> Result<Vec<Chapter>, String> {
        if !self.invalid {
            if !self.images.is_empty()
                && self.links.is_empty()
                && self.chapter_count.unwrap_or(1) == 1
                && self.page_count == Some(self.images.len())
            {
                return Ok(vec![Chapter {
                    title: title.to_string(),
                    source: ChapterSource::Direct(self.images.into()),
                }]);
            }
            if kind == "album"
                && self.images.is_empty()
                && !self.links.is_empty()
                && self.chapter_count == Some(self.links.len())
            {
                return Ok(self.links);
            }
        }
        Err(NO_PAGES.into())
    }
}

fn parse_document(base: &Url, html: &str) -> Result<Book, String> {
    let (kind, id) = identifiers(base.as_str())?;
    let mut meta = HashMap::new();
    let mut list = PageList::default();
    let lower = html.to_ascii_lowercase();
    // 即使网页中还留有 img，也不能将需重绘或重新拼接的图片当作可阅读的原页。
    list.invalid = [
        "<canvas",
        "<base ",
        "<picture",
        "scramble",
        "drawimage",
        "decrypt",
        "obfuscat",
        "transform:",
        "<iframe",
    ]
    .iter()
    .any(|s| lower.contains(s));
    let visible = NON_CONTENT.replace_all(html, " ");
    let remaining = visible.to_ascii_lowercase();
    if ["<script", "<template", "<noscript", "<textarea", "<!--"]
        .iter()
        .any(|s| remaining.contains(s))
    {
        return Err("漫画公开网页结构不完整，已停止".into());
    }
    for tag in TAG.captures_iter(&visible) {
        let mut attrs = HashMap::new();
        for pair in ATTR.captures_iter(&tag[2]) {
            let key = pair[1].to_ascii_lowercase();
            let raw = (2..=4)
                .find_map(|i| pair.get(i))
                .map(|v| v.as_str())
                .unwrap_or("");
            let value = html_unescape(raw.trim());
            if attrs.insert(key, value).is_some() {
                list.invalid = true;
            }
        }
        if let Some(value) = attrs.get("data-page-count") {
            list.count(false, value);
        }
        if let Some(value) = attrs.get("data-chapter-count") {
            list.count(true, value);
        }
        match tag[1].to_ascii_lowercase().as_str() {
            "meta" => {
                let Some(name) = attrs
                    .get("property")
                    .or_else(|| attrs.get("name"))
                    .or_else(|| attrs.get("itemprop"))
                else {
                    continue;
                };
                let Some(value) = attrs.get("content").filter(|s| !s.is_empty()) else {
                    continue;
                };
                let key = name.to_ascii_lowercase();
                match key.as_str() {
                    "page-count" | "numberofpages" | "book:page_count" => list.count(false, value),
                    "chapter-count" => list.count(true, value),
                    "og:url" => check_identity(base, value)?,
                    _ => (),
                }
                meta.entry(key).or_insert_with(|| value.clone());
            }
            "link"
                if attrs
                    .get("rel")
                    .is_some_and(|s| s.eq_ignore_ascii_case("canonical")) =>
            {
                if let Some(href) = attrs.get("href") {
                    check_identity(base, href)?;
                }
            }
            "img" => list.image(base, &attrs),
            "a" => list.chapter(base, &attrs),
            _ => (),
        }
    }
    let title = meta
        .remove("og:title")
        .or_else(|| HEADING.captures(&visible).map(|c| html_unescape(c[1].trim())))
        .filter(|s| !s.is_empty() && s.len() <= 4096)
        .ok_or("禁漫公开页未提供作品标题，无法识别作品")?;
    let author = meta
        .remove("author")
        .or_else(|| meta.remove("book:author"))
        .unwrap_or_default();
    let cover = meta.get("og:image").and_then(|s| Picture::from_src(base, s));
    let page_count = list.page_count;
    let chapter_count = list.chapter_count;
    let chapters = list.finish(kind, &title);
    let mut extra = HashMap::from([
        ("kind".to_owned(), kind.to_owned()),
        ("id".to_owned(), id.clone()),
    ]);
    if let Some(n) = page_count {
        extra.insert("pages".into(), n.to_string());
    }
    if let Some(n) = chapter_count.or_else(|| chapters.as_ref().ok().map(Vec::len)) {
        extra.insert("chapters".into(), n.to_string());
    }
    if let Err(e) = &chapters {
        extra.insert("unavailable".into(), e.clone());
    }
    let cover_url = match (&cover, kind) {
        (None, _) => String::new(),
        (Some(_), "photo") => format!("jmcover://photo/{id}"),
        (Some(_), _) => format!("jmcover://{id}"),
    };
    let music_title = meta
        .get("keywords")
        .map(|s| {
            s.split([',', '，'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(6)
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .unwrap_or_default();
    let info = VideoInfo {
        aweme_id: id.clone(),
        title,
        author_uid: author.clone(),
        author,
        cover_url,
        play_url: format!("jmcomic://{kind}/{id}"),
        source: "jmcomic".into(),
        is_image: true,
        music_title,
        extra,
        ..Default::default()
    };
    let session_id = format!("{kind}-{id}-{:x}", Sha256::digest(html.as_bytes()));
    Ok(Book {
        info,
        session_id,
        cover,
        page_count,
        chapters,
    })
}

fn check_identity(base: &Url, href: &str) -> Result<(), String> {
    let url = base.join(href).map_err(|_| BAD_ID)?;
    if identifiers(url.as_str())? != identifiers(base.as_str())? {
        return Err("漫画网页与所选作品不符，已停止".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vdl_core::proxy::{ProxyManager, ProxyMode};

    fn document(source: &str) -> Result<Book, String> {
        let url = Url::parse("https://18comic.vip/album/123").unwrap();
        parse_document(
            &url,
            &format!(r#"<meta property="og:title" content="样例 &amp; 目录">{source}"#),
        )
    }

    #[test]
    fn only_public_ids_and_pages() {
        assert_eq!(spec("车号 JM123").unwrap(), "jmcomic://album/123");
        assert_eq!(
            spec("https://18comic.vip/photo/456").unwrap(),
            "jmcomic://photo/456"
        );
        assert_eq!(spec("jmcomic://photo/456").unwrap(), "jmcomic://photo/456");
        for invalid in [
            "https://example.com/photo/123",
            "https://18comic.vip.example.com/album/123",
            "https://18comic.vip:1000/album/123",
            "https://18comic.vip/api/album/123",
            "jmcomic://album/12/x",
            "jmcomic://photo/-2",
            "JM1234567890123",
        ] {
            assert!(spec(invalid).is_err(), "{invalid}");
        }
        assert!(document(r#"<link rel="canonical" href="/album/456">"#).is_err());
    }

    #[tokio::test]
    async fn direct_images_in_declared_order_only() {
        let book = document(
            r#"<meta content="画师" name="author"><meta property="og:image" content="/c.jpg">
            <meta itemprop="numberOfPages" content="2"><img src="/ad.jpg">
            <img data-page="1" src="/first.png"><img src="/second.webp" alt="第 2 页">"#,
        )
        .unwrap();
        assert_eq!(book.info.title, "样例 & 目录");
        assert_eq!(book.info.author, "画师");
        assert_eq!(book.info.cover_url, "jmcover://123");
        assert_eq!(book.info.extra["pages"], "2");
        assert!(book.info.image_urls.is_empty());
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        let pages = book.download_pages(&pool).await.unwrap();
        assert_eq!(
            pages.iter().map(|p| p.url.path()).collect::<Vec<_>>(),
            ["/first.png", "/second.webp"]
        );
        assert!(book.pages(&pool, 1).await.is_err());
    }

    #[test]
    fn require_explicit_chapter_order_and_count() {
        let book = document(
            r#"<section data-chapter-count="2" data-page-count="50">
            <a data-chapter="1" href="/photo/200" title="上篇"></a>
            <a data-chapter="2" href="/photo/100" title="下篇"></a></section>"#,
        )
        .unwrap();
        let chapters = book.chapters().unwrap();
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].title, "上篇");
        assert_eq!(chapters[1].title, "下篇");
        assert_eq!(book.page_count, Some(50));
        let incomplete =
            document(r#"<div data-chapter-count="2"><a data-chapter="1" href="/photo/200"></a>"#).unwrap();
        assert!(incomplete.chapters().is_err());
    }

    #[test]
    fn metadata_only_for_ambiguous_or_incomplete_images() {
        let first = r#"<img data-page="1" src="/p1.jpg">"#;
        for tail in [
            "",
            r#"<img data-page="3" src="/p2.jpg">"#,
            r#"<img data-page="2" src="/p1.jpg">"#,
            r#"<img data-page="2" alt="第 3 頁" src="/p2.jpg">"#,
            r#"<img data-page="2" src="/0001.jpg">"#,
            r#"<img hidden data-page="2" src="/p2.jpg">"#,
            r#"<img data-page="2" src="/p2.jpg" style=display:none>"#,
            r#"<img data-page="2" src="/p2.jpg"><canvas></canvas>"#,
            r#"<script>var scramble = 1;</script><img data-page="2" src="/p2.jpg">"#,
            r#"<script>'<img data-page="2" src="/p2.jpg">'</script>"#,
            r#"<img data-page="2" src="/loading.gif" data-original="/p2.jpg">"#,
            r#"<img data-page="2" src="http://127.0.0.1/x.jpg">"#,
            r#"<img data-page="2" src="https://example.com/x.jpg">"#,
            r#"<img data-page="2" src="/p2.jpg?key=1">"#,
        ] {
            let book = document(&format!(r#"<main data-page-count="2">{first}{tail}</main>"#)).unwrap();
            assert!(book.chapters().is_err(), "{tail}");
            assert!(book.info.extra.contains_key("unavailable"));
        }
        assert!(document(first).unwrap().chapters().is_err());
    }

    #[test]
    fn restrictions_keep_their_reason() {
        for (body, reason) in [
            ("請先登入", ParseBlockReason::LoginRequired),
            ("安全验证", ParseBlockReason::VerificationRequired),
            ("Too Many Requests", ParseBlockReason::RateLimited),
            ("Access denied", ParseBlockReason::AccessDenied),
        ] {
            let error = check_page(body).unwrap_err();
            assert_eq!(parse_block_reason(&error), Some(reason));
        }
        assert!(check_page("作品页 · 登录").is_ok());
    }

    #[tokio::test]
    async fn local_rate_limit_stops_queued_access() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut request = [0; 2048];
            assert!(client.read(&mut request).await.unwrap() > 0);
            client
                .write_all(
                    b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        let error = request(&pool, &url, None).await.unwrap_err();
        server.await.unwrap();
        assert_eq!(parse_block_reason(&error), Some(ParseBlockReason::RateLimited));
        assert_eq!(request(&pool, &url, None).await.unwrap_err(), error);
    }
}
