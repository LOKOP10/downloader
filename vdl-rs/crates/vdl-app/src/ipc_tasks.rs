use super::parse::{ensure_jm_cover_cached, jm_picture_bytes, write_picture};
use super::AppState;
use chrono::{DateTime, Local};
use serde_json::{json, Value};
use std::fs;
use std::hash::Hasher;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use vdl_core::applog;
use vdl_core::config::AppConfig;
use vdl_core::download_plan::build_download_candidates;
use vdl_core::downloader::{copy_file_to_clipboard, DownloadCandidate, EnqueueRequest};
use vdl_core::library::{
    count_manga_pages, find_downloaded_cover, remove_manga_entry, update_manga, upsert_manga_book,
};
use vdl_core::models::{sanitize_filename_part, TaskStatus, VideoInfo};
use vdl_core::transport::cleanup_temp_artifacts;
use vdl_parsers::{manga, parse_block_reason};

pub(super) async fn handle(state: Arc<AppState>, cmd: &str, params: Value) -> Result<Value, String> {
    match cmd {
        "download.enqueue" => enqueue_download(&state, params),
        "download.enqueue_cover" => enqueue_cover(&state, params).await,
        "download.list" => Ok(json!({ "tasks": state.downloader.all_tasks() })),
        "download.cancel" => {
            state.downloader.cancel(params["task_id"].as_str().unwrap_or(""));
            Ok(json!({}))
        }
        "download.retry" => {
            let ok = state.downloader.retry(params["task_id"].as_str().unwrap_or(""));
            Ok(json!({ "retried": ok }))
        }
        "download.retry_failed" => {
            let mut count = 0usize;
            for t in state.downloader.all_tasks() {
                if matches!(t.status, TaskStatus::Failed)
                    && parse_block_reason(&t.error).is_none()
                    && state.downloader.retry(&t.task_id)
                {
                    count += 1;
                }
            }
            Ok(json!({ "retried": count }))
        }
        "download.clear_finished" => {
            state.downloader.clear_finished();
            Ok(json!({ "tasks": state.downloader.all_tasks() }))
        }
        "download.remove" => {
            state
                .downloader
                .remove_task(params["task_id"].as_str().unwrap_or(""));
            Ok(json!({}))
        }
        "download.delete_file" => delete_task_file(state, params).await,
        "download.copy_file" => {
            let p = PathBuf::from(params["path"].as_str().unwrap_or(""));
            if !p.is_file() {
                return Err("目标文件不存在".into());
            }
            copy_file_to_clipboard(&p)?;
            Ok(json!({ "copied": true }))
        }
        _ => Err(format!("未知 IPC 命令: {cmd}")),
    }
}

fn enqueue_download(state: &Arc<AppState>, params: Value) -> Result<Value, String> {
    let info: VideoInfo =
        serde_json::from_value(params["info"].clone()).map_err(|e| format!("参数 info 无效: {e}"))?;
    let selected_idx = params["quality_index"].as_u64().unwrap_or(0) as usize;
    let live_as_gif = params["live_as_gif"].as_bool().unwrap_or(false);
    let is_batch = params["is_batch"].as_bool().unwrap_or(false);
    let batch_author = params["batch_author"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&info.author);
    let cfg = state.config.snapshot();
    let base_dir = PathBuf::from(&cfg.download_path);
    let target_dir = resolve_download_dir(&base_dir, cfg.create_author_folder, is_batch, batch_author);
    if info.source.eq_ignore_ascii_case("jmcomic") {
        return enqueue_jmcomic_download(state, &info, &target_dir);
    }
    let cookie = super::parse::effective_cookie_for_info(state, &info);
    if info.is_image && !info.image_urls.is_empty() {
        return enqueue_image_album_downloads(state, &info, &target_dir, &cfg, &cookie, live_as_gif);
    }
    enqueue_video_download(state, &info, &target_dir, &cfg, &cookie, selected_idx)
}

