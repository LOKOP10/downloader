//! WebView2 <-> Rust Tokio 异步 JSON-RPC 桥接（全功能对齐 Python 原版全部页面与操作）。
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use vdl_core::applog;
use vdl_core::clipboard::read_clipboard_text;
use vdl_core::config::{resolve_theme_dark, system_prefers_dark, AppConfig, ConfigStore};
use vdl_core::domain::platform_of;
use vdl_core::downloader::{copy_file_to_clipboard, DownloadCandidate, DownloadManager, EnqueueRequest};
use vdl_core::http_pool::{read_profile_cookie_cache, HttpPool};
use vdl_core::library::{
    check_manga_books, check_videos_health, collect_video_extras, cover_cache_file,
    discover_books, find_downloaded_cover, import_yiejian_json, is_video_file_entry,
    load_json_or_default, norm_path_key, remove_manga_entry, remove_video_entry,
    safe_remove_manga_dir, save_json_atomic, scan_pages, scan_videos, MangaBook,
    MangaLibraryDoc, VideoEntry, VideoLibraryDoc,
};
use vdl_core::media_proxy::MediaProxyServer;
use vdl_core::media_tools::{
    convert_media_ffmpeg, download_ffmpeg_bundle, download_ffmpeg_bundle_with_progress,
    export_raw_frames_range, export_video_frames, extract_cover_frame, find_ffmpeg, find_ffprobe,
    mp4_to_gif, mp4_to_gif_advanced, parse_time_sec, probe_video, Mp4ToGifOptions,
    RawFramesOptions,
};
use vdl_core::models::{
    parse_preview_meta, sanitize_filename_part, scan_downloaded_ids, select_preview_option,
    DownloadTaskInfo, DownloadedIndex, TaskStatus, VideoInfo,
};
use vdl_core::paths::RuntimePaths;
use vdl_core::proxy::{ProxyManager, ProxyMode};
use vdl_core::transport::cleanup_temp_artifacts;
use vdl_parsers::other_sites::try_parse_jm;
use vdl_parsers::sidecar::{call_sidecar, call_sidecar_streaming, find_sidecar_python};
use vdl_parsers::{extract_sniffable_link, parse_share, SiteContext};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Debug, Deserialize)]
pub struct IpcRequest {
    pub id: u64,
    pub cmd: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct IpcResponse {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct AppState {
    pub config: ConfigStore,
    pub rt_paths: RuntimePaths,
    pub proxy: ProxyManager,
    pub pool: HttpPool,
    pub downloader: DownloadManager,
    pub media_proxy: MediaProxyServer,
    pub boot_ms: f64,
    pub event_tx: tokio::sync::broadcast::Sender<Value>,
    pub tool_cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    pub suppressed_clipboard: Arc<Mutex<Vec<(String, std::time::Instant)>>>,
}

impl AppState {
    pub fn push_event(&self, kind: &str, mut body: Value) {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("type".into(), Value::String(kind.to_string()));
        }
        let _ = self.event_tx.send(body);
    }

    pub fn register_tool_cancel(&self, job_id: &str) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        self.tool_cancels
            .lock()
            .unwrap()
            .insert(job_id.to_string(), flag.clone());
        flag
    }

