use super::AppState;
use serde_json::{json, Value};
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vdl_core::applog;
use vdl_core::domain::platform_of;
use vdl_core::http_pool::HttpPool;
use vdl_core::models::{parse_preview_meta, select_preview_option, DownloadedIndex, VideoInfo};
use vdl_parsers::douyin::{fetch_public_posts, resolve_douyin_user_with_posts, UserPostsPage};
use vdl_parsers::{manga, parse_share, parse_share_for_download};

pub(super) async fn handle(state: &Arc<AppState>, cmd: &str, params: Value) -> Result<Value, String> {
    match cmd {
        "parse.share" => parse_share_cmd(state, params).await,
        "preview.select" => preview_select(state, params),
        "preview.jm_open" => preview_jm_open(state, params).await,
        "preview.jm_cover" => preview_jm_cover(state, params).await,
        "preview.jm_page" => preview_jm_page(state, params).await,
        "batch.resolve_user" => batch_resolve_user(state, params).await,
        "batch.fetch_posts" => batch_fetch_posts(state, params).await,
        _ => Err(format!("未知 IPC 命令: {cmd}")),
    }
}

pub(super) fn effective_cookie_for_info(state: &AppState, info: &VideoInfo) -> String {
    if info.source.eq_ignore_ascii_case("jmcomic") || info.extra.contains_key("bili_page") {
        return String::new();
    }
    let ctx = state.site_ctx();
    platform_of(&info.play_url, &info.source)
        .map(|p| ctx.effective_cookie_for(p))
        .unwrap_or_default()
}

async fn parse_share_cmd(state: &AppState, params: Value) -> Result<Value, String> {
    let text = params["text"].as_str().unwrap_or("");
    let permit = state.parse_slots.acquire().await.map_err(|e| e.to_string())?;
    let ctx = state.site_ctx();
    let t0 = Instant::now();
    let preview = params["prepare_preview"].as_bool() != Some(false);
    let result = if preview {
        parse_share(&state.pool, text, &ctx).await
    } else {
        parse_share_for_download(&state.pool, text, &ctx).await
    };
    drop(permit);
    let info = match result {
        Ok(v) => v,
        Err(e) => {
            applog::error("parse", format!("解析失败: {e}"));
            return Err(e);
        }
    };
    // 单次首页请求只向前端交付一次结果，避免先展示低档、再覆盖用户选择。
    let info = if preview && info.source == "bilibili" {
        crate::bili_window::best_available(state, info).await
    } else { info };
    let elapsed_ms = t0.elapsed().as_millis() as u64;
    if info.source == "douyin" {
        if let Some(notice) = info.extra.get("quality_notice") {
            applog::info("parse", notice.clone());
        }
    } else if info.source == "bilibili" {
        let status = if info.extra.contains_key("bili_page") { "official" } else {
            info.extra.get("bili_login").map(String::as_str).unwrap_or("unknown")
        };
        let actual = info.extra.get("bili_quality").map(String::as_str).unwrap_or("?");
        let advertised = info.extra.get("bili_advertised").map(String::as_str).unwrap_or("?");
        applog::info("parse", format!("B 站登录状态 {status}，实际最高档 {actual}，声明最高档 {advertised}"));
    }
    applog::info(
        "parse",
        format!(
            "解析成功 [{}] ({} ms): {} (选项 {} 项)",
            info.source,
            elapsed_ms,
            info.safe_title(48),
            info.quality_options.len()
        ),
    );

    if !preview {
        return Ok(json!({ "info": info, "elapsed_ms": elapsed_ms }));
    }
    Ok(preview_payload(state, &info, elapsed_ms))
}

pub(crate) fn preview_payload(state: &AppState, info: &VideoInfo, elapsed_ms: u64) -> Value {
    let cookie = effective_cookie_for_info(state, info);
    let (preview_urls, recommended_preview) = build_preview_options_json(state, info, &cookie, 0, true);
    let cover_proxy = if !info.cover_url.is_empty() && !info.cover_url.starts_with("jmcover://") {
        state
            .media_proxy
            .register(vec![info.cover_url.clone()], &cookie, "image/jpeg")
    } else {
        String::new()
    };
    let image_proxies: Vec<String> = info
        .image_urls
        .iter()
        .map(|iu| {
            state
                .media_proxy
                .register(vec![iu.clone()], &cookie, "image/jpeg")
        })
        .collect();
    let (proxy_desc, _) = state.proxy.describe();

    json!({
        "info": info,
        "elapsed_ms": elapsed_ms,
        "proxy_desc": proxy_desc,
        "preview_options": preview_urls,
        "recommended_preview": recommended_preview,
        "cover_proxy": cover_proxy,
        "image_proxies": image_proxies,
    })
}