fn enqueue_jmcomic_download(
    state: &Arc<AppState>,
    info: &VideoInfo,
    target_dir: &Path,
) -> Result<Value, String> {
    if let Some(reason) = info.extra.get("unavailable") {
        return Err(reason.clone());
    }
    let spec = manga::spec(if info.play_url.is_empty() {
        &info.aweme_id
    } else {
        &info.play_url
    })?;
    let id = spec.rsplit('/').next().ok_or("禁漫车号无效")?;
    if !info.aweme_id.is_empty() && info.aweme_id != id {
        return Err("漫画编号与所选作品不符".into());
    }
    let target = target_dir.join(build_jmcomic_folder_name(info, id));
    let weak_state = Arc::downgrade(state);
    let pool = state.pool.clone();
    let cache = state.rt_paths.app_base_dir.join("_preview_cache");
    let lib_path = state.manga_lib_path();
    let title = info.title.clone();
    let task_url = spec.clone();
    let ext_task = state.downloader.enqueue_external(
        &info.safe_title(48),
        "禁漫本子",
        &task_url,
        move |task_id, cancel| {
            let weak_state = weak_state.clone();
            let pool = pool.clone();
            let cache = cache.clone();
            let spec = spec.clone();
            let lib_path = lib_path.clone();
            let title = title.clone();
            let target = target.clone();
            async move {
                let transfer = async {
                    let book = manga::open(&pool, &spec).await?;
                    let pages = book.download_pages(&pool).await?;
                    let staging = StagedManga::create(&target)?;
                    let mut fingerprints = std::collections::HashSet::new();
                    for (index, picture) in pages.iter().enumerate() {
                        if cancel.load(Ordering::Relaxed) {
                            return Err("已取消".to_owned());
                        }
                        let bytes = jm_picture_bytes(&pool, &cache, picture, false).await?;
                        let mut digest = std::hash::DefaultHasher::new();
                        digest.write(&bytes);
                        if !fingerprints.insert(digest.finish()) {
                            return Err("站点返回重复图片，已停止下载".into());
                        }
                        let number = index + 1;
                        let page = staging.path.join(format!("{number:04}.{}", picture.extension));
                        write_picture(&page, &bytes)?;
                        if let Some(state) = weak_state.upgrade() {
                            state.downloader.update_external_progress(
                                &task_id,
                                number as u64,
                                pages.len() as u64,
                            );
                        }
                    }
                    Ok((staging, pages.len()))
                };
                let (staging, expected) = tokio::select! {
                    biased;
                    _ = wait_cancelled(&cancel) => return Err("已取消".into()),
                    result = transfer => result?,
                };
                let final_dir = staging.publish(&target, expected, &cancel)?;
                let folder = final_dir.to_string_lossy().into_owned();
                let shelf =
                    tokio::task::spawn_blocking(move || add_downloaded_manga(&lib_path, &final_dir, title))
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r);
                match shelf {
                    Ok(()) => applog::info("jmcomic", format!("本子下载完成并已入书架：{folder}")),
                    Err(err) => applog::error("jmcomic", format!("本子已保存，加入书架失败：{err}")),
                }
                Ok(folder)
            }
        },
    );
    Ok(json!({ "tasks": [ext_task] }))
}

