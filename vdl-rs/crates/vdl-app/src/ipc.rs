//! 原生窗口与本地异步命令调度。
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use vdl_core::applog;
use vdl_core::config::{resolve_theme_dark, system_prefers_dark, ConfigStore};
use vdl_core::downloader::{copy_file_to_clipboard, DownloadManager};
use vdl_core::http_pool::HttpPool;
use vdl_core::library::{is_video_file_entry, norm_path_key, update_videos, VideoEntry};
use vdl_core::media_proxy::MediaProxyServer;
use vdl_core::models::{DownloadTaskInfo, DownloadedIndex};
use vdl_core::paths::RuntimePaths;
use vdl_core::proxy::{ProxyManager, ProxyMode};
use vdl_parsers::{extract_sniffable_link, SiteContext};

#[path = "ipc_library.rs"]
mod library;
#[path = "ipc_parse.rs"]
mod parse;
#[cfg(test)]
pub(super) use parse::preview_payload;
#[path = "ipc_settings.rs"]
mod settings;
#[path = "ipc_system.rs"]
mod system;
#[path = "ipc_tasks.rs"]
mod tasks;
#[path = "ipc_tools.rs"]
mod tools;
#[path = "library_commands.rs"]
mod library_commands;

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

pub struct AppState {
    pub config: ConfigStore,
    pub rt_paths: RuntimePaths,
    pub proxy: ProxyManager,
    pub pool: HttpPool,
    pub downloader: DownloadManager,
    pub media_proxy: MediaProxyServer,
    started_at: Instant,
    ready_ms: OnceLock<f64>,
    ready_notify: Arc<tokio::sync::Notify>,
    closing: AtomicBool,
    event_tx: tokio::sync::mpsc::UnboundedSender<Value>,
    progress_tx: tokio::sync::broadcast::Sender<Value>,
    pub(super) next_tool_id: std::sync::atomic::AtomicU64,
    tool_cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
    pub(super) parse_slots: tokio::sync::Semaphore,
    pub(super) bili_events: OnceLock<tao::event_loop::EventLoopProxy<crate::UserEvent>>,
    pub(super) bili_sequence: std::sync::atomic::AtomicU64,
    pub(super) bili_page_lock: tokio::sync::Mutex<()>,
    pub(super) downloaded_index: Mutex<Option<(PathBuf, Instant, DownloadedIndex)>>,
    suppressed_clipboard: Mutex<Vec<(String, Instant)>>,
    accounts_cache: Mutex<Option<Value>>,
}

impl AppState {
    pub async fn start(
        config: ConfigStore,
        rt_paths: RuntimePaths,
        started_at: Instant,
        event_tx: tokio::sync::mpsc::UnboundedSender<Value>,
        progress_tx: tokio::sync::broadcast::Sender<Value>,
    ) -> std::io::Result<Self> {
        let cfg = config.snapshot();
        let proxy = ProxyManager::new(ProxyMode::parse(&cfg.proxy_mode), &cfg.proxy_value);
        let pool = HttpPool::new(proxy.clone());
        let downloader = DownloadManager::new(
            pool.clone(),
            cfg.max_concurrent,
            cfg.segment_download,
            cfg.segment_connections,
        );
        let media_proxy = MediaProxyServer::start(pool.isolated_fork()).await?;
        Ok(Self {
            config,
            rt_paths,
            proxy,
            pool,
            downloader,
            media_proxy,
            started_at,
            ready_ms: OnceLock::new(),
            ready_notify: Arc::new(tokio::sync::Notify::new()),
            closing: AtomicBool::new(false),
            event_tx,
            progress_tx,
            next_tool_id: std::sync::atomic::AtomicU64::new(1),
            tool_cancels: Mutex::new(HashMap::new()),
            parse_slots: tokio::sync::Semaphore::new(2),
            bili_events: OnceLock::new(),
            bili_sequence: std::sync::atomic::AtomicU64::new(1),
            bili_page_lock: tokio::sync::Mutex::new(()),
            downloaded_index: Mutex::new(None),
            suppressed_clipboard: Mutex::new(Vec::new()),
            accounts_cache: Mutex::new(None),
        })
    }

    pub fn cached_account_statuses(&self) -> Value {
        if let Some(cached) = self.accounts_cache.lock().unwrap().as_ref() {
            return cached.clone();
        }
        self.refresh_account_statuses()
    }