    pub fn cancel_tool(&self, job_id: &str) -> bool {
        if let Some(flag) = self.tool_cancels.lock().unwrap().get(job_id) {
            flag.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn suppress_clipboard_text(&self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let mut guard = self.suppressed_clipboard.lock().unwrap();
        guard.retain(|(_, ts)| now.duration_since(*ts).as_secs() < 6);
        guard.push((trimmed.to_string(), now));
        if let Some(link) = extract_sniffable_link(trimmed) {
            guard.push((link.dedup_key, now));
        }
        if guard.len() > 32 {
            let drain = guard.len() - 32;
            guard.drain(..drain);
        }
    }

    pub fn consume_clipboard_suppressed(&self, text: &str, dedup_key: &str) -> bool {
        let trimmed = text.trim();
        let now = std::time::Instant::now();
        let mut guard = self.suppressed_clipboard.lock().unwrap();
        guard.retain(|(_, ts)| now.duration_since(*ts).as_secs() < 6);
        let is_match = |s: &String| s == trimmed || (!dedup_key.is_empty() && s == dedup_key);
        let matched = guard.iter().any(|(s, _)| is_match(s));
        if matched {
            guard.retain(|(s, _)| !is_match(s));
        }
        matched
    }

    pub fn remove_tool_cancel(&self, job_id: &str) {
        self.tool_cancels.lock().unwrap().remove(job_id);
    }

    pub fn site_ctx(&self) -> SiteContext {
        SiteContext::from_config(&self.config.snapshot(), &self.rt_paths)
    }

    pub fn video_lib_path(&self) -> PathBuf {
        self.rt_paths.app_base_dir.join("video_library.json")
    }

    pub fn manga_lib_path(&self) -> PathBuf {
        self.rt_paths.app_base_dir.join("manga_library.json")
    }

    /// 单个视频下载完成后：自动入库本地视频库（若非封面）+ 剪贴板复制。
    pub fn on_task_completed(&self, task: &DownloadTaskInfo) {
        let path = PathBuf::from(&task.save_path);
        if is_video_file_entry(&path, &task.name) && path.is_file() {
            let lib_path = self.video_lib_path();
            let mut doc: VideoLibraryDoc = load_json_or_default(&lib_path);
            let exists = doc
                .videos
                .iter()
                .any(|v| v.path.eq_ignore_ascii_case(&task.save_path));
            if !exists {
                let folder = path
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                doc.videos.insert(
                    0,
                    VideoEntry {
                        path: task.save_path.clone(),
                        title: task.name.clone(),
                        folder,
                        ..Default::default()
                    },
                );
                doc.revision += 1;
                let _ = save_json_atomic(&lib_path, &doc);
            }
        }
        if task.convert_to_gif {
            let gif = PathBuf::from(&task.gif_path);
            if gif.is_file() && self.config.snapshot().auto_copy_file {
                let _ = copy_file_to_clipboard(&gif);
                return;
            }
        }
        if self.config.snapshot().auto_copy_file && path.is_file() {
            let _ = copy_file_to_clipboard(&path);
        }
    }

    pub fn account_statuses(&self) -> Value {
        let c = self.config.snapshot();
        let pr = SiteContext::effective_profile_root(&c, &self.rt_paths);
        let has_prof = |dir_name: &str, domain: &str| -> bool {
            let p = pr.join(dir_name);
            p.join("Default").is_dir() || !read_profile_cookie_cache(&p, domain).is_empty()
        };
        let has_ck = |val: &str, dir_name: &str, domain: &str| -> bool {
            !val.trim().is_empty() || !read_profile_cookie_cache(&pr.join(dir_name), domain).is_empty()
        };
        json!({
            "douyin": { "cookie": has_ck(&c.cookie, "edge_profile", "douyin.com"), "profile": has_prof("edge_profile", "douyin.com") },
            "x": { "cookie": has_ck(&c.x_cookie, "edge_profile_x", "x.com"), "profile": has_prof("edge_profile_x", "x.com") },
            "instagram": { "cookie": has_ck(&c.ins_cookie, "edge_profile_ins", "instagram.com"), "profile": has_prof("edge_profile_ins", "instagram.com") },
            "bilibili": { "cookie": has_ck(&c.bili_cookie, "edge_profile_bili", "bilibili.com"), "profile": has_prof("edge_profile_bili", "bilibili.com") },
            "xiaohongshu": { "cookie": has_ck(&c.xhs_cookie, "edge_profile_xhs", "xiaohongshu.com"), "profile": has_prof("edge_profile_xhs", "xiaohongshu.com") },
            "jmcomic": { "cookie": has_ck(&c.jm_cookie, "edge_profile_jm", "18comic.vip"), "profile": has_prof("edge_profile_jm", "18comic.vip") },
            "youtube": { "cookie": has_ck(&c.yt_cookie, "edge_profile_yt", "youtube.com"), "profile": has_prof("edge_profile_yt", "youtube.com") },
        })
    }
}

pub async fn dispatch_ipc(state: Arc<AppState>, req: IpcRequest) -> IpcResponse {
    let id = req.id;
    let res = handle_cmd(state, &req.cmd, req.params).await;
    match res {
        Ok(data) => IpcResponse {
            id,
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(err) => IpcResponse {
            id,
            ok: false,
            data: None,
            error: Some(err),
        },
    }
}

async fn handle_cmd(state: Arc<AppState>, cmd: &str, params: Value) -> Result<Value, String> {
    match cmd {
        "app.init" => {
            let cfg = state.config.snapshot();
            let (proxy_desc, _) = state.proxy.describe();
            let ff = find_ffmpeg(&state.rt_paths.app_base_dir);
            let fp = find_ffprobe(&state.rt_paths.app_base_dir);
            let sidecar_ok = find_sidecar_python(&state.rt_paths.app_base_dir).is_some();
            applog::info(
                "init",
                format!(
                    "前端连接就绪: sidecar={sidecar_ok}, ffmpeg={}",
                    ff.is_some()
                ),
            );
            let sys_theme = if system_prefers_dark() { "dark" } else { "light" };
            let res_theme = if resolve_theme_dark(&cfg.theme) { "dark" } else { "light" };
            let log_dir = applog::log_file_path()
                .and_then(|p| p.parent().map(|d| d.to_string_lossy().into_owned()))
                .unwrap_or_default();
            Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "boot_ms": (state.boot_ms * 100.0).round() / 100.0,
                "config": cfg,
                "system_theme": sys_theme,
                "resolved_theme": res_theme,
                "proxy_desc": proxy_desc,
                "ffmpeg_path": ff.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                "ffprobe_path": fp.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                "sidecar_ready": sidecar_ok,
                "accounts": state.account_statuses(),
                "log_path": applog::log_file_path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                "log_dir": log_dir,
                "media_proxy_url": state.media_proxy.base_url(),
                "tasks": state.downloader.all_tasks(),
            }))
        }

        "parse.share" => {
            let text = params["text"].as_str().unwrap_or("");
            let ctx = state.site_ctx();
            let t0 = std::time::Instant::now();
            let info = match parse_share(&state.pool, text, &ctx).await {
                Ok(v) => v,
                Err(e) => {
                    applog::error("parse", format!("解析失败: {e}"));
                    return Err(e);
                }
            };
            let elapsed_ms = t0.elapsed().as_millis() as u64;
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

            let plat = platform_of(&info.play_url, &info.source);
            let cookie = plat.map(|p| ctx.cookie_for(p)).unwrap_or("");
            let (preview_urls, recommended_preview) = build_preview_options_json(&state, &info, cookie, 0);
            let cover_proxy = if let Some(cached) = cached_jm_cover_if_exists(&state.rt_paths.app_base_dir, &info.cover_url) {
                state.media_proxy.register_local_file(cached)
            } else if !info.cover_url.is_empty() && !info.cover_url.starts_with("jmcover://") {
                state
                    .media_proxy
                    .register(vec![info.cover_url.clone()], cookie, "image/jpeg")
            } else {
                String::new()
            };
            let image_proxies: Vec<String> = info
                .image_urls
                .iter()
                .map(|iu| state.media_proxy.register(vec![iu.clone()], cookie, "image/jpeg"))
                .collect();

            let (proxy_desc, _) = state.proxy.describe();

            Ok(json!({
                "info": info,
                "elapsed_ms": elapsed_ms,
                "proxy_desc": proxy_desc,
                "preview_options": preview_urls,
                "recommended_preview": recommended_preview,
                "cover_proxy": cover_proxy,
                "image_proxies": image_proxies,
            }))
        }

        "preview.select" => {
            let info: VideoInfo = serde_json::from_value(params["info"].clone())
                .map_err(|e| format!("参数 info 无效: {e}"))?;
            let idx = params["quality_index"].as_u64().unwrap_or(0) as usize;
            let ctx = state.site_ctx();
            let plat = platform_of(&info.play_url, &info.source);
            let cookie = plat.map(|p| ctx.cookie_for(p)).unwrap_or("");
            let (_, rec) = build_preview_options_json(&state, &info, cookie, idx);
            Ok(rec)
        }

        "preview.jm_open" => {
            let spec = params["spec"].as_str().unwrap_or("").to_string();
            let cfg = state.config.snapshot();
            let out = call_sidecar(
                &state.rt_paths.app_base_dir,
                "jm_preview_open",
                json!({
                    "spec": spec,
                    "jm_cookie": cfg.jm_cookie,
                    "proxy_mode": cfg.proxy_mode,
                    "proxy_value": cfg.proxy_value,
                }),
                60,
            )
            .await?;
            Ok(out)
        }

        "preview.jm_cover" => {
            let raw = params["cover_url"]
                .as_str()
                .or_else(|| params["album_id"].as_str())
                .unwrap_or("");
            let normalized = if raw.starts_with("jmcover://") {
                raw.to_string()
            } else {
                format!("jmcover://{raw}")
            };
            let cover_proxy = match ensure_jm_cover_cached(&state, &normalized).await? {
                Some(p) => state.media_proxy.register_local_file(p),
                None => String::new(),
            };
            Ok(json!({ "cover_proxy": cover_proxy }))
        }

        "preview.jm_page" => {
            let session_id = params["session_id"].as_str().unwrap_or("");
            let chapter = params["chapter"].as_u64().unwrap_or(0);
            let page = params["page"].as_u64().unwrap_or(0);
            let cfg = state.config.snapshot();
            let cache_dir = state.rt_paths.app_base_dir.join("_preview_cache");
            let out = call_sidecar(
                &state.rt_paths.app_base_dir,
                "jm_preview_page",
                json!({
                    "session_id": session_id,
                    "chapter": chapter,
                    "page": page,
                    "cache_dir": cache_dir.to_string_lossy(),
                    "proxy_mode": cfg.proxy_mode,
                    "proxy_value": cfg.proxy_value,
                }),
                60,
            )
            .await?;
            let path = out["path"].as_str().unwrap_or("");
            if path.is_empty() {
                return Err("未能解码禁漫页面".into());
            }
            let image_url = state.media_proxy.register_local_file(PathBuf::from(path));
            Ok(json!({
                "image_url": image_url,
                "chapter": out["chapter"],
                "page": out["page"],
                "page_count": out["page_count"],
                "chapter_title": out["chapter_title"],
            }))
        }

        "download.enqueue" => {
            let info: VideoInfo = serde_json::from_value(params["info"].clone())
                .map_err(|e| format!("参数 info 无效: {e}"))?;
            let selected_idx = params["quality_index"].as_u64().unwrap_or(0) as usize;
            let live_as_gif = params["live_as_gif"].as_bool().unwrap_or(false);
            let is_batch = params["is_batch"].as_bool().unwrap_or(false);
            let batch_author = params["batch_author"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&info.author);
            let cfg = state.config.snapshot();
            let ctx = state.site_ctx();
            let plat = platform_of(&info.play_url, &info.source);
            let cookie = plat.map(|p| ctx.cookie_for(p).to_string()).unwrap_or_default();

            let base_dir = PathBuf::from(&cfg.download_path);
            let target_dir = resolve_download_dir(
                &base_dir,
                cfg.create_author_folder,
                is_batch,
                batch_author,
            );

            // 禁漫天堂特殊走 jmcomic 切片解码异步后台下载并自动加入书架
            if info.source.eq_ignore_ascii_case("jmcomic") {
                let jm_id = info.aweme_id.clone();
                let (kind, _) = try_parse_jm(&jm_id).unwrap_or(("album", jm_id.clone()));
                let spec = if info.play_url.starts_with("jmcomic://") {
                    info.play_url.clone()
                } else {
                    format!("jmcomic://{kind}/{jm_id}")
                };
                let folder_name = build_jmcomic_folder_name(&info, &jm_id);
                let staging_dir = target_dir.join(format!(
                    ".jm_tmp_{}_{}",
                    folder_name,
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0)
                ));
                let _ = fs::remove_dir_all(&staging_dir);
                let staging_str = staging_dir.to_string_lossy().into_owned();
                let ext_task = state.downloader.insert_external_task(
                    &info.safe_title(48),
                    "禁漫本子",
                    &spec,
                );
                applog::info("jmcomic", format!("入队禁漫下载: {} ({spec})", info.safe_title(40)));
                let tid = ext_task.task_id.clone();
                let st = state.clone();
                let title_snap = info.title.clone();
                let jm_cookie = ctx.jm_cookie.clone();
                let proxy_mode = cfg.proxy_mode.clone();
                let proxy_value = cfg.proxy_value.clone();
                let cancel_tok = state.downloader.external_cancel_token(&tid);

                tokio::spawn(async move {
                    struct StagingCleanup(PathBuf, bool);
                    impl Drop for StagingCleanup {
                        fn drop(&mut self) {
                            if !self.1 {
                                let _ = fs::remove_dir_all(&self.0);
                            }
                        }
                    }
                    let mut guard = StagingCleanup(staging_dir.clone(), false);
                    let dl = st.downloader.clone();
                    let tid_p = tid.clone();
                    let out_res = call_sidecar_streaming(
                        &st.rt_paths.app_base_dir,
                        "download_jmcomic",
                        json!({
                            "spec": spec,
                            "save_dir": staging_str,
                            "jm_cookie": jm_cookie,
                            "proxy_mode": proxy_mode,
                            "proxy_value": proxy_value,
                        }),
                        cancel_tok.clone(),
                        move |done, total, _| {
                            dl.update_external_progress(&tid_p, done, total);
                        },
                    )
                    .await;
                    let cancelled = cancel_tok.as_ref().is_some_and(|c| c.load(Ordering::Relaxed));
                    if cancelled {
                        drop(guard);
                        applog::warn("jmcomic", format!("禁漫下载已取消并清理暂存目录 ({tid})"));
                        st.downloader.finish_external_task(&tid, None, Some("已取消"));
                        return;
                    }
                    match out_res {
                        Ok(_) => {
                            let final_dir = unique_dir_path(&target_dir.join(&folder_name));
                            if let Err(e) = fs::rename(&staging_dir, &final_dir) {
                                drop(guard);
                                let msg = format!("提交禁漫目录失败: {e}");
                                applog::error("jmcomic", format!("{msg} ({tid})"));
                                st.downloader.finish_external_task(&tid, None, Some(&msg));
                                return;
                            }
                            guard.1 = true;
                            let folder = final_dir.to_string_lossy().into_owned();
                            let lib_path = st.manga_lib_path();
                            let mut doc: MangaLibraryDoc = load_json_or_default(&lib_path);
                            let folder_key = norm_path_key(&final_dir);
                            if !doc.books.iter().any(|b| norm_path_key(Path::new(&b.folder)) == folder_key) {
                                let pages = scan_pages(&final_dir).map(|v| v.len()).unwrap_or(0);
                                doc.books.insert(
                                    0,
                                    MangaBook {
                                        folder: folder.clone(),
                                        title: if title_snap.trim().is_empty() {
                                            final_dir
                                                .file_name()
                                                .and_then(|s| s.to_str())
                                                .unwrap_or("禁漫本子")
                                                .to_string()
                                        } else {
                                            title_snap
                                        },
                                        page_count: pages,
                                        ..Default::default()
                                    },
                                );
                                doc.revision += 1;
                                let _ = save_json_atomic(&lib_path, &doc);
                            }
                            applog::info("jmcomic", format!("本子下载完成并已入书架：{folder}"));
                            st.downloader.finish_external_task(&tid, Some(&folder), None);
                        }
                        Err(e) => {
                            drop(guard);
                            applog::error("jmcomic", format!("禁漫下载失败 ({tid}): {e}"));
                            st.downloader.finish_external_task(&tid, None, Some(&e));
                        }
                    }
                });
                return Ok(json!({ "tasks": [ext_task] }));
            }

            if info.is_image && !info.image_urls.is_empty() {
                let dir_name = build_stem(&info, &cfg.naming_rule);
                let album_dir = target_dir.join(&dir_name);
                let mut tasks = Vec::new();
                for (i, iu) in info.image_urls.iter().enumerate() {
                    let live_urls = info
                        .image_live_url_groups
                        .get(i)
                        .filter(|g| !g.is_empty())
                        .cloned();
                    if live_as_gif {
                        if let Some(lu) = live_urls {
                            let gif_path = album_dir.join(format!("{:03}.gif", i + 1));
                            let mp4_path = album_dir.join(format!("{:03}.mp4", i + 1));
                            let t = state.downloader.enqueue(EnqueueRequest {
                                name: format!("{} · 动图{}", info.safe_title(32), i + 1),
                                quality: "Live GIF".into(),
                                save_path: mp4_path,
                                cookie: cookie.clone(),
                                cover_url: String::new(),
                                convert_to_gif: true,
                                gif_path: Some(gif_path),
                                plans: vec![DownloadCandidate {
                                    video_urls: lu,
                                    ..Default::default()
                                }],
                            });
                            tasks.push(t);
                            continue;
                        }
                    }
                    let save_path = album_dir.join(format!("{:03}.jpg", i + 1));
                    let t = state.downloader.enqueue(EnqueueRequest {
                        name: format!("{} · 第{}张", info.safe_title(32), i + 1),
                        quality: "原图".into(),
                        save_path,
                        cookie: cookie.clone(),
                        cover_url: String::new(),
                        convert_to_gif: false,
                        gif_path: None,
                        plans: vec![DownloadCandidate {
                            video_urls: vec![iu.clone()],
                            ..Default::default()
                        }],
                    });
                    tasks.push(t);
                }
                applog::info(
                    "download",
                    format!("图集入队 {} 个任务: {}", tasks.len(), info.safe_title(40)),
                );
                return Ok(json!({ "tasks": tasks, "album_dir": album_dir.to_string_lossy() }));
            }

            let mut ordered_opts = info.quality_options.clone();
            if selected_idx < ordered_opts.len() && selected_idx > 0 {
                let picked = ordered_opts.remove(selected_idx);
                ordered_opts.insert(0, picked);
            }
            if ordered_opts.is_empty() && !info.play_url.is_empty() {
                ordered_opts.push((info.quality.clone(), info.play_url.clone()));
            }
            if ordered_opts.is_empty() {
                return Err("该作品没有可下载的视频流".into());
            }

            let plans = build_download_candidates(&ordered_opts, &info);

            let stem = build_stem(&info, &cfg.naming_rule);
            let save_path = unique_path(&target_dir.join(format!("{stem}.mp4")));
            let task = state.downloader.enqueue(EnqueueRequest {
                name: info.safe_title(48),
                quality: ordered_opts[0].0.clone(),
                save_path: save_path.clone(),
                cookie: cookie.clone(),
                cover_url: info.cover_url.clone(),
                convert_to_gif: false,
                gif_path: None,
                plans,
            });
            applog::info(
                "download",
                format!(
                    "加入下载队列 [{}]: {} -> {}",
                    ordered_opts[0].0,
                    info.safe_title(48),
                    save_path.display()
                ),
            );
            if cfg.download_cover && !info.cover_url.is_empty() {
                let cover_stem = save_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&stem);
                let cover_path = unique_path(&target_dir.join(format!("{cover_stem}_cover.jpg")));
                state.downloader.enqueue(EnqueueRequest {
                    name: format!("{} · 封面", info.safe_title(36)),
                    quality: "封面图".into(),
                    save_path: cover_path,
                    cookie,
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

        "download.enqueue_cover" => {
            let info: VideoInfo = serde_json::from_value(params["info"].clone())
                .map_err(|e| format!("参数 info 无效: {e}"))?;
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
            let save_path = unique_path(&base_dir.join(format!("{stem}_cover.jpg")));
            let dl_url = if info.cover_url.starts_with("jmcover://") {
                let cached = ensure_jm_cover_cached(&state, &info.cover_url)
                    .await?
                    .ok_or_else(|| "未能获取禁漫封面图".to_string())?;
                state.media_proxy.register_local_file(cached)
            } else {
                info.cover_url.clone()
            };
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

        "batch.resolve_user" => {
            let text = params["text"].as_str().unwrap_or("");
            let ctx = state.site_ctx();
            match call_sidecar(
                &state.rt_paths.app_base_dir,
                "resolve_user",
                json!({
                    "input": text,
                    "cookie": ctx.cookie,
                    "dy_profile_dir": ctx.dy_profile_dir.to_string_lossy(),
                    "proxy_mode": ctx.proxy_mode,
                    "proxy_value": ctx.proxy_value,
                }),
                45,
            )
            .await
            {
                Ok(data) => {
                    applog::info(
                        "batch",
                        format!(
                            "解析作者主页: {} ({})",
                            data["nickname"].as_str().unwrap_or(""),
                            data["sec_uid"].as_str().unwrap_or("")
                        ),
                    );
                    Ok(data)
                }
                Err(e) => {
                    applog::error("batch", format!("解析作者主页失败: {e}"));
                    Err(e)
                }
            }
        }

        "batch.fetch_posts" => {
            let sec_uid = params["sec_uid"].as_str().unwrap_or("");
            let max_cursor = params["max_cursor"].as_i64().unwrap_or(0);
            let ctx = state.site_ctx();
            let data = match call_sidecar(
                &state.rt_paths.app_base_dir,
                "fetch_user_posts",
                json!({
                    "sec_uid": sec_uid,
                    "max_cursor": max_cursor,
                    "cookie": ctx.cookie,
                    "dy_profile_dir": ctx.dy_profile_dir.to_string_lossy(),
                    "proxy_mode": ctx.proxy_mode,
                    "proxy_value": ctx.proxy_value,
                }),
                120,
            )
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    applog::error("batch", format!("抓取主页作品失败: {e}"));
                    return Err(e);
                }
            };

            // 使用 O(1) DownloadedIndex 自动标注已下载项
            let dl_path = PathBuf::from(&state.config.snapshot().download_path);
            let stems = scan_downloaded_ids(&dl_path, "douyin");
            let idx = DownloadedIndex::from_stems(&stems);
            let mut items_out = Vec::new();
            if let Some(arr) = data["items"].as_array() {
                for raw in arr {
                    if let Ok(info) = serde_json::from_value::<VideoInfo>(raw.clone()) {
                        let done = idx.contains(&info);
                        items_out.push(json!({ "info": info, "downloaded": done }));
                    }
                }
            }
            applog::info(
                "batch",
                format!(
                    "抓取主页作品列表: {} 条 (cursor={max_cursor}, has_more={})",
                    items_out.len(),
                    data["has_more"].as_bool().unwrap_or(false)
                ),
            );
            Ok(json!({
                "items": items_out,
                "next_cursor": data["next_cursor"],
                "has_more": data["has_more"],
                "nickname": data["nickname"],
                "limited": data["limited"],
            }))
        }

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
                if matches!(t.status, TaskStatus::Failed) && state.downloader.retry(&t.task_id) {
                    count += 1;
                }
            }
            Ok(json!({ "retried": count }))
        }