async fn wait_cancelled(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

fn enqueue_image_album_downloads(
    state: &AppState,
    info: &VideoInfo,
    target_dir: &Path,
    cfg: &AppConfig,
    cookie: &str,
    live_as_gif: bool,
) -> Result<Value, String> {
    let dir_name = build_stem(info, &cfg.naming_rule);
    let album_dir = create_album_dir(&target_dir.join(&dir_name))?;
    let mut tasks = Vec::with_capacity(info.image_urls.len());
    for (i, iu) in info.image_urls.iter().enumerate() {
        let live_urls = info
            .image_live_url_groups
            .get(i)
            .filter(|g| !g.is_empty())
            .cloned();
        let req = if live_as_gif {
            if let Some(lu) = live_urls {
                EnqueueRequest {
                    name: format!("{} · 动图{}", info.safe_title(32), i + 1),
                    quality: "Live GIF".into(),
                    save_path: album_dir.join(format!("{:03}.mp4", i + 1)),
                    cookie: cookie.to_string(),
                    cover_url: String::new(),
                    convert_to_gif: true,
                    gif_path: Some(album_dir.join(format!("{:03}.gif", i + 1))),
                    plans: vec![DownloadCandidate {
                        video_urls: lu,
                        ..Default::default()
                    }],
                }
            } else {
                plain_image_request(info, &album_dir, i, iu, cookie)
            }
        } else {
            plain_image_request(info, &album_dir, i, iu, cookie)
        };
        tasks.push(state.downloader.enqueue(req));
    }
    applog::info(
        "download",
        format!("图集入队 {} 个任务: {}", tasks.len(), info.safe_title(40)),
    );
    Ok(json!({ "tasks": tasks, "album_dir": album_dir.to_string_lossy() }))
}

fn plain_image_request(
    info: &VideoInfo,
    album_dir: &Path,
    index: usize,
    url: &str,
    cookie: &str,
) -> EnqueueRequest {
    EnqueueRequest {
        name: format!("{} · 第{}张", info.safe_title(32), index + 1),
        quality: "原图".into(),
        save_path: album_dir.join(format!("{:03}.jpg", index + 1)),
        cookie: cookie.to_string(),
        cover_url: String::new(),
        convert_to_gif: false,
        gif_path: None,
        plans: vec![DownloadCandidate {
            video_urls: vec![url.to_string()],
            ..Default::default()
        }],
    }
}

fn video_plan(info: &VideoInfo, index: usize) -> Result<(String, Vec<DownloadCandidate>), String> {
    if info.quality_options.is_empty() && index == 0 && !info.play_url.is_empty() {
        let fallback = [(info.quality.clone(), info.play_url.clone())];
        return Ok((info.quality.clone(), build_download_candidates(&fallback, info)));
    }
    let selected = info.quality_options.get(index)
        .filter(|(_, url)| !url.is_empty())
        .ok_or("所选画质不可用，请重新解析")?;
    // 降级预览不影响下载，只允许所选流及其同档备用地址。
    let plans = build_download_candidates(std::slice::from_ref(selected), info);
    Ok((selected.0.clone(), plans))
}

fn enqueue_video_download(
    state: &AppState,
    info: &VideoInfo,
    target_dir: &Path,
    cfg: &AppConfig,
    cookie: &str,
    selected_idx: usize,
) -> Result<Value, String> {
    let (quality, plans) = video_plan(info, selected_idx)?;
    let stem = build_stem(info, &cfg.naming_rule);
    let save_path = target_dir.join(format!("{stem}.mp4"));
    let task = state.downloader.enqueue(EnqueueRequest {
        name: info.safe_title(48),
        quality: quality.clone(),
        save_path,
        cookie: cookie.to_string(),
        cover_url: info.cover_url.clone(),
        convert_to_gif: false,
        gif_path: None,
        plans,
    });
    applog::info(
        "download",
        format!(
            "加入下载队列 [{}]: {} -> {}",
            quality,
            info.safe_title(48),
            task.save_path
        ),
    );
    if cfg.download_cover && !info.cover_url.is_empty() {
        let cover_stem = Path::new(&task.save_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&stem);
        let cover_path = unique_path(&target_dir.join(format!("{cover_stem}_cover.jpg")));
        state.downloader.enqueue(EnqueueRequest {
            name: format!("{} · 封面", info.safe_title(36)),
            quality: "封面图".into(),
            save_path: cover_path,
            cookie: cookie.to_string(),
            cover_url: String::new(),
            convert_to_gif: false,
            gif_path: None,
            plans: vec![DownloadCandidate {
                video_urls: vec![info.cover_url.clone()],
                ..Default::default()
            }],
        });
    }
    Ok(json!({ "tasks": [task] }))
}

async fn enqueue_cover(state: &AppState, params: Value) -> Result<Value, String> {
    let info: VideoInfo =
        serde_json::from_value(params["info"].clone()).map_err(|e| format!("参数 info 无效: {e}"))?;
    if info.cover_url.is_empty() {
        return Err("该作品没有可下载的封面地址".into());
    }
    let cfg = state.config.snapshot();
    let base_dir = PathBuf::from(&cfg.download_path);
    let stem = if info.source.eq_ignore_ascii_case("jmcomic") {
        build_jmcomic_folder_name(&info, &info.aweme_id)
    } else {
        build_stem(&info, &cfg.naming_rule)
    };
    let (dl_url, ext) = if info.source.eq_ignore_ascii_case("jmcomic") {
        let cached = ensure_jm_cover_cached(state, &info.cover_url).await?;
        let ext = cached
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("jpg")
            .to_owned();
        (state.media_proxy.register_local_file(cached), ext)
    } else {
        (info.cover_url.clone(), "jpg".to_owned())
    };
    let save_path = unique_path(&base_dir.join(format!("{stem}_cover.{ext}")));
    let task = state.downloader.enqueue(EnqueueRequest {
        name: format!("{} · 封面", info.safe_title(38)),
        quality: "封面图".into(),
        save_path,
        cookie: String::new(),
        cover_url: String::new(),
        convert_to_gif: false,
        gif_path: None,
        plans: vec![DownloadCandidate {
            video_urls: vec![dl_url],
            ..Default::default()
        }],
    });
    Ok(json!({ "task": task }))
}

async fn delete_task_file(state: Arc<AppState>, params: Value) -> Result<Value, String> {
    let tid = params["task_id"].as_str().unwrap_or("").to_string();
    let path = PathBuf::from(params["path"].as_str().unwrap_or(""));
    tokio::task::spawn_blocking(move || {
        let dl_root = PathBuf::from(state.config.snapshot().download_path);
        if path.is_dir() {
            remove_manga_entry(
                &state.manga_lib_path(),
                Some(&dl_root),
                &path.to_string_lossy(),
                true,
            )?;
        } else {
            if path.is_file() {
                fs::remove_file(&path).map_err(|e| format!("删除文件失败: {e}"))?;
            }
            cleanup_temp_artifacts(&path);
            if let Some(cover) = find_downloaded_cover(&path) {
                let _ = fs::remove_file(cover);
            }
            let cover_plain = path.with_extension("jpg");
            if cover_plain.is_file() && path != cover_plain {
                let _ = fs::remove_file(cover_plain);
            }
        }
        state.downloader.remove_task(&tid);
        state.downloaded_index.lock().unwrap().take();
        applog::info("download", format!("已从磁盘删除任务源文件: {}", path.display()));
        Ok(json!({ "deleted": true }))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn add_downloaded_manga(lib_path: &Path, final_dir: &Path, title: String) -> Result<(), String> {
    let page_count = count_manga_pages(final_dir).map_err(|e| e.to_string())?;
    update_manga(lib_path, |doc| {
        if !final_dir.is_dir() {
            return Ok(((), false));
        }
        let inserted = upsert_manga_book(doc, final_dir, page_count, Some(&title), "禁漫本子", false);
        Ok(((), inserted))
    })
}

struct StagedManga {
    path: PathBuf,
    published: bool,
}

impl StagedManga {
    fn create(target: &Path) -> Result<Self, String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let parent = target.parent().ok_or("漫画目标缺少父目录")?;
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        loop {
            let seq = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".jm_tmp_{}_{seq}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self {
                        path,
                        published: false,
                    })
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("创建漫画暂存目录失败: {e}")),
            }
        }
    }

    fn publish(mut self, target: &Path, expected: usize, cancel: &AtomicBool) -> Result<PathBuf, String> {
        if expected == 0 || count_manga_pages(&self.path).map_err(|e| e.to_string())? != expected {
            return Err("实际保存页数与漫画页数不一致，已停止".into());
        }
        let destination = publish_download_directory(target, |path| {
            if cancel.load(Ordering::Relaxed) {
                return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "已取消"));
            }
            fs::rename(&self.path, path)
        })?;
        self.published = true;
        Ok(destination)
    }
}