    pub fn refresh_account_statuses(&self) -> Value {
        let val = self.account_statuses();
        *self.accounts_cache.lock().unwrap() = Some(val.clone());
        val
    }

    pub fn build_boot_init_payload(&self, include_accounts: bool) -> Value {
        let cfg = self.config.snapshot();
        let proxy_desc = self.proxy.describe_cached();
        let sys_theme = if system_prefers_dark() { "dark" } else { "light" };
        let res_theme = if resolve_theme_dark(&cfg.theme) { "dark" } else { "light" };
        let log_path = applog::log_file_path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let log_dir = applog::log_file_path()
            .and_then(|p| p.parent().map(|d| d.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let mut payload = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "boot_ms": self.ready_ms.get(),
            "config": cfg,
            "system_theme": sys_theme,
            "resolved_theme": res_theme,
            "proxy_desc": proxy_desc,
            "kernel_ready": vdl_parsers::ytdlp::executable().is_some(),
            "log_path": log_path,
            "log_dir": log_dir,
            "media_proxy_url": self.media_proxy.base_url(),
            "tasks": self.downloader.all_tasks(),
        });
        if include_accounts {
            payload["accounts"] = self.cached_account_statuses();
        } else if let Some(cached) = self.accounts_cache.lock().unwrap().as_ref() {
            payload["accounts"] = cached.clone();
        }
        payload
    }

    #[cfg(test)]
    pub async fn wait_ready_or_timeout(&self, timeout: Duration) {
        if self.ready_ms.get().is_some() {
            return;
        }
        let _ = tokio::time::timeout(timeout, self.ready_notify.notified()).await;
    }

