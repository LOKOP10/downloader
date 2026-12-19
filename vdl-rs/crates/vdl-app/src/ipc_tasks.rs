use super::parse::{effective_cookie_for_info, media_info_from_ipc};
use super::AppState;
use chrono::{DateTime, Local};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vdl_core::applog;
use vdl_core::config::AppConfig;
use vdl_core::download_plan::build_download_candidates;
use vdl_core::downloader::{copy_file_to_clipboard, DownloadCandidate, EnqueueRequest};
use vdl_core::library::{
    find_downloaded_cover, load_library_json, norm_path_key, remove_manga_entry, MangaLibraryDoc,
    VideoLibraryDoc,
};
use vdl_core::models::{sanitize_filename_part, TaskStatus, VideoInfo};
use vdl_core::transport::cleanup_temp_artifacts;
use vdl_parsers::parse_block_reason;

pub(super) async fn handle(state: Arc<AppState>, cmd: &str, params: Value) -> Result<Value, String> {
    match cmd {
        "download.enqueue" => enqueue_download(&state, params),
        "download.enqueue_cover" => enqueue_cover(&state, params),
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

fn enqueue_download(state: &AppState, params: Value) -> Result<Value, String> {
    let info = media_info_from_ipc(&params)?;
    let selected_idx = params["quality_index"].as_u64().unwrap_or(0) as usize;
    let live_as_gif = params["live_as_gif"].as_bool().unwrap_or(false);
    let cfg = state.config.snapshot();
    let target_dir = PathBuf::from(&cfg.download_path);
    let cookie = effective_cookie_for_info(state, &info);
    if info.is_image && !info.image_urls.is_empty() {
        return enqueue_image_album_downloads(state, &info, &target_dir, &cfg, &cookie, live_as_gif);
    }
    enqueue_video_download(state, &info, &target_dir, &cfg, &cookie, selected_idx)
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

fn enqueue_cover(state: &AppState, params: Value) -> Result<Value, String> {
    let info = media_info_from_ipc(&params)?;
    if info.cover_url.is_empty() {
        return Err("该作品没有可下载的封面地址".into());
    }
    let cfg = state.config.snapshot();
    let base_dir = PathBuf::from(&cfg.download_path);
    let stem = build_stem(&info, &cfg.naming_rule);
    let save_path = unique_path(&base_dir.join(format!("{stem}_cover.jpg")));
    let task = state.downloader.enqueue(EnqueueRequest {
        name: format!("{} · 封面", info.safe_title(38)),
        quality: "封面图".into(),
        save_path,
        cookie: String::new(),
        cover_url: String::new(),
        convert_to_gif: false,
        gif_path: None,
        plans: vec![DownloadCandidate {
            video_urls: vec![info.cover_url],
            ..Default::default()
        }],
    });
    Ok(json!({ "task": task }))
}

async fn delete_task_file(state: Arc<AppState>, params: Value) -> Result<Value, String> {
    let tid = params["task_id"].as_str().unwrap_or("").to_string();
    let raw_path = params["path"].as_str().unwrap_or("").trim();
    if raw_path.is_empty() {
        return Err("删除路径为空".into());
    }
    let path = PathBuf::from(raw_path);
    if !path.is_absolute() {
        return Err("拒绝删除非绝对路径".into());
    }
    tokio::task::spawn_blocking(move || {
        let dl_root = PathBuf::from(state.config.snapshot().download_path);
        if path_has_symlink_component(&path) {
            return Err("拒绝删除符号链接路径".into());
        }
        let resolved_path = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if resolved_path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err("拒绝删除包含上级目录跳转的路径".into());
        }
        let path_key = norm_path_key(&resolved_path);
        let raw_path_key = norm_path_key(&path);
        let root_path = fs::canonicalize(&dl_root).unwrap_or(dl_root.clone());
        let root_key = norm_path_key(&root_path);
        let in_download_root = {
            !root_key.is_empty()
                && path_key != root_key
                && path_key.starts_with(&format!("{}\\", root_key.trim_end_matches('\\')))
        };
        let task_match = state
            .downloader
            .all_tasks()
            .iter()
            .any(|task| {
                let key = norm_path_key(Path::new(&task.save_path));
                key == path_key || key == raw_path_key
            });
        let manga_match = load_library_json::<MangaLibraryDoc>(&state.manga_lib_path())
            .ok()
            .is_some_and(|doc| {
                doc.books
                    .iter()
                    .any(|book| {
                        let key = norm_path_key(Path::new(&book.folder));
                        key == path_key || key == raw_path_key
                    })
            });
        let video_match = load_library_json::<VideoLibraryDoc>(&state.video_lib_path())
            .ok()
            .is_some_and(|doc| {
                doc.videos
                    .iter()
                    .any(|video| {
                        let key = norm_path_key(Path::new(&video.path));
                        key == path_key || key == raw_path_key
                    })
            });
        if !in_download_root && !task_match && !manga_match && !video_match {
            return Err("拒绝删除下载目录和媒体库之外的文件".into());
        }
        if resolved_path.is_dir() {
            remove_manga_entry(
                &state.manga_lib_path(),
                Some(&dl_root),
                &path.to_string_lossy(),
                true,
            )?;
        } else {
            if resolved_path.is_file() {
                fs::remove_file(&resolved_path).map_err(|e| format!("删除文件失败: {e}"))?;
            }
            cleanup_temp_artifacts(&resolved_path);
            if let Some(cover) = find_downloaded_cover(&resolved_path) {
                let _ = fs::remove_file(cover);
            }
            let cover_plain = resolved_path.with_extension("jpg");
            if cover_plain.is_file() && resolved_path != cover_plain {
                let _ = fs::remove_file(cover_plain);
            }
        }
        state.downloader.remove_task(&tid);
        state.downloaded_index.lock().unwrap().take();
        applog::info("download", format!("已从磁盘删除任务源文件: {}", resolved_path.display()));
        Ok(json!({ "deleted": true }))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(windows)]
fn path_has_symlink_component(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    path.ancestors().any(|part| {
        fs::symlink_metadata(part)
            .map(|metadata| {
                metadata.file_type().is_symlink()
                    || (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            })
            .unwrap_or(false)
    })
}

#[cfg(not(windows))]
fn path_has_symlink_component(path: &Path) -> bool {
    path.ancestors().any(|part| {
        fs::symlink_metadata(part)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false)
    })
}

pub(super) fn create_album_dir(target: &Path) -> Result<PathBuf, String> {
    let parent = target.parent().ok_or("图集目标缺少父目录")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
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
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists || path.exists() => continue,
            Err(e) => return Err(format!("提交下载目录失败: {e}")),
        }
    }
    Err("同名下载目录过多".into())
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