        "download.clear_finished" => {
            for t in state.downloader.all_tasks() {
                if matches!(t.status, TaskStatus::Completed | TaskStatus::Cancelled) {
                    state.downloader.remove_task(&t.task_id);
                }
            }
            Ok(json!({ "tasks": state.downloader.all_tasks() }))
        }

        "download.remove" => {
            state.downloader.remove_task(params["task_id"].as_str().unwrap_or(""));
            Ok(json!({}))
        }

        "download.delete_file" => {
            let tid = params["task_id"].as_str().unwrap_or("");
            let path = PathBuf::from(params["path"].as_str().unwrap_or(""));
            let dl_root = PathBuf::from(&state.config.snapshot().download_path);
            state.downloader.remove_task(tid);
            if path.is_dir() {
                safe_remove_manga_dir(&path, Some(&dl_root))?;
                let _ = remove_manga_entry(
                    &state.manga_lib_path(),
                    None,
                    &path.to_string_lossy(),
                    false,
                );
                applog::info("download", format!("已从磁盘删除任务目录及书架关联: {}", path.display()));
                return Ok(json!({ "deleted": true }));
            }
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
            applog::info("download", format!("已从磁盘删除任务源文件: {}", path.display()));
            Ok(json!({ "deleted": true }))
        }

        "download.copy_file" => {
            let p = PathBuf::from(params["path"].as_str().unwrap_or(""));
            if !p.is_file() {
                return Err("目标文件不存在".into());
            }
            copy_file_to_clipboard(&p)?;
            Ok(json!({ "copied": true }))
        }

        "clipboard.read_text" => {
            let text = tokio::task::spawn_blocking(read_clipboard_text)
                .await
                .map_err(|e| e.to_string())??
                .unwrap_or_default();
            let sniffed = extract_sniffable_link(&text);
            Ok(json!({
                "text": text,
                "sniffed": sniffed,
            }))
        }

        "clipboard.suppress" => {
            if let Some(t) = params["text"].as_str() {
                state.suppress_clipboard_text(t);
            }
            if let Some(k) = params["dedup_key"].as_str() {
                state.suppress_clipboard_text(k);
            }
            Ok(json!({ "ok": true }))
        }

        "library.videos.load" | "library.videos.reload" => Ok(build_videos_load_json(&state)),

