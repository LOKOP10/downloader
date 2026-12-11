use super::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use vdl_core::library::{
    collect_video_extras, cover_cache_file, ensure_library_video_cover, first_manga_page,
    load_library_json, MangaLibraryDoc, VideoLibraryDoc,
};

pub(super) fn build_videos_load_json(state: &AppState) -> Result<Value, String> {
    let doc: VideoLibraryDoc = load_library_json(&state.video_lib_path())?;
    let base = &state.rt_paths.app_base_dir;
    let mut items = Vec::with_capacity(doc.videos.len());
    for entry in doc.videos {
        let video = PathBuf::from(&entry.path);
        let size = fs::metadata(&video).ok().filter(|m| m.is_file()).map(|m| m.len());
        let exists = size.is_some();
        let (play_url, extras) = if exists {
            let extras = collect_video_extras(base, &video, &entry.cover);
            (state.media_proxy.register_local_file(video), extras)
        } else {
            (String::new(), Vec::new())
        };
        let cover_url = extras
            .first()
            .map(|cover| state.media_proxy.register_local_file(cover.clone()))
            .unwrap_or_default();
        items.push(json!({
            "entry": entry,
            "exists": exists,
            "file_size": size.unwrap_or(0),
            "extra_cover_count": extras.len(),
            "play_url": play_url,
            "cover_url": cover_url,
            "needs_cover": exists && extras.is_empty(),
        }));
    }
    Ok(json!({ "folders": doc.folders, "items": items }))
}

pub(super) fn build_manga_load_json(state: &AppState) -> Result<Value, String> {
    let mut doc: MangaLibraryDoc = load_library_json(&state.manga_lib_path())?;
    doc.preferences.sanitize();
    let mut books = Vec::with_capacity(doc.books.len());
    for book in doc.books {
        let folder = Path::new(&book.folder);
        let exists = folder.is_dir();
        let cover_url = if exists {
            first_manga_page(folder)
                .ok()
                .flatten()
                .map(|page| state.media_proxy.register_local_file(page))
                .unwrap_or_default()
        } else {
            String::new()
        };
        books.push(json!({ "book": book, "cover_url": cover_url, "exists": exists }));
    }
    Ok(json!({ "books": books, "preferences": doc.preferences }))
}

pub(super) async fn video_cover(state: &AppState, path: &str) -> Result<Value, String> {
    static COVER_SLOTS: Semaphore = Semaphore::const_new(2);

    if path.trim().is_empty() {
        return Err("视频路径为空".into());
    }
    let library = state.video_lib_path();
    let base = state.rt_paths.app_base_dir.clone();
    let proxy = state.media_proxy.clone();
    let path = path.to_owned();
    // 同一路径的请求排队，后续请求会在进入 FFmpeg 前复用缓存。
    let guard = cover_request_lock(cover_cache_file(&base, &path)).lock_owned().await;
    let permit = COVER_SLOTS.acquire().await.map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || {
        let (_guard, _permit) = (guard, permit);
        let cover_url = ensure_library_video_cover(&library, &base, &path)?
            .map(|cover| proxy.register_local_file(cover))
            .unwrap_or_default();
        Ok(json!({ "cover_url": cover_url }))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn cover_request_lock(path: PathBuf) -> Arc<AsyncMutex<()>> {
    type RequestLocks = HashMap<PathBuf, Weak<AsyncMutex<()>>>;
    static LOCKS: OnceLock<Mutex<RequestLocks>> = OnceLock::new();

    let mut locks = LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(&path).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(AsyncMutex::new(()));
    locks.insert(path, Arc::downgrade(&lock));
    lock
}