impl Drop for StagedManga {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

pub(super) fn create_album_dir(target: &Path) -> Result<PathBuf, String> {
    let parent = target.parent().ok_or("图集目标缺少父目录")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    publish_download_directory(target, |path| fs::create_dir(path))
}

fn publish_download_directory(
    target: &Path,
    mut publish: impl FnMut(&Path) -> std::io::Result<()>,
) -> Result<PathBuf, String> {
    let parent = target.parent().ok_or("下载目录缺少父目录")?;
    let name = target.file_name().ok_or("下载目录缺少名称")?.to_string_lossy();
    for i in 0..1000 {
        let path = if i == 0 {
            target.to_path_buf()
        } else {
            parent.join(format!("{name}_{i}"))
        };
        if path.exists() {
            continue;
        }
        match publish(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists || path.exists() => continue,
            Err(e) => return Err(format!("提交下载目录失败: {e}")),
        }
    }
    Err("同名下载目录过多".into())
}

/// 仅在「批量下载作者主页」且开启
/// `create_author_folder` 时创建作者子文件夹；单个下载始终直接存放在 `base_dir`。
pub(crate) fn resolve_download_dir(
    base_dir: &Path,
    create_author_folder: bool,
    is_batch: bool,
    author: &str,
) -> PathBuf {
    if !(is_batch && create_author_folder) {
        return base_dir.to_path_buf();
    }
    let safe_author = sanitize_filename_part(author.trim(), 30).trim().to_string();
    if safe_author.is_empty() {
        base_dir.to_path_buf()
    } else {
        base_dir.join(safe_author)
    }
}

pub(crate) fn build_jmcomic_folder_name(info: &VideoInfo, jm_id: &str) -> String {
    let cleaned = sanitize_filename_part(info.title.trim(), 120)
        .trim_matches([' ', '.'])
        .to_string();
    if cleaned.trim_matches('_').is_empty() {
        format!("JM{}", jm_id.trim())
    } else {
        cleaned
    }
}

fn build_stem(info: &VideoInfo, rule: &str) -> String {
    build_stem_at(info, rule, Local::now())
}

/// 按命名规则生成不含扩展名的文件名。
pub(super) fn build_stem_at(info: &VideoInfo, rule: &str, now: DateTime<Local>) -> String {
    let dt_str = now.format("%Y%m%d_%H%M%S").to_string();
    if rule == "timestamp" {
        return dt_str;
    }
    let date_prefix = now.format("%Y%m%d_").to_string();
    let title = info.safe_title(60);
    match rule {
        "title" => format!("{date_prefix}{title}"),
        "id_title" => {
            let aid = sanitize_filename_part(info.aweme_id.trim(), 80);
            format!("{date_prefix}{aid}_{title}")
        }
        "author_title" => {
            let author_clean = sanitize_filename_part(info.author.trim(), 30);
            let author = if author_clean.is_empty() {
                "unknown".to_string()
            } else {
                author_clean
            };
            format!("{date_prefix}{author}_{title}")
        }
        _ => {
            // unique_id（默认）：作品唯一ID + 标题 + 时间戳（最多 150 字符）
            let uid = sanitize_filename_part(&info.unique_id(), 80);
            let tail = if title.is_empty() {
                uid
            } else {
                format!("{uid}_{title}")
            };
            format!("{tail}_{dt_str}").chars().take(150).collect()
        }
    }
}

fn unique_path(cand: &Path) -> PathBuf {
    if !cand.exists() {
        return cand.to_path_buf();
    }
    let parent = cand.parent().unwrap_or(Path::new("."));
    let stem = cand.file_stem().and_then(|s| s.to_str()).unwrap_or("video");
    let ext = cand.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    for i in 1..1000 {
        let next = parent.join(format!("{stem}_{i}.{ext}"));
        if !next.exists() {
            return next;
        }
    }
    cand.to_path_buf()
}

#[cfg(test)]
mod quality_tests {
    use super::*;