        "library.videos.add_files" => {
            let paths = params["paths"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).map(PathBuf::from).collect::<Vec<_>>())
                .unwrap_or_default();
            let lib_path = state.video_lib_path();
            let mut doc: VideoLibraryDoc = load_json_or_default(&lib_path);
            let mut seen: HashSet<String> = doc
                .videos
                .iter()
                .map(|v| norm_path_key(Path::new(&v.path)))
                .collect();
            let ff = find_ffmpeg(&state.rt_paths.app_base_dir);
            let mut added = 0usize;
            for raw_p in paths {
                if raw_p.is_dir() {
                    if let Ok(scanned) = scan_videos(&raw_p) {
                        for vp in scanned {
                            added += insert_video_to_doc(&mut doc, &mut seen, &vp, &state.rt_paths.app_base_dir, ff.as_deref());
                        }
                    }
                } else if raw_p.is_file() {
                    added += insert_video_to_doc(&mut doc, &mut seen, &raw_p, &state.rt_paths.app_base_dir, ff.as_deref());
                }
            }
            doc.revision += 1;
            save_json_atomic(&lib_path, &doc).map_err(|e| e.to_string())?;
            applog::info(
                "library.video",
                format!("手动添加本地视频: 新增 {added} 部，当前共 {} 部", doc.videos.len()),
            );
            Ok(json!({ "added": added, "total": doc.videos.len() }))
        }

        "library.videos.check_files" => {
            let lib_path = state.video_lib_path();
            let base_dir = state.rt_paths.app_base_dir.clone();
            let dl_dir = PathBuf::from(&state.config.snapshot().download_path);
            let ff = find_ffmpeg(&base_dir);
            let rep = tokio::task::spawn_blocking(move || {
                check_videos_health(&lib_path, &base_dir, Some(&dl_dir), ff.as_deref())
            })
            .await
            .map_err(|e| e.to_string())??;
            applog::info(
                "library.video",
                format!(
                    "视频库体检完成: 新增 {} / 移除 {} / 离线跳过 {} / 补封面 {} / 共 {}",
                    rep.added, rep.removed, rep.offline, rep.updated_covers, rep.total
                ),
            );
            Ok(json!({ "report": rep }))
        }

        "library.videos.favorite" => {
            let path = params["path"].as_str().unwrap_or("");
            let fav = params["favorite"].as_bool();
            let lib_path = state.video_lib_path();
            let mut doc: VideoLibraryDoc = load_json_or_default(&lib_path);
            let key = norm_path_key(Path::new(path));
            let mut next_fav = false;
            if let Some(v) = doc.videos.iter_mut().find(|v| norm_path_key(Path::new(&v.path)) == key) {
                next_fav = fav.unwrap_or(!v.favorite);
                v.favorite = next_fav;
                doc.revision += 1;
                save_json_atomic(&lib_path, &doc).map_err(|e| e.to_string())?;
            }
            Ok(json!({ "favorite": next_fav }))
        }

        "library.videos.scan" => {
            let folder = PathBuf::from(params["folder"].as_str().unwrap_or(""));
            let scanned = scan_videos(&folder).map_err(|e| e.to_string())?;
            let lib_path = state.video_lib_path();
            let mut doc: VideoLibraryDoc = load_json_or_default(&lib_path);
            let f_str = folder.to_string_lossy().into_owned();
            if !doc.folders.iter().any(|x| x.eq_ignore_ascii_case(&f_str)) {
                doc.folders.push(f_str.clone());
            }
            let mut seen: HashSet<String> = doc
                .videos
                .iter()
                .map(|v| norm_path_key(Path::new(&v.path)))
                .collect();
            let ff = find_ffmpeg(&state.rt_paths.app_base_dir);
            let mut added = 0usize;
            for vp in scanned {
                added += insert_video_to_doc(&mut doc, &mut seen, &vp, &state.rt_paths.app_base_dir, ff.as_deref());
            }
            doc.revision += 1;
            save_json_atomic(&lib_path, &doc).map_err(|e| e.to_string())?;
            applog::info(
                "library.video",
                format!("扫描文件夹入库 [{}]: 新增 {added} 部，共 {} 部", folder.display(), doc.videos.len()),
            );
            Ok(json!({ "added": added, "total": doc.videos.len() }))
        }

        "library.videos.progress" => {
            let path = params["path"].as_str().unwrap_or("");
            let pos = params["position_ms"].as_u64().unwrap_or(0);
            let dur = params["duration_ms"].as_u64().unwrap_or(0);
            let lib_path = state.video_lib_path();
            let mut doc: VideoLibraryDoc = load_json_or_default(&lib_path);
            if let Some(item) = doc.videos.iter_mut().find(|v| v.path == path) {
                item.position_ms = pos;
                if dur > 0 {
                    item.duration_ms = dur;
                }
                item.last_played = Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
                doc.revision += 1;
                let _ = save_json_atomic(&lib_path, &doc);
            }
            Ok(json!({}))
        }

        "library.videos.remove" => {
            let path = params["path"].as_str().unwrap_or("");
            let delete_disk = params["delete_disk"].as_bool().unwrap_or(false);
            let out = remove_video_entry(
                &state.video_lib_path(),
                &state.rt_paths.app_base_dir,
                path,
                delete_disk,
            )?;
            applog::info(
                "library.video",
                format!("移出本地视频 (delete_disk={delete_disk}): {path}"),
            );
            Ok(json!({
                "ok": true,
                "deleted_disk": out.deleted_disk,
                "removed_extras": out.removed_extras,
                "cover_warnings": out.cover_warnings,
            }))
        }

        "library.videos.prune_missing" => {
            let lib_path = state.video_lib_path();
            let mut doc: VideoLibraryDoc = load_json_or_default(&lib_path);
            let before = doc.videos.len();
            doc.videos.retain(|v| Path::new(&v.path).is_file());
            let removed = before.saturating_sub(doc.videos.len());
            doc.revision += 1;
            save_json_atomic(&lib_path, &doc).map_err(|e| e.to_string())?;
            applog::info("library.video", format!("清理失效视频记录: 移除 {removed} 条"));
            Ok(json!({ "removed": removed }))
        }

        "library.manga.load" | "library.manga.reload" => {
            let mut doc: MangaLibraryDoc = load_json_or_default(&state.manga_lib_path());
            doc.preferences.sanitize();
            let mut books = Vec::new();
            for b in doc.books {
                let p = PathBuf::from(&b.folder);
                let exists = p.is_dir();
                let cover = if exists {
                    scan_pages(&p)
                        .ok()
                        .and_then(|v| v.into_iter().next())
                        .map(|img| state.media_proxy.register_local_file(img))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                books.push(json!({ "book": b, "cover_url": cover, "exists": exists }));
            }
            Ok(json!({ "books": books, "preferences": doc.preferences }))
        }

        "library.manga.add" => {
            let folder = PathBuf::from(params["folder"].as_str().unwrap_or(""));
            let as_root = params["library_root"].as_bool().unwrap_or(false);
            let title_hint = params["title"].as_str().unwrap_or("").trim().to_string();
            let lib_path = state.manga_lib_path();
            let mut doc: MangaLibraryDoc = load_json_or_default(&lib_path);
            let discovered = discover_books(&folder, as_root).map_err(|e| e.to_string())?;
            if discovered.is_empty() {
                return Err(if as_root {
                    "所选目录下没有找到包含图片的子文件夹".into()
                } else {
                    "所选目录未找到图片页".into()
                });
            }
            let mut added = 0usize;
            let mut first_folder = String::new();
            for (book_dir, pages) in discovered {
                let f_str = book_dir.to_string_lossy().into_owned();
                if first_folder.is_empty() {
                    first_folder = f_str.clone();
                }
                let key = norm_path_key(&book_dir);
                if let Some(existing) = doc.books.iter_mut().find(|b| norm_path_key(Path::new(&b.folder)) == key) {
                    existing.page_count = pages.len();
                    if !as_root && !title_hint.is_empty() && existing.title.trim().is_empty() {
                        existing.title = title_hint.clone();
                    }
                } else {
                    let default_title = if !as_root && !title_hint.is_empty() {
                        title_hint.clone()
                    } else {
                        book_dir
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("漫画")
                            .to_string()
                    };
                    doc.books.insert(
                        0,
                        MangaBook {
                            folder: f_str,
                            title: default_title,
                            page_count: pages.len(),
                            ..Default::default()
                        },
                    );
                    added += 1;
                }
            }
            doc.revision += 1;
            save_json_atomic(&lib_path, &doc).map_err(|e| e.to_string())?;
            applog::info(
                "library.manga",
                format!("添加漫画目录 [{}]: 新增 {added} 本，书架共 {} 本", folder.display(), doc.books.len()),
            );
            Ok(json!({ "added": added, "first_folder": first_folder }))
        }

        "library.manga.check_files" => {
            let lib_path = state.manga_lib_path();
            let rep = tokio::task::spawn_blocking(move || check_manga_books(&lib_path))
                .await
                .map_err(|e| e.to_string())??;
            applog::info(
                "library.manga",
                format!(
                    "漫画书架检查完成: 已刷新 {} / 不可用 {} / 共 {}",
                    rep.refreshed, rep.unavailable, rep.total
                ),
            );
            Ok(json!({ "report": rep }))
        }

        "library.manga.import_yiejian" => {
            let yj = PathBuf::from(params["path"].as_str().unwrap_or(""));
            let lib_path = state.manga_lib_path();
            let (added, doc) = tokio::task::spawn_blocking(move || import_yiejian_json(&lib_path, &yj))
                .await
                .map_err(|e| e.to_string())??;
            applog::info(
                "library.manga",
                format!("导入页间 library.json: 新增 {added} 本，书架共 {} 本", doc.books.len()),
            );
            Ok(json!({ "added": added, "total": doc.books.len() }))
        }

        "library.manga.preferences" => {
            let lib_path = state.manga_lib_path();
            let mut doc: MangaLibraryDoc = load_json_or_default(&lib_path);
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
            doc.revision += 1;
            save_json_atomic(&lib_path, &doc).map_err(|e| e.to_string())?;
            Ok(json!({ "preferences": doc.preferences }))
        }

        "library.manga.remove" => {
            let folder = params["folder"].as_str().unwrap_or("");
            let delete_disk = params["delete_disk"].as_bool().unwrap_or(false);
            let dl_root = PathBuf::from(&state.config.snapshot().download_path);
            let out = remove_manga_entry(
                &state.manga_lib_path(),
                Some(&dl_root),
                folder,
                delete_disk,
            )?;
            applog::info(
                "library.manga",
                format!("移出漫画书架 (delete_disk={delete_disk}): {folder}"),
            );
            Ok(json!({ "ok": true, "deleted_disk": out.deleted_disk }))
        }

        "library.manga.pages" => {
            let folder = PathBuf::from(params["folder"].as_str().unwrap_or(""));
            let pages = scan_pages(&folder).map_err(|e| e.to_string())?;
            let urls: Vec<String> = pages
                .into_iter()
                .map(|p| state.media_proxy.register_local_file(p))
                .collect();
            Ok(json!({ "pages": urls }))
        }

        "library.manga.progress" => {
            let folder = params["folder"].as_str().unwrap_or("");
            let page_index = params["page_index"].as_u64().unwrap_or(0) as usize;
            let favorite = params["favorite"].as_bool();
            let lib_path = state.manga_lib_path();
            let mut doc: MangaLibraryDoc = load_json_or_default(&lib_path);
            if let Some(b) = doc.books.iter_mut().find(|b| b.folder == folder) {
                b.page_index = page_index;
                if let Some(fav) = favorite {
                    b.favorite = fav;
                }
                b.last_read = Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
                doc.revision += 1;
                let _ = save_json_atomic(&lib_path, &doc);
            }
            Ok(json!({}))
        }

        "tools.probe" => {
            let input = PathBuf::from(params["input"].as_str().unwrap_or(""));
            if !input.is_file() {
                return Err("输入文件不存在".into());
            }
            let ffprobe = find_ffprobe(&state.rt_paths.app_base_dir)
                .ok_or_else(|| "未检测到 ffprobe.exe".to_string())?;
            let inp_c = input.clone();
            let meta = tokio::task::spawn_blocking(move || probe_video(&ffprobe, &inp_c))
                .await
                .map_err(|e| e.to_string())??;
            let preview_url = state.media_proxy.register_local_file(input);
            Ok(json!({ "meta": meta, "preview_url": preview_url }))
        }

        "tools.start" => {
            let tool = params["tool"].as_str().unwrap_or("").to_string();
            let job_id = format!(
                "job_{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0)
            );
            let cancel = state.register_tool_cancel(&job_id);
            applog::info("tools", format!("启动工具任务 [{tool}] job_id={job_id}"));
            let st = state.clone();
            let jid = job_id.clone();
            let p_clone = params.clone();
            tokio::spawn(async move {
                let res = run_async_tool_job(st.clone(), &jid, &tool, p_clone, cancel).await;
                st.remove_tool_cancel(&jid);
                match res {
                    Ok(data) => {
                        applog::info("tools", format!("工具任务完成 [{tool}] job_id={jid}"));
                        st.push_event(
                            "tool_done",
                            json!({ "job_id": jid, "tool": tool, "ok": true, "data": data }),
                        );
                    }
                    Err(e) => {
                        applog::error("tools", format!("工具任务失败 [{tool}] job_id={jid}: {e}"));
                        st.push_event(
                            "tool_done",
                            json!({ "job_id": jid, "tool": tool, "ok": false, "error": e }),
                        );
                    }
                }
            });
            Ok(json!({ "job_id": job_id }))
        }

        "tools.cancel" => {
            let job_id = params["job_id"].as_str().unwrap_or("");
            let cancelled = state.cancel_tool(job_id);
            applog::warn("tools", format!("取消工具任务 job_id={job_id} (hit={cancelled})"));
            Ok(json!({ "cancelled": cancelled }))
        }

        "tools.exec" => {
            let mode = params["mode"].as_str().unwrap_or("");
            let input = PathBuf::from(params["input"].as_str().unwrap_or(""));
            if !input.exists() {
                return Err("输入文件不存在".into());
            }
            let ffmpeg = find_ffmpeg(&state.rt_paths.app_base_dir)
                .ok_or_else(|| "未检测到 ffmpeg.exe".to_string())?;
            match mode {
                "convert" => {
                    let fmt = params["format"].as_str().unwrap_or("mp4").to_string();
                    let bg = params["background"].as_str().unwrap_or("#ffffff").to_string();
                    let crf = params["crf"].as_u64().unwrap_or(18);
                    let out = input.with_extension(&fmt);
                    let out_ret = out.to_string_lossy().into_owned();
                    let is_webp = input
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("webp"));
                    if is_webp && fmt.eq_ignore_ascii_case("mp4") {
                        // 透明动图 WebP 通过 Sidecar 合成，保证逐帧画布透明叠底完全对齐
                        let _ = call_sidecar(
                            &state.rt_paths.app_base_dir,
                            "convert_webp",
                            json!({
                                "sources": [input.to_string_lossy()],
                                "destination": out_ret,
                                "background": bg,
                                "crf": crf,
                                "overwrite": true,
                                "ffmpeg": ffmpeg.to_string_lossy(),
                            }),
                            300,
                        )
                        .await?;
                        let preview = state.media_proxy.register_local_file(out);
                        return Ok(json!({ "output": out_ret, "preview_url": preview }));
                    }
                    let out_c = out.clone();
                    tokio::task::spawn_blocking(move || convert_media_ffmpeg(&ffmpeg, &input, &out_c, &fmt))
                        .await
                        .map_err(|e| e.to_string())??;
                    let preview = state.media_proxy.register_local_file(out);
                    Ok(json!({ "output": out_ret, "preview_url": preview }))
                }
                "gif" => {
                    let start = params["start_sec"].as_f64().unwrap_or(0.0);
                    let dur = params["duration_sec"].as_f64().unwrap_or(0.0);
                    let fps = params["fps"].as_u64().unwrap_or(15) as u32;
                    let width = params["width"].as_u64().unwrap_or(540) as u32;
                    let out = input.with_extension("gif");
                    let out_ret = out.to_string_lossy().into_owned();
                    let out_c = out.clone();
                    tokio::task::spawn_blocking(move || mp4_to_gif(&ffmpeg, &input, &out_c, start, dur, fps, width))
                        .await
                        .map_err(|e| e.to_string())??;
                    let preview = state.media_proxy.register_local_file(out);
                    Ok(json!({ "output": out_ret, "preview_url": preview }))
                }
                "frames" => {
                    let interval = params["interval_sec"].as_f64().unwrap_or(1.0);
                    let ext = params["ext"].as_str().unwrap_or("png").to_string();
                    let stem = input.file_stem().and_then(|s| s.to_str()).unwrap_or("frames");
                    let out_dir = input.parent().unwrap_or(Path::new(".")).join(format!("{stem}_frames"));
                    let dir_ret = out_dir.to_string_lossy().into_owned();
                    let out_dir_c = out_dir.clone();
                    let count = tokio::task::spawn_blocking(move || {
                        export_video_frames(&ffmpeg, &input, &out_dir_c, interval, &ext)
                    })
                    .await
                    .map_err(|e| e.to_string())??;
                    let mut frames = scan_pages(&out_dir).unwrap_or_default();
                    frames.truncate(300);
                    let frame_urls: Vec<String> = frames
                        .into_iter()
                        .map(|p| state.media_proxy.register_local_file(p))
                        .collect();
                    Ok(json!({ "output": dir_ret, "count": count, "frames": frame_urls }))
                }
                _ => Err(format!("未知工具模式: {mode}")),
            }
        }

        "logs.since" => {
            let seq = params["seq"].as_u64().unwrap_or(0);
            let (cur, lines) = applog::logs_since(seq);
            Ok(json!({ "seq": cur, "lines": lines }))
        }

        "logs.clear" => {
            applog::clear_memory_logs();
            Ok(json!({ "ok": true }))
        }

        "settings.update" => {
            let patch: AppConfig = serde_json::from_value(params["config"].clone())
                .map_err(|e| format!("配置无效: {e}"))?;
            let saved = state
                .config
                .update(|c| *c = patch)
                .map_err(|e| format!("保存失败: {e}"))?;
            state
                .proxy
                .configure(ProxyMode::parse(&saved.proxy_mode), &saved.proxy_value);
            state
                .downloader
                .update_settings(saved.segment_download, saved.segment_connections);
            let (proxy_desc, _) = state.proxy.describe();
            applog::info(
                "settings",
                format!(
                    "保存配置: theme={}, proxy={}, segment={}, dl_dir={}",
                    saved.theme, saved.proxy_mode, saved.segment_download, saved.download_path
                ),
            );
            let sys_theme = if system_prefers_dark() { "dark" } else { "light" };
            let res_theme = if resolve_theme_dark(&saved.theme) { "dark" } else { "light" };
            Ok(json!({
                "config": saved,
                "proxy_desc": proxy_desc,
                "system_theme": sys_theme,
                "resolved_theme": res_theme,
                "accounts": state.account_statuses(),
            }))
        }

        "settings.probe_proxy" => {
            state.proxy.invalidate_cache();
            let (desc, active) = state.proxy.describe();
            applog::info(
                "proxy",
                format!("代理探活: {desc} (active={})", active.as_deref().unwrap_or("")),
            );
            Ok(json!({ "proxy_desc": desc, "active": active }))
        }

        "settings.download_ffmpeg" => {
            let path = download_ffmpeg_bundle(&state.pool, &state.rt_paths.tools_dir).await?;
            applog::info("ffmpeg", format!("FFmpeg 组件下载完成: {}", path.display()));
            Ok(json!({ "ffmpeg_path": path.to_string_lossy() }))
        }

        "settings.login_site" => {
            let plat = params["platform"].as_str().unwrap_or("douyin");
            let pr = SiteContext::effective_profile_root(&state.config.snapshot(), &state.rt_paths);
            let (prof_name, cfg_field) = match plat {
                "douyin" => ("edge_profile", "cookie"),
                "x" => ("edge_profile_x", "x_cookie"),
                "instagram" => ("edge_profile_ins", "ins_cookie"),
                "bilibili" => ("edge_profile_bili", "bili_cookie"),
                "xiaohongshu" => ("edge_profile_xhs", "xhs_cookie"),
                "jmcomic" => ("edge_profile_jm", "jm_cookie"),
                "youtube" => ("edge_profile_yt", "yt_cookie"),
                _ => return Err(format!("不支持的登录平台: {plat}")),
            };
            let prof_dir = pr.join(prof_name);
            let _ = fs::create_dir_all(&prof_dir);
            let c = state.config.snapshot();
            let out = call_sidecar_streaming(
                &state.rt_paths.app_base_dir,
                "login_site",
                json!({
                    "platform": plat,
                    "profile_dir": prof_dir.to_string_lossy(),
                    "proxy_mode": c.proxy_mode,
                    "proxy_value": c.proxy_value,
                }),
                None,
                |_, _, _| {},
            )
            .await?;
            let ok = out["ok"].as_bool().unwrap_or(false);
            let msg = out["cookie_or_msg"].as_str().unwrap_or("").to_string();
            if ok && !msg.is_empty() && !msg.contains("无需") {
                let _ = state.config.update(|cfg| match cfg_field {
                    "cookie" => cfg.cookie = msg.clone(),
                    "x_cookie" => cfg.x_cookie = msg.clone(),
                    "ins_cookie" => cfg.ins_cookie = msg.clone(),
                    "bili_cookie" => cfg.bili_cookie = msg.clone(),
                    "xhs_cookie" => cfg.xhs_cookie = msg.clone(),
                    "jm_cookie" => cfg.jm_cookie = msg.clone(),
                    "yt_cookie" => cfg.yt_cookie = msg.clone(),
                    _ => {}
                });
            }
            applog::info("auth", format!("网页登录 [{plat}]: ok={ok}"));
            Ok(json!({ "ok": ok, "message": if ok { "登录成功，凭据已保存".to_string() } else { msg }, "accounts": state.account_statuses(), "config": state.config.snapshot() }))
        }

        "system.pick_folder" => {
            let initial = params["initial"].as_str().unwrap_or("").to_string();
            let picked = tokio::task::spawn_blocking(move || pick_folder_windows(&initial))
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({ "path": picked }))
        }

        "system.pick_file" => {
            let filter = params["filter"].as_str().unwrap_or("所有文件 (*.*)|*.*").to_string();
            let picked = tokio::task::spawn_blocking(move || pick_file_windows(&filter))
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({ "path": picked }))
        }

        "system.pick_files" => {
            let filter = params["filter"].as_str().unwrap_or("所有文件 (*.*)|*.*").to_string();
            let picked = tokio::task::spawn_blocking(move || pick_files_windows(&filter))
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({ "paths": picked }))
        }

        "system.open" => {
            let target = params["target"].as_str().unwrap_or("");
            if target.is_empty() {
                return Err("空路径".into());
            }
            let select = params["select"].as_bool().unwrap_or(false);
            let open_file = params["open_file"].as_bool().unwrap_or(false);
            let p = Path::new(target);
            #[cfg(windows)]
            {
                if select && p.is_file() {
                    let mut c = Command::new("explorer.exe");
                    c.creation_flags(CREATE_NO_WINDOW);
                    let _ = c.arg(format!("/select,{}", p.display())).spawn();
                } else {
                    let open_target = if p.is_file() && !open_file {
                        p.parent().unwrap_or(p).to_string_lossy().into_owned()
                    } else {
                        target.to_string()
                    };
                    let mut c = Command::new("cmd");
                    c.creation_flags(CREATE_NO_WINDOW);
                    let _ = c.args(["/c", "start", "", &open_target]).spawn();
                }
            }
            Ok(json!({}))
        }

        "core.status" => {
            vdl_parsers::sidecar::core_update_status(&state.rt_paths.app_base_dir).await
        }
        "core.check" => {
            vdl_parsers::sidecar::core_update_check(&state.rt_paths.app_base_dir).await
        }
        "core.install" => {
            let res = vdl_parsers::sidecar::core_update_install(&state.rt_paths.app_base_dir).await;
            vdl_parsers::sidecar::restart_sidecar();
            res
        }
        "core.rollback" => {
            let res = vdl_parsers::sidecar::core_update_rollback(&state.rt_paths.app_base_dir).await;
            vdl_parsers::sidecar::restart_sidecar();
            res
        }
        _ => Err(format!("未知 IPC 命令: {cmd}")),
    }
}