    pub fn push_event(&self, kind: &str, mut body: Value) {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("type".into(), Value::String(kind.to_string()));
        }
        if kind == "tool_progress" {
            let _ = self.progress_tx.send(body);
        } else {
            let _ = self.event_tx.send(body);
        }
    }

    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    pub fn begin_shutdown(&self) -> bool {
        if self.closing.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.parse_slots.close();
        self.downloader.cancel_all();
        for flag in self.tool_cancels.lock().unwrap().values() {
            flag.store(true, Ordering::Relaxed);
        }
        true
    }

    pub async fn wait_for_tools(&self) {
        while !self.tool_cancels.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    pub fn register_tool_cancel(&self, job_id: &str) -> Arc<AtomicBool> {
        let mut cancels = self.tool_cancels.lock().unwrap();
        let flag = Arc::new(AtomicBool::new(self.is_closing()));
        cancels.insert(job_id.to_string(), flag.clone());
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
        let now = Instant::now();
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
        let now = Instant::now();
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
        self.downloaded_index.lock().unwrap().take();
        let path = PathBuf::from(&task.save_path);
        if is_video_file_entry(&path, &task.name) && path.is_file() {
            let result = update_videos(&self.video_lib_path(), |doc| {
                let key = norm_path_key(&path);
                if !path.is_file() || doc.videos.iter().any(|v| norm_path_key(Path::new(&v.path)) == key) {
                    return Ok(((), false));
                }
                doc.videos.insert(
                    0,
                    VideoEntry {
                        path: task.save_path.clone(),
                        title: task.name.clone(),
                        folder: path
                            .parent()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        ..Default::default()
                    },
                );
                Ok(((), true))
            });
            if let Err(err) = result {
                applog::error("library.video", format!("下载完成，自动入库失败: {err}"));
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
        settings::build_account_statuses(self)
    }
}

pub async fn dispatch_ipc(state: Arc<AppState>, req: IpcRequest) -> IpcResponse {
    let id = req.id;
    let result = if req.cmd == "parse.share" {
        parse::parse_share_cmd(&state, req.params).await
    } else {
        handle_cmd(state, &req.cmd, req.params).await.map_err(vdl_parsers::ShareError::from)
    };
    ipc_result(id, result)
}

pub(super) fn ipc_result(id: u64, result: Result<Value, vdl_parsers::ShareError>) -> IpcResponse {
    match result {
        Ok(data) => IpcResponse {
            id,
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(err) => IpcResponse {
            id,
            ok: false,
            data: err.work_page.map(|url| json!({ "work_page": url })),
            error: Some(err.message),
        },
    }
}

async fn handle_cmd(state: Arc<AppState>, cmd: &str, params: Value) -> Result<Value, String> {
    match cmd {
        "app.init" => {
            let payload = state.build_boot_init_payload(true);
            applog::info("init", "Rust 桌面服务就绪");
            Ok(payload)
        }
        "app.ready" => {
            let elapsed = state.ready_ms.get_or_init(|| {
                let ms = (state.started_at.elapsed().as_secs_f64() * 100_000.0).round() / 100.0;
                applog::info("main", format!("首页就绪: {ms:.2}ms"));
                state.ready_notify.notify_waiters();
                let state = state.clone();
                tokio::task::spawn_blocking(move || {
                    state.proxy.active_proxy();
                    state.push_event("proxy_ready", json!({ "proxy_desc": state.proxy.describe_cached() }));
                });
                ms
            });
            Ok(json!({ "boot_ms": elapsed }))
        }
        "library.videos.cover" => {
            library::video_cover(&state, params["path"].as_str().unwrap_or("")).await
        }
        cmd if cmd.starts_with("library.") => {
            let cmd = cmd.to_string();
            tokio::task::spawn_blocking(move || library_commands::handle(&state, &cmd, params))
                .await
                .map_err(|e| e.to_string())?
        }
        cmd if cmd.starts_with("parse.")
            || cmd.starts_with("preview.") =>
        {
            parse::handle(&state, cmd, params).await
        }
        cmd if cmd.starts_with("download.") => tasks::handle(state, cmd, params).await,
        cmd if cmd.starts_with("tools.") => tools::handle(state, cmd, params).await,
        cmd if cmd.starts_with("settings.")
            || cmd.starts_with("logs.")
            || cmd.starts_with("clipboard.")
            || cmd.starts_with("core.") =>
        {
            settings::handle(&state, cmd, params).await
        }
        cmd if cmd.starts_with("system.") => system::handle(cmd, params).await,
        _ => Err(format!("未知 IPC 命令: {cmd}")),
    }
}

#[cfg(test)]
mod tests {
    use super::tasks::{build_stem_at, create_album_dir};
    use super::*;
    use chrono::{Local, TimeZone};
    use std::fs;
    use vdl_core::download_plan::build_download_candidates;
    use vdl_core::library::{load_json_or_default, save_json_atomic, MangaBook, MangaLibraryDoc};
    use vdl_core::models::VideoInfo;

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
    fn preview_and_download_reject_retired_media_fields() {
        for info in [
            json!({"source":"jmcomic"}),
            json!({"play_url":"jmcomic://album/123"}),
            json!({"cover_url":"jmcover://123"}),
            json!({"image_urls":["https://www.18comic.vip/photo/123"]}),
            json!({"url_backups":{"a":["https://comic18j-fufi.com/album/123"]}}),
        ] {
            let result = parse::media_info_from_ipc(&json!({"info":info}));
            assert!(result.unwrap_err().contains("已停止支持"));
        }
        let actual = parse::media_info_from_ipc(&json!({"info":sample_info()})).unwrap();
        assert_eq!(actual.source, "douyin");
    }

    #[test]
    fn build_stem_matches_five_naming_rules() {
        let info = sample_info();
        let dt = Local.with_ymd_and_hms(2026, 12, 8, 15, 30, 5).unwrap();
        assert_eq!(build_stem_at(&info, "timestamp", dt), "20261208_153005");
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
        assert!(uniq.starts_with(
            "douyin_7716774470106500371_【自制ai动画】聊斋系列之《陆判》（上）：test_title_20261208_153005"
        ));
        assert!(uniq.chars().count() <= 150);
    }

    #[test]
    fn suppress_clipboard_consumes_self_copied_text_within_window() {
        let rt_paths = vdl_core::paths::discover_runtime_paths();
        let dir = std::env::temp_dir().join(format!("vdl_clip_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cfg = ConfigStore::load_or_default(dir.join("cfg.json"));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (event_tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (progress_tx, _) = tokio::sync::broadcast::channel(8);
        let state = rt
            .block_on(AppState::start(cfg, rt_paths, Instant::now(), event_tx, progress_tx))
            .unwrap();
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

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (event_tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (progress_tx, _) = tokio::sync::broadcast::channel(8);
        let state = rt
            .block_on(AppState::start(cfg, rt_paths, Instant::now(), event_tx, progress_tx))
            .unwrap();
        let state = Arc::new(state);
        let ext_task = rt.block_on(async {
            let (completed, mut events) = tokio::sync::mpsc::unbounded_channel();
            state.downloader.set_completion_sender(completed);
            let folder = book_dir.to_string_lossy().into_owned();
            let task = state.downloader.enqueue_external(
                "本地漫画示例",
                "本地目录",
                &book_dir.to_string_lossy(),
                move |_, _| {
                    let folder = folder.clone();
                    async move { Ok(folder) }
                },
            );
            let done = tokio::time::timeout(Duration::from_secs(2), events.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(done.task_id, task.task_id);
            task
        });

        let lib_path = state.manga_lib_path();
        let doc = MangaLibraryDoc {
            revision: 1,
            books: vec![MangaBook {
                folder: book_dir.to_string_lossy().into_owned(),
                title: "本地漫画示例".into(),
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
        assert!(!book_dir.exists(), "漫画目录应已被删除");
        assert!(state.downloader.all_tasks().is_empty());
        let after_lib: MangaLibraryDoc = load_json_or_default(&lib_path);
        assert!(after_lib.books.is_empty(), "书架中的关联记录也应已移出");

        let outside = dir.join("outside.txt");
        fs::write(&outside, b"keep").unwrap();
        let outside_resp = rt.block_on(dispatch_ipc(
            state.clone(),
            IpcRequest {
                id: 2,
                cmd: "download.delete_file".into(),
                params: json!({ "task_id": "", "path": outside.to_string_lossy() }),
            },
        ));
        assert!(!outside_resp.ok, "下载目录外的文件不应被删除");
        assert!(outside.is_file());
        let empty_resp = rt.block_on(dispatch_ipc(
            state.clone(),
            IpcRequest {
                id: 3,
                cmd: "download.delete_file".into(),
                params: json!({ "task_id": "", "path": "" }),
            },
        ));
        assert!(!empty_resp.ok, "空路径必须被拒绝");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn album_with_a_dotted_name_never_overwrites_existing_files() {
        let dir = std::env::temp_dir().join(format!("_tmp_vdl_album_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let first = dir.join("Vol.1");
        fs::create_dir_all(&first).unwrap();
        let original = first.join("001.jpg");
        fs::write(&original, b"existing").unwrap();
        let next = create_album_dir(&first).unwrap();
        assert_eq!(next, dir.join("Vol.1_1"));
        assert!(next.is_dir());
        assert_eq!(fs::read(original).unwrap(), b"existing");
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

    #[test]
    fn boot_init_payload_defers_accounts_and_ready_notifies_waiters() {
        let mut rt_paths = vdl_core::paths::discover_runtime_paths();
        let dir = std::env::temp_dir().join(format!("vdl_boot_ipc_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        rt_paths.app_base_dir = dir.clone();
        rt_paths.config_path = dir.join("cfg.json");
        rt_paths.profile_root_dir = dir.clone();

        let cfg = ConfigStore::load_or_default(rt_paths.config_path.clone());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (event_tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (progress_tx, _) = tokio::sync::broadcast::channel(8);
        let state = Arc::new(
            rt.block_on(AppState::start(cfg, rt_paths, Instant::now(), event_tx, progress_tx))
                .unwrap(),
        );

        let initial = state.build_boot_init_payload(false);
        assert!(initial.get("config").is_some());
        assert!(initial.get("accounts").is_none(), "未预热时应省略 accounts 字段");
        assert!(initial.get("boot_ms").is_some());

        let ready_resp = rt.block_on(dispatch_ipc(
            state.clone(),
            IpcRequest {
                id: 1,
                cmd: "app.ready".into(),
                params: json!({}),
            },
        ));
        assert!(ready_resp.ok);
        assert!(ready_resp
            .data
            .as_ref()
            .and_then(|v| v.get("boot_ms"))
            .and_then(|v| v.as_f64())
            .is_some());
        rt.block_on(state.wait_ready_or_timeout(Duration::from_millis(50)));

        let accounts_resp = rt.block_on(dispatch_ipc(
            state.clone(),
            IpcRequest {
                id: 2,
                cmd: "settings.accounts".into(),
                params: json!({}),
            },
        ));
        assert!(accounts_resp.ok);
        let accounts = accounts_resp.data.as_ref().unwrap()["accounts"].as_object().unwrap();
        assert_eq!(accounts.len(), 6);
        assert!(accounts.contains_key("bilibili"));

        let warmed = state.build_boot_init_payload(false);
        assert!(warmed.get("accounts").is_some(), "预热/查询后应直接复用 accounts 缓存");
        let _ = fs::remove_dir_all(&dir);
    }
}
