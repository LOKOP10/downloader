use super::{library, AppState};
use chrono::Local;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use vdl_core::applog;
use vdl_core::library::{
    check_manga_books, check_videos_health, discover_books, find_downloaded_cover,
    import_yiejian_json, is_video_file_entry, norm_path_key, remove_manga_entry,
    remove_video_entry, scan_pages, scan_videos, update_manga, update_videos, MangaBook, VideoEntry,
};
use vdl_core::media_tools::find_ffmpeg;

pub(super) fn handle(state: &AppState, cmd: &str, params: Value) -> Result<Value, String> {
    let video_lib = || state.video_lib_path();
    let manga_lib = || state.manga_lib_path();
    let base_dir = &state.rt_paths.app_base_dir;
    let path = || params["path"].as_str().unwrap_or("");
    let folder = || params["folder"].as_str().unwrap_or("");
    let delete_disk = || params["delete_disk"].as_bool().unwrap_or(false);
    match cmd {
        "library.videos.load" | "library.videos.reload" => library::build_videos_load_json(state),
        "library.videos.add_files" => {
            let mut paths = Vec::new();
            if let Some(inputs) = params["paths"].as_array() {
                for input in inputs.iter().filter_map(Value::as_str).map(PathBuf::from) {
                    if input.is_dir() {
                        if let Ok(found) = scan_videos(&input) {
                            paths.extend(found);
                        }
                    } else if input.is_file() {
                        paths.push(input);
                    }
                }
            }
            add_videos(state, paths, None)
        }
        "library.videos.scan" => {
            let folder = Path::new(folder());
            let paths = scan_videos(folder).map_err(|e| e.to_string())?;
            add_videos(state, paths, Some(folder))
        }
        "library.videos.check_files" => {
            let dl_dir = PathBuf::from(state.config.snapshot().download_path);
            let ffmpeg = find_ffmpeg(base_dir);
            let report = check_videos_health(&video_lib(), base_dir, Some(&dl_dir), ffmpeg.as_deref())?;
            applog::info(
                "library.video",
                format!(
                    "视频库体检完成: 新增 {} / 移除 {} / 离线跳过 {} / 补封面 {} / 共 {}",
                    report.added, report.removed, report.offline, report.updated_covers, report.total
                ),
            );
            Ok(json!({ "report": report }))
        }
        "library.videos.favorite" => {
            let key = norm_path_key(Path::new(path()));
            let favorite = update_videos(&video_lib(), |doc| {
                let Some(video) = doc.videos.iter_mut().find(|v| norm_path_key(Path::new(&v.path)) == key) else {
                    return Ok((false, false));
                };
                let next = params["favorite"].as_bool().unwrap_or(!video.favorite);
                let changed = next != video.favorite;
                video.favorite = next;
                Ok((next, changed))
            })?;
            Ok(json!({ "favorite": favorite }))
        }
        "library.videos.progress" => {
            let pos = params["position_ms"].as_u64().unwrap_or(0);
            let dur = params["duration_ms"].as_u64().unwrap_or(0);
            update_videos(&video_lib(), |doc| {
                let Some(video) = doc.videos.iter_mut().find(|v| v.path == path()) else {
                    return Ok(((), false));
                };
                let timestamp = Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
                let duration = if dur > 0 { dur } else { video.duration_ms };
                let changed = pos != video.position_ms || duration != video.duration_ms || timestamp != video.last_played;
                video.position_ms = pos;
                video.duration_ms = duration;
                video.last_played = timestamp;
                Ok(((), changed))
            })?;
            Ok(json!({}))
        }
        "library.videos.remove" => {
            let out = remove_video_entry(&video_lib(), base_dir, path(), delete_disk())?;
            applog::info("library.video", format!("移出本地视频 (delete_disk={}): {}", delete_disk(), path()));
            Ok(json!({
                "ok": true,
                "deleted_disk": out.deleted_disk,
                "removed_extras": out.removed_extras,
                "cover_warnings": out.cover_warnings,
            }))
        }
        "library.videos.prune_missing" => {
            let removed = update_videos(&video_lib(), |doc| {
                let before = doc.videos.len();
                doc.videos.retain(|v| Path::new(&v.path).is_file());
                let removed = before - doc.videos.len();
                Ok((removed, removed > 0))
            })?;
            applog::info("library.video", format!("清理失效视频记录: 移除 {removed} 条"));
            Ok(json!({ "removed": removed }))
        }
        "library.manga.load" | "library.manga.reload" => library::build_manga_load_json(state),
        "library.manga.add" => add_manga(state, Path::new(folder()), &params),
        "library.manga.check_files" => {
            let report = check_manga_books(&manga_lib())?;
            applog::info(
                "library.manga",
                format!(
                    "漫画书架检查完成: 已刷新 {} / 不可用 {} / 共 {}",
                    report.refreshed, report.unavailable, report.total
                ),
            );
            Ok(json!({ "report": report }))
        }
        "library.manga.import_yiejian" => {
            let (added, doc) = import_yiejian_json(&manga_lib(), Path::new(path()))?;
            applog::info("library.manga", format!("导入页间 library.json: 新增 {added} 本，书架共 {} 本", doc.books.len()));
            Ok(json!({ "added": added, "total": doc.books.len() }))
        }
        "library.manga.preferences" => update_manga(&manga_lib(), |doc| {
            if let Some(fit) = params["fit"].as_str() {
                doc.preferences.fit = fit.to_string();
            }
            if let Some(rtl) = params["rtl"].as_bool() {
                doc.preferences.rtl = rtl;
            }
            if let Some(paper) = params["paper"].as_bool() {
                doc.preferences.paper = paper;
            }
            doc.preferences.sanitize();
            Ok((json!({ "preferences": doc.preferences }), true))
        }),
        "library.manga.remove" => {
            let dl_root = PathBuf::from(state.config.snapshot().download_path);
            let out = remove_manga_entry(&manga_lib(), Some(&dl_root), folder(), delete_disk())?;
            applog::info("library.manga", format!("移出漫画书架 (delete_disk={}): {}", delete_disk(), folder()));
            Ok(json!({ "ok": true, "deleted_disk": out.deleted_disk }))
        }
        "library.manga.pages" => {
            let pages = scan_pages(Path::new(folder())).map_err(|e| e.to_string())?;
            let urls: Vec<_> = pages.into_iter().map(|p| state.media_proxy.register_local_file(p)).collect();
            Ok(json!({ "pages": urls }))
        }
        "library.manga.progress" => {
            let page_index = params["page_index"].as_u64().unwrap_or(0) as usize;
            let favorite = params["favorite"].as_bool();
            update_manga(&manga_lib(), |doc| {
                let Some(book) = doc.books.iter_mut().find(|b| b.folder == folder()) else {
                    return Ok(((), false));
                };
                book.page_index = page_index;
                if let Some(fav) = favorite {
                    book.favorite = fav;
                }
                book.last_read = Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
                Ok(((), true))
            })?;
            Ok(json!({}))
        }
        _ => Err(format!("未知 IPC 命令: {cmd}")),
    }
}