    #[test]
    fn download_stays_on_the_selected_stream_with_its_audio() {
        let mut info = VideoInfo {
            source: "bilibili".into(),
            quality_options: vec![
                ("4K · 3840×2160 · AV1".into(), "high".into()),
                ("1080P 高码率 · AVC".into(), "middle".into()),
                ("720P · AVC".into(), "low".into()),
            ],
            play_url: "high".into(),
            ..Default::default()
        };
        info.url_backups.insert("high".into(), vec!["high-mirror".into()]);
        info.audio_map.insert("high".into(), "audio".into());
        info.audio_backups.insert("audio".into(), vec!["audio-mirror".into()]);
        assert_eq!(vdl_core::models::select_preview_option(&info, 0).1, "low");
        let (label, high) = video_plan(&info, 0).unwrap();
        assert_eq!(label, info.quality_options[0].0);
        assert_eq!(high.len(), 1);
        assert_eq!(high[0].video_urls, ["high", "high-mirror"]);
        assert_eq!(high[0].audio_urls, ["audio", "audio-mirror"]);
        let (_, mid) = video_plan(&info, 1).unwrap();
        assert_eq!(mid.len(), 1);
        assert_eq!(mid[0].video_urls, ["middle"]);
        assert!(mid[0].audio_urls.is_empty());
        assert!(video_plan(&info, 3).is_err());
        for source in ["douyin", "bilibili", "x", "instagram", "xiaohongshu", "youtube", "pornhub", "hanime1"] {
            info.source = source.into();
            let (_, plans) = video_plan(&info, 1).unwrap();
            assert_eq!(plans.len(), 1, "{source}");
            assert_eq!(plans[0].video_urls, ["middle"], "{source}");
            assert_eq!(video_plan(&info, 2).unwrap().1[0].video_urls, ["low"]);
        }
        info.quality_options.clear();
        assert_eq!(video_plan(&info, 0).unwrap().1[0].video_urls[0], "high");
        assert!(video_plan(&info, 1).is_err());
    }
}

#[cfg(test)]
mod jm_tests {
    use super::*;