fn preview_select(state: &AppState, params: Value) -> Result<Value, String> {
    let info: VideoInfo =
        serde_json::from_value(params["info"].clone()).map_err(|e| format!("参数 info 无效: {e}"))?;
    let idx = params["quality_index"].as_u64().unwrap_or(0) as usize;
    let cookie = effective_cookie_for_info(state, &info);
    let (_, rec) = build_preview_options_json(state, &info, &cookie, idx, false);
    Ok(rec)
}

async fn preview_jm_open(state: &AppState, params: Value) -> Result<Value, String> {
    let book = manga::open(&state.pool, params["spec"].as_str().unwrap_or("")).await?;
    let chapters = book
        .chapters()?
        .iter()
        .enumerate()
        .map(|(index, chapter)| json!({ "index": index, "title": chapter.title }))
        .collect::<Vec<_>>();
    Ok(json!({
        "session_id": book.session_id, "title": book.info.title, "chapters": chapters,
        "page_count": book.page_count,
    }))
}

async fn preview_jm_cover(state: &AppState, params: Value) -> Result<Value, String> {
    let raw = params["cover_url"]
        .as_str()
        .or_else(|| params["album_id"].as_str())
        .unwrap_or("");
    let path = ensure_jm_cover_cached(state, raw).await?;
    Ok(json!({ "cover_proxy": state.media_proxy.register_local_file(path) }))
}

fn preview_index(value: Option<&Value>) -> Result<usize, String> {
    match value {
        None => Ok(0),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| "漫画页码或章节序号无效".to_owned()),
    }
}

async fn preview_jm_page(state: &AppState, params: Value) -> Result<Value, String> {
    let chapter = preview_index(params.get("chapter"))?;
    let page = preview_index(params.get("page"))?;
    let book = manga::session(params["session_id"].as_str().unwrap_or("")).await?;
    let pages = book.pages(&state.pool, chapter).await?;
    let picture = pages.get(page).ok_or("页码超出范围")?;
    let path = cache_jm_picture(state, picture).await?;
    let image_url = state.media_proxy.register_local_file(path);
    Ok(json!({
        "image_url": image_url, "chapter": chapter, "page": page,
        "page_count": pages.len(), "chapter_title": book.chapters()?[chapter].title,
    }))
}

async fn batch_resolve_user(state: &Arc<AppState>, params: Value) -> Result<Value, String> {
    let text = params["text"].as_str().unwrap_or("");
    match resolve_douyin_user_with_posts(&state.pool, text, "").await {
        Ok((resolved, page)) => {
            let first_page = match page {
                Some(data) => Some(batch_page(state, data, 0).await?),
                None => None,
            };
            applog::info("batch", "作者主页解析完成");
            Ok(json!({
                "first_page": first_page,
                "sec_uid": resolved.sec_uid,
                "resolved_url": resolved.resolved_url,
            }))
        }
        Err(e) => {
            applog::error("batch", format!("解析作者主页失败: {e}"));
            Err(e)
        }
    }
}

async fn batch_fetch_posts(state: &Arc<AppState>, params: Value) -> Result<Value, String> {
    let sec_uid = params["sec_uid"].as_str().unwrap_or("");
    let max_cursor = params["max_cursor"].as_i64().unwrap_or(0);
    let data = match fetch_public_posts(&state.pool, sec_uid, max_cursor).await {
        Ok(page) => page,
        Err(e) => {
            applog::error("batch", format!("抓取主页作品失败: {e}"));
            return Err(e);
        }
    };
    batch_page(state, data, max_cursor).await
}