#[cfg(windows)]
fn run_ps_dialog(body: &str) -> String {
    let script = format!(
        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
         Add-Type -AssemblyName System.Windows.Forms; \
         {body}"
    );
    let mut c = Command::new("powershell");
    c.creation_flags(CREATE_NO_WINDOW);
    c.args(["-NoProfile", "-STA", "-Command", &script])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

#[cfg(windows)]
fn pick_folder_windows(initial: &str) -> String {
    let init_escaped = initial.replace('\'', "''");
    run_ps_dialog(&format!(
        "$d = New-Object System.Windows.Forms.FolderBrowserDialog; \
         if ('{init_escaped}' -and (Test-Path '{init_escaped}')) {{ $d.SelectedPath = '{init_escaped}' }}; \
         if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {{ Write-Output $d.SelectedPath }}"
    ))
}

#[cfg(not(windows))]
fn pick_folder_windows(_initial: &str) -> String {
    String::new()
}

#[cfg(windows)]
fn pick_file_windows(filter: &str) -> String {
    let f_esc = filter.replace('\'', "''");
    run_ps_dialog(&format!(
        "$d = New-Object System.Windows.Forms.OpenFileDialog; \
         $d.Filter = '{f_esc}'; \
         if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {{ Write-Output $d.FileName }}"
    ))
}

#[cfg(not(windows))]
fn pick_file_windows(_filter: &str) -> String {
    String::new()
}

#[cfg(windows)]
fn pick_files_windows(filter: &str) -> Vec<String> {
    let f_esc = filter.replace('\'', "''");
    let raw = run_ps_dialog(&format!(
        "$d = New-Object System.Windows.Forms.OpenFileDialog; \
         $d.Multiselect = $true; \
         $d.Filter = '{f_esc}'; \
         if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {{ $d.FileNames | ForEach-Object {{ Write-Output $_ }} }}"
    ));
    raw.lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

#[cfg(not(windows))]
fn pick_files_windows(_filter: &str) -> Vec<String> {
    Vec::new()
}

pub(crate) fn build_download_candidates(
    ordered_opts: &[(String, String)],
    info: &VideoInfo,
) -> Vec<DownloadCandidate> {
    let collect_with_backups = |primary: &str| {
        let mut out = vec![primary.to_string()];
        for bu in info.audio_backups_of(primary).into_iter().chain(info.backups_of(primary)) {
            if !out.contains(&bu) {
                out.push(bu);
            }
        }
        out
    };
    ordered_opts
        .iter()
        .map(|(_, u)| {
            let mut v_urls = vec![u.clone()];
            v_urls.extend(info.backups_of(u));
            let a_urls = info
                .audio_map
                .get(u)
                .map(|au| collect_with_backups(au))
                .unwrap_or_default();
            let audio_upgrade_urls = if a_urls.is_empty() {
                info.audio_upgrade_map
                    .get(u)
                    .filter(|up| up.as_str() != u.as_str())
                    .map(|up| collect_with_backups(up))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            DownloadCandidate {
                video_urls: v_urls,
                audio_urls: a_urls,
                audio_upgrade_urls,
            }
        })
        .collect()
}

fn build_preview_options_json(
    state: &AppState,
    info: &VideoInfo,
    cookie: &str,
    selected_idx: usize,
) -> (Vec<Value>, Value) {
    let mut list = Vec::with_capacity(info.quality_options.len());
    for (lbl, u) in &info.quality_options {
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
        list.push(json!({
            "label": lbl,
            "url": u,
            "preview_url": proxied,
            "audio_preview_url": audio_proxy,
            "height": height,
            "fps": fps,
            "is_av1": is_av1,
        }));
    }

    let (rec_label, rec_url, downgraded_from) = select_preview_option(info, selected_idx);
    let rec_idx = info
        .quality_options
        .iter()
        .position(|(_, u)| u == &rec_url)
        .unwrap_or(selected_idx);
    let rec_entry = list.get(rec_idx).cloned().unwrap_or_else(|| {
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

fn insert_video_to_doc(
    doc: &mut VideoLibraryDoc,
    seen: &mut HashSet<String>,
    vp: &Path,
    app_base_dir: &Path,
    ff: Option<&Path>,
) -> usize {
    if !is_video_file_entry(vp, "") {
        return 0;
    }
    let key = norm_path_key(vp);
    if !seen.insert(key) {
        return 0;
    }
    let p_str = vp.to_string_lossy().into_owned();
    let cover = if let Some(c) = find_downloaded_cover(vp) {
        c.to_string_lossy().into_owned()
    } else if let Some(ffp) = ff {
        let cache = cover_cache_file(app_base_dir, &p_str);
        if extract_cover_frame(ffp, vp, &cache).is_ok() && cache.is_file() {
            cache.to_string_lossy().into_owned()
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    doc.videos.insert(
        0,
        VideoEntry {
            path: p_str,
            title: vp
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("video")
                .to_string(),
            folder: vp
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            cover,
            ..Default::default()
        },
    );
    1
}

fn build_videos_load_json(state: &AppState) -> Value {
    let mut doc: VideoLibraryDoc = load_json_or_default(&state.video_lib_path());
    let mut items = Vec::new();
    let ff = find_ffmpeg(&state.rt_paths.app_base_dir);
    for v in &mut doc.videos {
        let vp = PathBuf::from(&v.path);
        let exists = vp.is_file();
        let file_size = if exists {
            fs::metadata(&vp).map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };
        let mut cover_proxy = String::new();
        let mut extra_cover_count = 0usize;
        if exists {
            let cover_file = if let Some(dl_cover) = find_downloaded_cover(&vp) {
                dl_cover
            } else if !v.cover.is_empty() {
                let c = PathBuf::from(&v.cover);
                if c.is_absolute() {
                    c
                } else {
                    state.rt_paths.app_base_dir.join(c)
                }
            } else {
                cover_cache_file(&state.rt_paths.app_base_dir, &v.path)
            };
            if !cover_file.is_file() {
                if let Some(ref ffp) = ff {
                    let _ = extract_cover_frame(ffp, &vp, &cover_file);
                }
            }
            if cover_file.is_file() {
                cover_proxy = state.media_proxy.register_local_file(cover_file);
            }
            extra_cover_count =
                collect_video_extras(&state.rt_paths.app_base_dir, &vp, &v.cover).len();
        }
        let play_proxy = if exists {
            state.media_proxy.register_local_file(vp)
        } else {
            String::new()
        };
        items.push(json!({
            "entry": v,
            "exists": exists,
            "file_size": file_size,
            "extra_cover_count": extra_cover_count,
            "play_url": play_proxy,
            "cover_url": cover_proxy,
        }));
    }
    json!({ "folders": doc.folders, "items": items })
}

async fn run_async_tool_job(
    state: Arc<AppState>,
    job_id: &str,
    tool: &str,
    params: Value,
    cancel: Arc<AtomicBool>,
) -> Result<Value, String> {
    if tool == "download_ffmpeg" {
        let st_p = state.clone();
        let jid_p = job_id.to_string();
        let path = download_ffmpeg_bundle_with_progress(
            &state.pool,
            &state.rt_paths.tools_dir,
            Some(cancel),
            move |done, total, bps, msg| {
                st_p.push_event(
                    "tool_progress",
                    json!({
                        "job_id": jid_p,
                        "done": done,
                        "total": total,
                        "bps": bps,
                        "message": msg,
                    }),
                );
            },
        )
        .await?;
        let ffprobe = find_ffprobe(&state.rt_paths.app_base_dir);
        return Ok(json!({
            "ffmpeg_path": path.to_string_lossy(),
            "ffprobe_path": ffprobe.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        }));
    }
    let ffmpeg = find_ffmpeg(&state.rt_paths.app_base_dir)
        .ok_or_else(|| "未检测到 ffmpeg.exe，请在设置页点击下载合并组件".to_string())?;
    let default_out_dir = PathBuf::from(&state.config.snapshot().download_path);

    match tool {
        "webp_convert" => {
            let sources: Vec<String> = params["sources"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).map(ToString::to_string).collect())
                .unwrap_or_default();
            if sources.is_empty() {
                return Err("请先添加至少一个 WebP 文件".into());
            }
            let merge = params["merge"].as_bool().unwrap_or(false);
            let out_dir_raw = params["out_dir"].as_str().unwrap_or("").trim();
            let out_dir = if out_dir_raw.is_empty() {
                Path::new(&sources[0])
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| default_out_dir.clone())
            } else {
                PathBuf::from(out_dir_raw)
            };
            let _ = fs::create_dir_all(&out_dir);
            let crf = params["crf"].as_u64().unwrap_or(18).clamp(0, 51);
            let background = params["background"].as_str().unwrap_or("#ffffff").to_string();
            let overwrite = params["overwrite"].as_bool().unwrap_or(false);
            let merged_name_raw = params["merged_name"].as_str().unwrap_or("merged").trim();
            let merged_name = if merged_name_raw.is_empty() {
                "merged.mp4".to_string()
            } else if merged_name_raw.to_ascii_lowercase().ends_with(".mp4") {
                merged_name_raw.to_string()
            } else {
                format!("{merged_name_raw}.mp4")
            };

            let mut results = Vec::new();
            let mut errors = Vec::new();
            if merge {
                let dest = out_dir.join(&merged_name);
                let dest_str = dest.to_string_lossy().into_owned();
                let st_p = state.clone();
                let jid_p = job_id.to_string();
                let data = call_sidecar_streaming(
                    &state.rt_paths.app_base_dir,
                    "convert_webp",
                    json!({
                        "sources": sources,
                        "destination": dest_str,
                        "background": background,
                        "crf": crf,
                        "overwrite": overwrite,
                        "ffmpeg": ffmpeg.to_string_lossy(),
                    }),
                    Some(cancel.clone()),
                    move |done, total, msg| {
                        st_p.push_event(
                            "tool_progress",
                            json!({ "job_id": jid_p, "done": done, "total": total, "message": msg }),
                        );
                    },
                )
                .await?;
                let preview = state.media_proxy.register_local_file(dest);
                results.push(json!({
                    "input": format!("{} 个文件合并", sources.len()),
                    "output": dest_str,
                    "preview_url": preview,
                    "frames": data["frames"],
                    "duration_ms": data["duration_ms"],
                    "width": data["width"],
                    "height": data["height"],
                }));
            } else {
                let total_files = sources.len();
                for (i, src) in sources.iter().enumerate() {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("转换已取消".into());
                    }
                    let sp = Path::new(src);
                    let stem = sp.file_stem().and_then(|s| s.to_str()).unwrap_or("output");
                    let dest = out_dir.join(format!("{stem}.mp4"));
                    let dest_str = dest.to_string_lossy().into_owned();
                    let st_p = state.clone();
                    let jid_p = job_id.to_string();
                    let res = call_sidecar_streaming(
                        &state.rt_paths.app_base_dir,
                        "convert_webp",
                        json!({
                            "sources": [src],
                            "destination": dest_str,
                            "background": background,
                            "crf": crf,
                            "overwrite": overwrite,
                            "ffmpeg": ffmpeg.to_string_lossy(),
                        }),
                        Some(cancel.clone()),
                        move |done, total, msg| {
                            st_p.push_event(
                                "tool_progress",
                                json!({
                                    "job_id": jid_p,
                                    "done": done,
                                    "total": total,
                                    "message": format!("[{}/{total_files}] {msg}", i + 1),
                                }),
                            );
                        },
                    )
                    .await;
                    match res {
                        Ok(data) => {
                            let preview = state.media_proxy.register_local_file(dest);
                            results.push(json!({
                                "input": src,
                                "output": dest_str,
                                "preview_url": preview,
                                "frames": data["frames"],
                                "duration_ms": data["duration_ms"],
                                "width": data["width"],
                                "height": data["height"],
                            }));
                        }
                        Err(e) => {
                            if e.contains("取消") {
                                return Err(e);
                            }
                            errors.push(format!("{}: {e}", sp.file_name().and_then(|s| s.to_str()).unwrap_or(src)));
                        }
                    }
                }
            }
            Ok(json!({
                "results": results,
                "errors": errors,
                "succeeded": results.len(),
                "failed": errors.len(),
                "out_dir": out_dir.to_string_lossy(),
            }))
        }

        "mp4_to_gif" => {
            let sources: Vec<String> = params["sources"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).map(ToString::to_string).collect())
                .unwrap_or_default();
            if sources.is_empty() {
                return Err("请先添加至少一个 MP4 文件".into());
            }
            let out_dir_raw = params["out_dir"].as_str().unwrap_or("").trim();
            let out_dir = if out_dir_raw.is_empty() {
                Path::new(&sources[0])
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| default_out_dir.clone())
            } else {
                PathBuf::from(out_dir_raw)
            };
            let _ = fs::create_dir_all(&out_dir);
            let fps = params["fps"].as_u64().unwrap_or(15) as u32;
            let width = params["width"].as_u64().filter(|&w| w > 0).map(|w| w as u32);
            let start_text = params["start_text"].as_str().unwrap_or("").trim();
            let start_sec = if start_text.is_empty() {
                0.0
            } else {
                parse_time_sec(start_text)?
            };
            let dur_text = params["duration_text"].as_str().unwrap_or("").trim();
            let duration_sec = if dur_text.is_empty() {
                None
            } else {
                Some(parse_time_sec(dur_text)?)
            };
            let colors = params["colors"].as_u64().unwrap_or(256) as u32;
            let dither = params["dither"].as_str().unwrap_or("bayer").to_string();
            let infinite_loop = params["infinite_loop"].as_bool().unwrap_or(true);
            let overwrite = params["overwrite"].as_bool().unwrap_or(false);

            let opts = Mp4ToGifOptions {
                start_sec,
                duration_sec,
                fps,
                width,
                colors,
                dither,
                loop_count: if infinite_loop { 0 } else { -1 },
                overwrite,
            };

            let total_files = sources.len();
            let mut results = Vec::new();
            let mut errors = Vec::new();
            for (i, src) in sources.into_iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return Err("转换已取消".into());
                }
                let src_path = PathBuf::from(&src);
                let stem = src_path.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
                let dest = out_dir.join(format!("{stem}.gif"));
                let ff_c = ffmpeg.clone();
                let opts_c = opts.clone();
                let cancel_c = cancel.clone();
                let st_p = state.clone();
                let jid_p = job_id.to_string();
                let src_c = src_path.clone();
                let dest_c = dest.clone();

                let res = tokio::task::spawn_blocking(move || {
                    mp4_to_gif_advanced(&ff_c, &src_c, &dest_c, &opts_c, Some(&cancel_c), |done, tot, msg| {
                        st_p.push_event(
                            "tool_progress",
                            json!({
                                "job_id": jid_p,
                                "done": done,
                                "total": tot,
                                "message": format!("[{}/{total_files}] {msg}", i + 1),
                            }),
                        );
                    })
                })
                .await
                .map_err(|e| e.to_string())?;

                match res {
                    Ok(gr) => {
                        let preview = state.media_proxy.register_local_file(PathBuf::from(&gr.output));
                        results.push(json!({
                            "input": src,
                            "output": gr.output,
                            "preview_url": preview,
                            "frames": gr.frames,
                            "duration_ms": gr.duration_ms,
                            "width": gr.width,
                            "height": gr.height,
                            "size_bytes": gr.size_bytes,
                        }));
                    }
                    Err(e) => {
                        if e.contains("取消") {
                            return Err(e);
                        }
                        errors.push(format!("{}: {e}", src_path.file_name().and_then(|s| s.to_str()).unwrap_or(&src)));
                    }
                }
            }
            Ok(json!({
                "results": results,
                "errors": errors,
                "succeeded": results.len(),
                "failed": errors.len(),
                "out_dir": out_dir.to_string_lossy(),
            }))
        }

        "raw_frames" => {
            let input = PathBuf::from(params["input"].as_str().unwrap_or(""));
            if !input.is_file() {
                return Err("请先选择输入视频文件".into());
            }
            let out_dir_raw = params["out_dir"].as_str().unwrap_or("").trim();
            let out_dir = if out_dir_raw.is_empty() {
                let stem = input.file_stem().and_then(|s| s.to_str()).unwrap_or("frames");
                input.parent().unwrap_or_else(|| Path::new(".")).join(format!("{stem}_frames"))
            } else {
                PathBuf::from(out_dir_raw)
            };
            let start_sec = params["start_sec"].as_f64().unwrap_or(0.0);
            let end_sec = params["end_sec"].as_f64().unwrap_or(0.0);
            let format = params["format"].as_str().unwrap_or("png").to_string();
            let compression_level = params["compression_level"].as_u64().unwrap_or(1) as u8;
            let opts = RawFramesOptions {
                start_sec,
                end_sec,
                format,
                compression_level,
            };
            let st_p = state.clone();
            let jid_p = job_id.to_string();
            let cancel_c = cancel.clone();
            let res = tokio::task::spawn_blocking(move || {
                export_raw_frames_range(&ffmpeg, &input, &out_dir, &opts, Some(&cancel_c), |done, tot, msg| {
                    st_p.push_event(
                        "tool_progress",
                        json!({ "job_id": jid_p, "done": done, "total": tot, "message": msg }),
                    );
                })
            })
            .await
            .map_err(|e| e.to_string())??;

            let frame_urls: Vec<String> = res
                .files
                .iter()
                .map(|p| state.media_proxy.register_local_file(PathBuf::from(p)))
                .collect();
            Ok(json!({
                "out_dir": res.out_dir,
                "frames": res.frames,
                "expected": res.expected,
                "fps": res.fps,
                "elapsed_secs": res.elapsed_secs,
                "frame_urls": frame_urls,
            }))
        }

        _ => Err(format!("未知工具任务类型: {tool}")),
    }
}

/// 决定作品下载根目录：对齐 Python 原版，仅在「批量下载作者主页」且开启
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
    let safe_author = sanitize_filename_part(author.trim(), 30)
        .trim()
        .to_string();
    if safe_author.is_empty() {
        base_dir.to_path_buf()
    } else {
        base_dir.join(safe_author)
    }
}