    #[test]
    fn stage_cleans_cancelled_incomplete_and_never_overwrites() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("_tmp_jm_stage_{}_{nonce}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let target = root.join("漫画");
        let stop = AtomicBool::new(false);
        for (expected, cancelled) in [(0, false), (2, false), (1, true)] {
            stop.store(cancelled, Ordering::Relaxed);
            let staging = StagedManga::create(&target).unwrap();
            let path = staging.path.clone();
            write_picture(&path.join("0001.jpg"), b"sample").unwrap();
            assert!(staging.publish(&target, expected, &stop).is_err());
            assert!(!target.exists() && !path.exists());
        }
        stop.store(false, Ordering::Relaxed);
        fs::create_dir(&target).unwrap();
        let sentinel = target.join("keep.jpg");
        write_picture(&sentinel, b"existing").unwrap();
        assert!(write_picture(&sentinel, b"changed").is_err());
        let staging = StagedManga::create(&target).unwrap();
        write_picture(&staging.path.join("0001.png"), b"one").unwrap();
        write_picture(&staging.path.join("0002.webp"), b"two").unwrap();
        let published = staging.publish(&target, 2, &stop).unwrap();
        assert_eq!(published, root.join("漫画_1"));
        assert_eq!(count_manga_pages(&published).unwrap(), 2);
        assert_eq!(fs::read(&sentinel).unwrap(), b"existing");
        fs::remove_dir_all(root).unwrap();
    }
}