async fn batch_page(state: &Arc<AppState>, data: UserPostsPage, max_cursor: i64) -> Result<Value, String> {
    let UserPostsPage {
        items,
        next_cursor,
        has_more,
        nickname,
        limited,
    } = data;
    let dl_path = PathBuf::from(state.config.snapshot().download_path);
    let state_bg = state.clone();
    let items_out = tokio::task::spawn_blocking(move || {
        let mut slot = state_bg.downloaded_index.lock().unwrap();
        if max_cursor == 0
            || slot.as_ref().is_none_or(|(path, scanned_at, _)| {
                *path != dl_path || scanned_at.elapsed() >= Duration::from_secs(30)
            })
        {
            let index = DownloadedIndex::from_download_dir(&dl_path, "douyin");
            *slot = Some((dl_path, Instant::now(), index));
        }
        let (_, _, index) = slot.as_ref().unwrap();
        items
            .into_iter()
            .map(|info| {
                let done = index.contains(&info);
                json!({ "info": info, "downloaded": done })
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| e.to_string())?;
    applog::info(
        "batch",
        format!(
            "抓取主页作品列表: {} 条 (cursor={max_cursor}, has_more={})",
            items_out.len(),
            has_more
        ),
    );
    Ok(json!({
        "items": items_out,
        "next_cursor": next_cursor,
        "has_more": has_more,
        "nickname": nickname,
        "limited": limited,
    }))
}

fn build_preview_options_json(
    state: &AppState,
    info: &VideoInfo,
    cookie: &str,
    selected_idx: usize,
    include_all: bool,
) -> (Vec<Value>, Value) {
    let (rec_label, rec_url, downgraded_from) = select_preview_option(info, selected_idx);
    let rec_idx = info
        .quality_options
        .iter()
        .position(|(_, u)| u == &rec_url)
        .unwrap_or(selected_idx);
    let mut list = Vec::new();
    let mut selected = None;
    for (i, (lbl, u)) in info.quality_options.iter().enumerate() {
        if !include_all && i != rec_idx {
            continue;
        }
        let mut cands = vec![u.clone()];
        cands.extend(info.backups_of(u));
        let proxied = state.media_proxy.register(cands, cookie, "video/mp4");
        let audio_proxy = if let Some(au) = info.audio_map.get(u) {
            let mut a_cands = vec![au.clone()];
            a_cands.extend(info.audio_backups_of(au));
            for bu in info.backups_of(au) {
                if !a_cands.contains(&bu) {
                    a_cands.push(bu);
                }
            }
            state.media_proxy.register(a_cands, cookie, "audio/mp4")
        } else {
            String::new()
        };
        let (height, fps, is_av1) = parse_preview_meta(lbl);
        let option = json!({
            "label": lbl,
            "url": u,
            "preview_url": proxied,
            "audio_preview_url": audio_proxy,
            "height": height,
            "fps": fps,
            "is_av1": is_av1,
        });
        if i == rec_idx {
            selected = Some(option.clone());
        }
        if include_all {
            list.push(option);
        }
    }
    let rec_entry = selected.unwrap_or_else(|| {
        let proxied = if !rec_url.is_empty() && rec_url.starts_with("http") {
            state
                .media_proxy
                .register(vec![rec_url.clone()], cookie, "video/mp4")
        } else {
            String::new()
        };
        json!({
            "label": rec_label,
            "url": rec_url,
            "preview_url": proxied,
            "audio_preview_url": "",
        })
    });
    let recommended = json!({
        "index": rec_idx,
        "label": rec_label,
        "preview_url": rec_entry["preview_url"],
        "audio_preview_url": rec_entry["audio_preview_url"],
        "downgraded_from": downgraded_from.unwrap_or_default(),
    });
    (list, recommended)
}

fn jm_cover_spec(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let tail = raw.strip_prefix("jmcover://").unwrap_or(raw);
    let (kind, id) = tail.split_once('/').unwrap_or(("album", tail));
    manga::spec(&format!("jmcomic://{kind}/{id}"))
}

pub(super) fn cached_jm_cover_if_exists(base_dir: &Path, raw_cover: &str) -> Option<PathBuf> {
    let album_id = raw_cover.trim().strip_prefix("jmcover://")?;
    if !(2..=10).contains(&album_id.len()) || !album_id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let path = base_dir
        .join("_preview_cache")
        .join(format!("jm_cover_{album_id}.jpg"));
    fs::symlink_metadata(&path)
        .is_ok_and(|m| m.is_file() && m.len() > 0 && m.len() <= manga::MAX_IMAGE as u64)
        .then_some(path)
}

pub(super) async fn ensure_jm_cover_cached(state: &AppState, raw: &str) -> Result<PathBuf, String> {
    let spec = jm_cover_spec(raw)?;
    if let Some(path) = cached_jm_cover_if_exists(&state.rt_paths.app_base_dir, raw) {
        read_checked_cache(&path, "jpg").await?;
        return Ok(path);
    }
    let book = manga::open(&state.pool, &spec).await?;
    let cover = book.cover.as_ref().ok_or("公开页面没有可用封面")?;
    cache_jm_picture(state, cover).await
}

async fn cache_jm_picture(state: &AppState, picture: &manga::Picture) -> Result<PathBuf, String> {
    let cache = state.rt_paths.app_base_dir.join("_preview_cache");
    jm_picture_bytes(&state.pool, &cache, picture, true).await?;
    Ok(cache.join(picture.cache_name()))
}

// 预览和下载均只使用完整解码成功的静态原图。已看过的页面可直接复用。
pub(super) async fn jm_picture_bytes(
    pool: &HttpPool,
    cache: &Path,
    picture: &manga::Picture,
    preview: bool,
) -> Result<Vec<u8>, String> {
    static READ: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = READ.lock().await;
    let path = cache.join(picture.cache_name());
    if path.try_exists().map_err(|e| format!("无法检查图片缓存：{e}"))? {
        return read_checked_cache(&path, picture.extension).await;
    }
    let bytes = checked_picture(picture.fetch(pool).await?, picture.extension).await?;
    if preview {
        fs::create_dir_all(cache).map_err(|e| format!("无法创建预览目录：{e}"))?;
        let temp = path.with_extension(format!("{}.part", std::process::id()));
        write_picture(&temp, &bytes)?;
        if let Err(e) = fs::rename(&temp, &path) {
            let _ = fs::remove_file(temp);
            return Err(format!("无法提交预览图：{e}"));
        }
    }
    Ok(bytes)
}

pub(super) fn write_picture(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = fs::File::create_new(path).map_err(|e| format!("无法创建图片：{e}"))?;
    if let Err(e) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(format!("保存图片失败：{e}"));
    }
    Ok(())
}

async fn read_checked_cache(path: &Path, ext: &'static str) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > manga::MAX_IMAGE as u64 {
        return Err("漫画图片缓存无效".into());
    }
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|e| format!("读取漫画缓存失败：{e}"))?;
    checked_picture(bytes, ext).await
}