fn extract_jm_cover_album_id(raw_cover: &str) -> Option<String> {
    let tail = raw_cover.trim().strip_prefix("jmcover://")?;
    let digits: String = tail.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        Some(digits)
    }
}

fn cached_jm_cover_if_exists(base_dir: &Path, raw_cover: &str) -> Option<PathBuf> {
    let album_id = extract_jm_cover_album_id(raw_cover)?;
    let p = base_dir
        .join("_preview_cache")
        .join(format!("jm_cover_{album_id}.jpg"));
    if p.is_file() && fs::metadata(&p).is_ok_and(|m| m.len() > 0) {
        Some(p)
    } else {
        None
    }
}

async fn ensure_jm_cover_cached(state: &AppState, raw_cover: &str) -> Result<Option<PathBuf>, String> {
    if let Some(hit) = cached_jm_cover_if_exists(&state.rt_paths.app_base_dir, raw_cover) {
        return Ok(Some(hit));
    }
    let Some(album_id) = extract_jm_cover_album_id(raw_cover) else {
        return Ok(None);
    };
    let cfg = state.config.snapshot();
    let cache_dir = state.rt_paths.app_base_dir.join("_preview_cache");
    let out = call_sidecar(
        &state.rt_paths.app_base_dir,
        "jm_fetch_cover",
        json!({
            "album_id": album_id,
            "cache_dir": cache_dir.to_string_lossy(),
            "jm_cookie": cfg.jm_cookie,
            "proxy_mode": cfg.proxy_mode,
            "proxy_value": cfg.proxy_value,
        }),
        30,
    )
    .await?;
    let path_str = out["path"].as_str().unwrap_or("");
    if path_str.is_empty() {
        return Ok(None);
    }
    let p = PathBuf::from(path_str);
    Ok((p.is_file() && fs::metadata(&p).is_ok_and(|m| m.len() > 0)).then_some(p))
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

pub(crate) fn unique_dir_path(cand: &Path) -> PathBuf {
    if !cand.exists() {
        return cand.to_path_buf();
    }
    let parent = cand.parent().unwrap_or(Path::new("."));
    let name = cand
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("album");
    for i in 1..1000 {
        let next = parent.join(format!("{name}_{i}"));
        if !next.exists() {
            return next;
        }
    }
    cand.to_path_buf()
}

fn build_stem(info: &VideoInfo, rule: &str) -> String {
    build_stem_at(info, rule, Local::now())
}

/// 按 Python `Config.build_filename(info)` 的 5 种规则生成不含扩展名的文件名。
fn build_stem_at(info: &VideoInfo, rule: &str, now: DateTime<Local>) -> String {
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
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn sample_info() -> VideoInfo {
        VideoInfo {
            aweme_id: "7716774470106500371".into(),
            title: "【自制ai动画】聊斋系列之《陆判》（上）：test/title".into(),
            author: "作者:名/A".into(),
            source: "douyin".into(),
            ..Default::default()
        }
    }

    #[test]
    fn single_download_never_creates_author_folder_even_when_enabled() {
        let base = Path::new(r"F:\Videos");
        let dir = resolve_download_dir(base, true, false, "原作者");
        assert_eq!(dir, base);
    }

    #[test]
    fn batch_download_respects_create_author_folder_and_sanitizes() {
        let base = Path::new(r"F:\Videos");
        assert_eq!(resolve_download_dir(base, false, true, "原作者"), base);
        assert_eq!(
            resolve_download_dir(base, true, true, "A//B:C"),
            base.join("A_B_C")
        );
        assert_eq!(resolve_download_dir(base, true, true, "   "), base);
    }

    #[test]
    fn build_stem_matches_python_five_naming_rules() {
        let info = sample_info();
        let dt = Local.with_ymd_and_hms(2026, 12, 8, 15, 30, 5).unwrap();
        assert_eq!(
            build_stem_at(&info, "timestamp", dt),
            "20261208_153005"
        );
        assert_eq!(
            build_stem_at(&info, "title", dt),
            "20261208_【自制ai动画】聊斋系列之《陆判》（上）：test_title"
        );
        assert_eq!(
            build_stem_at(&info, "id_title", dt),
            "20261208_7716774470106500371_【自制ai动画】聊斋系列之《陆判》（上）：test_title"
        );
        assert_eq!(
            build_stem_at(&info, "author_title", dt),
            "20261208_作者_名_A_【自制ai动画】聊斋系列之《陆判》（上）：test_title"
        );
        let uniq = build_stem_at(&info, "unique_id", dt);
        assert!(uniq.starts_with("douyin_7716774470106500371_【自制ai动画】聊斋系列之《陆判》（上）：test_title_20261208_153005"));
        assert!(uniq.chars().count() <= 150);
    }

    #[test]
    fn suppress_clipboard_consumes_self_copied_text_within_window() {
        let rt_paths = vdl_core::paths::discover_runtime_paths();
        let dir = std::env::temp_dir().join(format!("vdl_clip_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cfg = ConfigStore::load_or_default(dir.join("cfg.json"));
        let proxy = ProxyManager::new(ProxyMode::Off, "");
        let pool = HttpPool::new(proxy.clone());
        let downloader = DownloadManager::new(pool.clone(), dir.clone(), 1, false, 1);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let media_proxy = rt.block_on(MediaProxyServer::start(pool.clone())).unwrap();
        let (event_tx, _) = tokio::sync::broadcast::channel(8);
        let state = AppState {
            config: cfg,
            rt_paths,
            proxy,
            pool,
            downloader,
            media_proxy,
            boot_ms: 1.0,
            event_tx,
            tool_cancels: Arc::new(Mutex::new(HashMap::new())),
            suppressed_clipboard: Arc::new(Mutex::new(Vec::new())),
            tg: Arc::new(tokio::sync::Mutex::new(None)),
        };
        let url = "https://v.douyin.com/rGSuBvJJtOk/";
        let link = extract_sniffable_link(url).unwrap();
        state.suppress_clipboard_text(url);
        assert!(state.consume_clipboard_suppressed(url, &link.dedup_key));
        // 已被消费后同一内容再次主动复制不应永久拦截
        assert!(!state.consume_clipboard_suppressed(url, &link.dedup_key));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_delete_file_removes_manga_directory_and_shelf_entry() {
        let mut rt_paths = vdl_core::paths::discover_runtime_paths();
        let dir = std::env::temp_dir().join(format!("vdl_ipc_del_manga_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let dl_root = dir.join("dl");
        let book_dir = dl_root.join("20261209_115848");
        fs::create_dir_all(book_dir.join("001")).unwrap();
        fs::write(book_dir.join("001").join("001.jpg"), b"page1").unwrap();
        rt_paths.app_base_dir = dir.clone();
        rt_paths.config_path = dir.join("cfg.json");

        let cfg = ConfigStore::load_or_default(rt_paths.config_path.clone());
        cfg.update(|c| c.download_path = dl_root.to_string_lossy().into_owned()).unwrap();

        let proxy = ProxyManager::new(ProxyMode::Off, "");
        let pool = HttpPool::new(proxy.clone());
        let downloader = DownloadManager::new(pool.clone(), dir.clone(), 1, false, 1);
        let ext_task = downloader.insert_external_task("董卓 上+下", "禁漫本子", "jmcomic://album/350234");
        downloader.finish_external_task(&ext_task.task_id, Some(&book_dir.to_string_lossy()), None);

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let media_proxy = rt.block_on(MediaProxyServer::start(pool.clone())).unwrap();
        let (event_tx, _) = tokio::sync::broadcast::channel(8);
        let state = Arc::new(AppState {
            config: cfg,
            rt_paths,
            proxy,
            pool,
            downloader,
            media_proxy,
            boot_ms: 1.0,
            event_tx,
            tool_cancels: Arc::new(Mutex::new(HashMap::new())),
            suppressed_clipboard: Arc::new(Mutex::new(Vec::new())),
        });

        let lib_path = state.manga_lib_path();
        let doc = MangaLibraryDoc {
            revision: 1,
            books: vec![MangaBook {
                folder: book_dir.to_string_lossy().into_owned(),
                title: "董卓 上+下".into(),
                page_count: 1,
                ..Default::default()
            }],
            preferences: Default::default(),
        };
        save_json_atomic(&lib_path, &doc).unwrap();

        let resp = rt.block_on(dispatch_ipc(
            state.clone(),
            IpcRequest {
                id: 1,
                cmd: "download.delete_file".into(),
                params: json!({
                    "task_id": ext_task.task_id,
                    "path": book_dir.to_string_lossy(),
                }),
            },
        ));
        assert!(resp.ok, "delete_file failed: {:?}", resp.error);
        assert!(!book_dir.exists(), "本子目录应已被删除");
        assert!(state.downloader.all_tasks().is_empty());
        let after_lib: MangaLibraryDoc = load_json_or_default(&lib_path);
        assert!(after_lib.books.is_empty(), "书架中的关联本子记录也应已移出");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn jmcomic_folder_name_uses_title_directly_without_timestamp() {
        let info = VideoInfo {
            aweme_id: "1224178".into(),
            title: "[spongbog] mika nagisa ntr (Patreon) [AI Generated] [Chinese]".into(),
            source: "jmcomic".into(),
            ..Default::default()
        };
        let folder = build_jmcomic_folder_name(&info, "1224178");
        assert_eq!(folder, "[spongbog] mika nagisa ntr (Patreon) [AI Generated] [Chinese]");

        // 含点号与重名文件夹不误加 .mp4 扩展名
        let dir = std::env::temp_dir().join(format!("vdl_jm_dir_uniq_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let first = dir.join("Vol.1");
        fs::create_dir_all(&first).unwrap();
        let next = unique_dir_path(&first);
        assert_eq!(next.file_name().and_then(|s| s.to_str()), Some("Vol.1_1"));

        // 空标题兜底 JM 车号
        let empty = VideoInfo {
            aweme_id: "1224178".into(),
            title: "///".into(),
            source: "jmcomic".into(),
            ..Default::default()
        };
        assert_eq!(build_jmcomic_folder_name(&empty, "1224178"), "JM1224178");

        // 命中本地 jmcover 缓存文件
        let cache_dir = dir.join("_preview_cache");
        fs::create_dir_all(&cache_dir).unwrap();
        let cover_file = cache_dir.join("jm_cover_1224178.jpg");
        fs::write(&cover_file, b"jpeg_bytes").unwrap();
        assert_eq!(
            cached_jm_cover_if_exists(&dir, "jmcover://1224178"),
            Some(cover_file)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_candidates_include_audio_upgrade_and_backups() {
        let mut info = VideoInfo {
            source: "douyin".into(),
            ..Default::default()
        };
        info.quality_options = vec![
            ("2160×2160".into(), "https://ex/2160.mp4".into()),
            ("720×720".into(), "https://ex/720.mp4".into()),
        ];
        info.url_backups.insert("https://ex/2160.mp4".into(), vec!["https://ex/2160_b.mp4".into()]);
        info.url_backups.insert("https://ex/720.mp4".into(), vec!["https://ex/720_b.mp4".into()]);
        info.audio_upgrade_map.insert("https://ex/2160.mp4".into(), "https://ex/720.mp4".into());

        let plans = build_download_candidates(&info.quality_options, &info);
        assert_eq!(plans[0].video_urls, vec!["https://ex/2160.mp4", "https://ex/2160_b.mp4"]);
        assert!(plans[0].audio_urls.is_empty());
        assert_eq!(plans[0].audio_upgrade_urls, vec!["https://ex/720.mp4", "https://ex/720_b.mp4"]);
        assert!(plans[1].audio_upgrade_urls.is_empty());
    }
}