fn add_videos(state: &AppState, paths: Vec<PathBuf>, folder: Option<&Path>) -> Result<Value, String> {
    let result = update_videos(&state.video_lib_path(), |doc| {
        if let Some(folder) = folder {
            let key = norm_path_key(folder);
            if !doc.folders.iter().any(|f| norm_path_key(Path::new(f)) == key) {
                doc.folders.push(folder.to_string_lossy().into_owned());
            }
        }
        let mut seen: HashSet<_> = doc.videos.iter().map(|v| norm_path_key(Path::new(&v.path))).collect();
        let mut fresh = Vec::new();
        for path in paths {
            if !path.is_file() || !is_video_file_entry(&path, "") || !seen.insert(norm_path_key(&path)) {
                continue;
            }
            fresh.push(VideoEntry {
                path: path.to_string_lossy().into_owned(),
                title: path.file_stem().and_then(|s| s.to_str()).unwrap_or("video").to_string(),
                folder: path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                cover: find_downloaded_cover(&path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                ..Default::default()
            });
        }
        let added = fresh.len();
        if added > 0 {
            fresh.reverse();
            fresh.append(&mut doc.videos);
            doc.videos = fresh;
        }
        Ok(((added, doc.videos.len()), added > 0 || folder.is_some()))
    })?;
    let (added, total) = result;
    applog::info("library.video", format!("添加本地视频: 新增 {added} 部，当前共 {total} 部"));
    Ok(json!({ "added": added, "total": total }))
}

fn add_manga(state: &AppState, folder: &Path, params: &Value) -> Result<Value, String> {
    let as_root = params["library_root"].as_bool().unwrap_or(false);
    let title_hint = params["title"].as_str().unwrap_or("").trim();
    let discovered = discover_books(folder, as_root).map_err(|e| e.to_string())?;
    let Some((first_folder, _)) = discovered.first() else {
        return Err(if as_root {
            "所选目录下没有找到包含图片的子文件夹".into()
        } else {
            "所选目录未找到图片页".into()
        });
    };
    let first_folder = first_folder.to_string_lossy().into_owned();
    let (added, total) = update_manga(&state.manga_lib_path(), |doc| {
        let mut added = 0;
        for (book_dir, pages) in discovered {
            if !book_dir.is_dir() {
                continue;
            }
            let key = norm_path_key(&book_dir);
            if let Some(book) = doc.books.iter_mut().find(|b| norm_path_key(Path::new(&b.folder)) == key) {
                book.page_count = pages.len();
                if !as_root && !title_hint.is_empty() && book.title.trim().is_empty() {
                    book.title = title_hint.to_string();
                }
                continue;
            }
            let title = if !as_root && !title_hint.is_empty() {
                title_hint
            } else {
                book_dir.file_name().and_then(|s| s.to_str()).unwrap_or("漫画")
            };
            doc.books.insert(0, MangaBook {
                folder: book_dir.to_string_lossy().into_owned(),
                title: title.to_string(),
                page_count: pages.len(),
                ..Default::default()
            });
            added += 1;
        }
        Ok(((added, doc.books.len()), true))
    })?;
    applog::info("library.manga", format!("添加漫画目录 [{}]: 新增 {added} 本，书架共 {total} 本", folder.display()));
    Ok(json!({ "added": added, "first_folder": first_folder }))
}