async fn checked_picture(bytes: Vec<u8>, ext: &'static str) -> Result<Vec<u8>, String> {
    tokio::task::spawn_blocking(move || {
        validate_picture(&bytes, ext)?;
        Ok(bytes)
    })
    .await
    .map_err(|_| "漫画图片校验失败")?
}

fn validate_picture(bytes: &[u8], ext: &str) -> Result<(), String> {
    use image::{ImageFormat, ImageReader, Limits};
    let format = match ext {
        "jpg" if bytes.ends_with(&[0xff, 0xd9]) => ImageFormat::Jpeg,
        "png" if bytes.ends_with(b"IEND\xaeB`\x82") => ImageFormat::Png,
        "webp"
            if bytes.len() >= 12
                && u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize == bytes.len() - 8 =>
        {
            ImageFormat::WebP
        }
        _ => return Err("漫画图片格式不支持或数据不完整".into()),
    };
    if bytes.len() > manga::MAX_IMAGE || image::guess_format(bytes).ok() != Some(format) {
        return Err("漫画图片大小或格式异常".into());
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(128 * 1024 * 1024);
    let animated = match format {
        ImageFormat::Png => image::codecs::png::PngDecoder::with_limits(Cursor::new(bytes), limits.clone())
            .and_then(|decoder| decoder.is_apng()),
        ImageFormat::WebP => {
            image::codecs::webp::WebPDecoder::new(Cursor::new(bytes)).map(|decoder| decoder.has_animation())
        }
        _ => Ok(false),
    }
    .map_err(|_| "漫画图片头无效")?;
    if animated {
        return Err("漫画页面不是静态图片，已停止".into());
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|_| "漫画图片损坏或尺寸过大，已停止")?;
    if decoded.width() < 64 || decoded.height() < 64 {
        return Err("漫画图片过小，可能是占位图，已停止".into());
    }
    Ok(())
}

#[cfg(test)]
mod jm_tests {
    use super::*;
    use image::{DynamicImage, ImageFormat};

    fn make_picture(size: u32, format: ImageFormat) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(size, size)
            .write_to(&mut bytes, format)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn valid_static_pictures_only() {
        for (ext, format) in [
            ("png", ImageFormat::Png),
            ("jpg", ImageFormat::Jpeg),
            ("webp", ImageFormat::WebP),
        ] {
            let bytes = make_picture(96, format);
            validate_picture(&bytes, ext).unwrap();
            assert!(validate_picture(&bytes[..bytes.len() - 1], ext).is_err());
        }
        assert!(validate_picture(&make_picture(1, ImageFormat::Png), "png").is_err());
        assert!(validate_picture(&make_picture(96, ImageFormat::Jpeg), "png").is_err());
        assert!(validate_picture(b"<html>login required</html>", "jpg").is_err());
        let mut broken = make_picture(96, ImageFormat::Png);
        broken[17] ^= 1;
        assert!(validate_picture(&broken, "png").is_err());
    }

    #[test]
    fn invalid_index_never_falls_back_to_the_first_page() {
        assert_eq!(preview_index(None).unwrap(), 0);
        assert_eq!(preview_index(Some(&json!(2))).unwrap(), 2);
        for value in [json!(-1), json!(2.5), json!("3")] {
            assert!(preview_index(Some(&value)).is_err());
        }
    }

    #[test]
    fn cover_numbers_are_not_paths() {
        assert_eq!(jm_cover_spec("jmcover://123").unwrap(), "jmcomic://album/123");
        assert_eq!(
            jm_cover_spec("jmcover://photo/123").unwrap(),
            "jmcomic://photo/123"
        );
        assert_eq!(jm_cover_spec("123").unwrap(), "jmcomic://album/123");
        for value in [
            "jmcover://12/34",
            "jmcover://../42",
            "https://example.com/42.jpg",
            "abc123",
        ] {
            assert!(jm_cover_spec(value).is_err());
        }
    }
}
