//! 异步任务调度管理器（多并发队列 + 候选源降级 + DASH 合并 + 实时进度广播 + 剪贴板）。
use crate::http_pool::HttpPool;
use crate::media_tools::{find_ffmpeg, mp4_to_gif, mux_video_audio};
use crate::models::{DownloadTaskInfo, TaskStatus};
use crate::transport::{download_to_file, prepare_target_path, TransportError};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, Semaphore};

#[derive(Debug, Clone)]
pub struct DownloadCandidate {
    pub video_urls: Vec<String>,
    pub audio_urls: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct EnqueueRequest {
    pub name: String,
    pub quality: String,
    pub save_path: PathBuf,
    pub cookie: String,
    pub cover_url: String,
    pub convert_to_gif: bool,
    pub gif_path: Option<PathBuf>,
    pub plans: Vec<DownloadCandidate>,
}

struct TaskControl {
    cancel: Arc<AtomicBool>,
    req: EnqueueRequest,
}

#[derive(Clone)]
pub struct DownloadManager {
    pool: HttpPool,
    base_dir: PathBuf,
    tasks: Arc<Mutex<Vec<DownloadTaskInfo>>>,
    controls: Arc<Mutex<HashMap<String, TaskControl>>>,
    semaphore: Arc<Semaphore>,
    segment_enabled: Arc<AtomicBool>,
    segment_connections: Arc<std::sync::atomic::AtomicUsize>,
    tx: broadcast::Sender<DownloadTaskInfo>,
    next_id: Arc<std::sync::atomic::AtomicU64>,
}

impl DownloadManager {
    pub fn new(
        pool: HttpPool,
        base_dir: PathBuf,
        max_concurrent: usize,
        segment_enabled: bool,
        segment_connections: usize,
    ) -> Self {
        let (tx, _) = broadcast::channel(512);
        Self {
            pool,
            base_dir,
            tasks: Arc::new(Mutex::new(Vec::new())),
            controls: Arc::new(Mutex::new(HashMap::new())),
            semaphore: Arc::new(Semaphore::new(max_concurrent.clamp(1, 16))),
            segment_enabled: Arc::new(AtomicBool::new(segment_enabled)),
            segment_connections: Arc::new(std::sync::atomic::AtomicUsize::new(
                segment_connections.clamp(1, 32),
            )),
            tx,
            next_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DownloadTaskInfo> {
        self.tx.subscribe()
    }

    pub fn update_settings(&self, segment_enabled: bool, connections: usize) {
        self.segment_enabled.store(segment_enabled, Ordering::Relaxed);
        self.segment_connections
            .store(connections.clamp(1, 32), Ordering::Relaxed);
    }

    pub fn all_tasks(&self) -> Vec<DownloadTaskInfo> {
        self.tasks.lock().unwrap().clone()
    }

    pub fn enqueue(&self, req: EnqueueRequest) -> DownloadTaskInfo {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let task_id = format!("t_{seq:06}");
        let primary_url = req
            .plans
            .first()
            .and_then(|p| p.video_urls.first())
            .cloned()
            .unwrap_or_default();

        let info = DownloadTaskInfo {
            task_id: task_id.clone(),
            url: primary_url,
            save_path: req.save_path.to_string_lossy().into_owned(),
            name: req.name.clone(),
            quality: req.quality.clone(),
            total: 0,
            downloaded: 0,
            speed: 0.0,
            status: TaskStatus::Waiting,
            error: String::new(),
            cover_url: req.cover_url.clone(),
            convert_to_gif: req.convert_to_gif,
            gif_path: req
                .gif_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };

        let cancel = Arc::new(AtomicBool::new(false));
        {
            self.tasks.lock().unwrap().insert(0, info.clone());
            self.controls.lock().unwrap().insert(
                task_id.clone(),
                TaskControl {
                    cancel: cancel.clone(),
                    req: req.clone(),
                },
            );
        }
        let _ = self.tx.send(info.clone());
        crate::applog::info(
            "download",
            format!("入队 {} | {} | 保存到 {}", info.task_id, info.name, info.save_path),
        );

        self.spawn_worker(task_id, req, cancel);
        info
    }

    pub fn cancel(&self, task_id: &str) {
        if let Some(ctrl) = self.controls.lock().unwrap().get(task_id) {
            ctrl.cancel.store(true, Ordering::Relaxed);
        }
        self.mutate_task(task_id, |t| {
            if matches!(t.status, TaskStatus::Waiting | TaskStatus::Downloading) {
                t.status = TaskStatus::Cancelled;
            }
        });
    }

    pub fn retry(&self, task_id: &str) -> bool {
        let req = {
            let mut ctrls = self.controls.lock().unwrap();
            let Some(ctrl) = ctrls.get_mut(task_id) else {
                return false;
            };
            ctrl.cancel = Arc::new(AtomicBool::new(false));
            (ctrl.req.clone(), ctrl.cancel.clone())
        };
        self.mutate_task(task_id, |t| {
            t.status = TaskStatus::Waiting;
            t.error.clear();
            t.downloaded = 0;
            t.speed = 0.0;
        });
        self.spawn_worker(task_id.to_string(), req.0, req.1);
        true
    }

    pub fn remove_task(&self, task_id: &str) {
        self.cancel(task_id);
        self.tasks.lock().unwrap().retain(|t| t.task_id != task_id);
        self.controls.lock().unwrap().remove(task_id);
    }

    /// 记录外部 Sidecar 任务（如禁漫切片反混淆下载）使其与普通下载统一展示于任务列表并支持取消/进度。
    pub fn insert_external_task(&self, name: &str, quality: &str, url: &str) -> DownloadTaskInfo {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let task_id = format!("t_{seq:06}");
        let info = DownloadTaskInfo {
            task_id: task_id.clone(),
            url: url.to_string(),
            save_path: String::new(),
            name: name.to_string(),
            quality: quality.to_string(),
            total: 0,
            downloaded: 0,
            speed: 0.0,
            status: TaskStatus::Downloading,
            error: String::new(),
            cover_url: String::new(),
            convert_to_gif: false,
            gif_path: String::new(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.controls.lock().unwrap().insert(
            task_id.clone(),
            TaskControl {
                cancel,
                req: EnqueueRequest {
                    name: info.name.clone(),
                    quality: info.quality.clone(),
                    save_path: PathBuf::new(),
                    cookie: String::new(),
                    cover_url: String::new(),
                    convert_to_gif: false,
                    gif_path: None,
                    plans: Vec::new(),
                },
            },
        );
        self.tasks.lock().unwrap().insert(0, info.clone());
        let _ = self.tx.send(info.clone());
        info
    }

    pub fn external_cancel_token(&self, task_id: &str) -> Option<Arc<AtomicBool>> {
        self.controls
            .lock()
            .unwrap()
            .get(task_id)
            .map(|c| c.cancel.clone())
    }

    pub fn update_external_progress(&self, task_id: &str, downloaded: u64, total: u64) {
        self.mutate_task(task_id, |t| {
            t.downloaded = downloaded;
            t.total = total.max(downloaded);
            if matches!(t.status, TaskStatus::Waiting) {
                t.status = TaskStatus::Downloading;
            }
        });
    }

    pub fn finish_external_task(&self, task_id: &str, save_path: Option<&str>, err: Option<&str>) {
        let was_cancelled = self
            .controls
            .lock()
            .unwrap()
            .get(task_id)
            .is_some_and(|c| c.cancel.load(Ordering::Relaxed));
        self.mutate_task(task_id, |t| {
            if let Some(p) = save_path {
                t.save_path = p.to_string();
                if t.total == 0 {
                    t.total = 1;
                }
                t.downloaded = t.total;
                t.status = TaskStatus::Completed;
            } else if was_cancelled {
                t.status = TaskStatus::Cancelled;
            } else {
                t.status = TaskStatus::Failed;
                t.error = err.unwrap_or("任务失败").to_string();
            }
        });
    }

    fn mutate_task(&self, task_id: &str, f: impl FnOnce(&mut DownloadTaskInfo)) {
        let updated = {
            let mut g = self.tasks.lock().unwrap();
            let Some(item) = g.iter_mut().find(|t| t.task_id == task_id) else {
                return;
            };
            f(item);
            item.clone()
        };
        let _ = self.tx.send(updated);
    }

    fn spawn_worker(&self, task_id: String, req: EnqueueRequest, cancel: Arc<AtomicBool>) {
        let mgr = self.clone();
        tokio::spawn(async move {
            let _permit = mgr.semaphore.acquire().await;
            if cancel.load(Ordering::Relaxed) {
                mgr.mutate_task(&task_id, |t| t.status = TaskStatus::Cancelled);
                return;
            }
            mgr.mutate_task(&task_id, |t| t.status = TaskStatus::Downloading);

            match mgr.run_task(&task_id, &req, cancel.clone()).await {
                Ok(final_bytes) => {
                    crate::applog::info(
                        "download",
                        format!("下载完成 {task_id} | {final_bytes} 字节 | {}", req.save_path.display()),
                    );
                    mgr.mutate_task(&task_id, |t| {
                        t.status = TaskStatus::Completed;
                        t.downloaded = final_bytes.max(t.downloaded);
                        if t.total < t.downloaded {
                            t.total = t.downloaded;
                        }
                        t.speed = 0.0;
                        t.error.clear();
                    });
                }
                Err(err) => {
                    let cancelled = cancel.load(Ordering::Relaxed) || err == "下载已取消";
                    if cancelled {
                        crate::applog::warn("download", format!("下载取消 {task_id}"));
                    } else {
                        crate::applog::error("download", format!("下载失败 {task_id}: {err}"));
                    }
                    mgr.mutate_task(&task_id, |t| {
                        t.status = if cancelled {
                            TaskStatus::Cancelled
                        } else {
                            TaskStatus::Failed
                        };
                        t.speed = 0.0;
                        t.error = if cancelled { String::new() } else { err };
                    });
                }
            }
        });
    }

    async fn run_task(
        &self,
        task_id: &str,
        req: &EnqueueRequest,
        cancel: Arc<AtomicBool>,
    ) -> Result<u64, String> {
        let clean_target = prepare_target_path(&req.save_path).map_err(|e| e.to_string())?;
        let seg_on = self.segment_enabled.load(Ordering::Relaxed);
        let conns = self.segment_connections.load(Ordering::Relaxed);
        let mut last_err = String::from("没有可用下载地址");

        for plan in &req.plans {
            let video_cands = self.pool.health.sort_candidates(plan.video_urls.clone());
            let audio_cands = self.pool.health.sort_candidates(plan.audio_urls.clone());
            let has_audio = !audio_cands.is_empty();

            for v_url in &video_cands {
                if cancel.load(Ordering::Relaxed) {
                    return Err("下载已取消".into());
                }
                let video_dest = if has_audio {
                    PathBuf::from(format!("{}.vpart", clean_target.display()))
                } else {
                    clean_target.clone()
                };

                let mgr_cb = self.clone();
                let tid_cb = task_id.to_string();
                let res = download_to_file(
                    &self.pool,
                    v_url,
                    &req.cookie,
                    &video_dest,
                    conns,
                    seg_on,
                    cancel.clone(),
                    move |got, total, bps| {
                        mgr_cb.mutate_task(&tid_cb, |t| {
                            t.downloaded = got;
                            if total > 0 {
                                t.total = total;
                            }
                            t.speed = bps;
                        });
                    },
                )
                .await;

                match res {
                    Ok(v_bytes) => {
                        if has_audio {
                            let Some(ffmpeg) = find_ffmpeg(&self.base_dir) else {
                                let _ = fs::remove_file(&video_dest);
                                return Err("缺少 ffmpeg.exe，无法合并 DASH 音视频轨".into());
                            };
                            let audio_dest =
                                PathBuf::from(format!("{}.apart", clean_target.display()));
                            let mut audio_ok = false;
                            for a_url in &audio_cands {
                                if download_to_file(
                                    &self.pool,
                                    a_url,
                                    &req.cookie,
                                    &audio_dest,
                                    conns.min(4),
                                    seg_on,
                                    cancel.clone(),
                                    |_, _, _| {},
                                )
                                .await
                                .is_ok()
                                {
                                    audio_ok = true;
                                    break;
                                }
                            }
                            if !audio_ok {
                                let _ = fs::remove_file(&video_dest);
                                last_err = "伴随音频轨下载失败".into();
                                continue;
                            }
                            self.mutate_task(task_id, |t| t.status = TaskStatus::Merging);
                            let mux_res = tokio::task::spawn_blocking(move || {
                                let r = mux_video_audio(&ffmpeg, &video_dest, &audio_dest, &clean_target);
                                let _ = fs::remove_file(&video_dest);
                                let _ = fs::remove_file(&audio_dest);
                                r
                            })
                            .await
                            .map_err(|e| format!("合并线程异常: {e}"))?;
                            mux_res?;
                            let final_sz = fs::metadata(&req.save_path).map(|m| m.len()).unwrap_or(v_bytes);
                            return Ok(final_sz);
                        }

                        if req.convert_to_gif {
                            if let (Some(ffmpeg), Some(gif_p)) =
                                (find_ffmpeg(&self.base_dir), req.gif_path.clone())
                            {
                                let src = clean_target.clone();
                                let _ = tokio::task::spawn_blocking(move || {
                                    let _ = mp4_to_gif(&ffmpeg, &src, &gif_p, 0.0, 0.0, 15, 540);
                                })
                                .await;
                            }
                        }
                        return Ok(v_bytes);
                    }
                    Err(TransportError::SignedUrlExpired) => {
                        return Err(TransportError::SignedUrlExpired.to_string());
                    }
                    Err(TransportError::Cancelled) => return Err("下载已取消".into()),
                    Err(e) => {
                        last_err = e.to_string();
                    }
                }
            }
        }
        Err(last_err)
    }
}

/// 将文件放入 Windows 系统剪贴板 (`CF_HDROP`)，方便 Ctrl+V 直接粘贴视频。
#[cfg(windows)]
pub fn copy_file_to_clipboard(path: &std::path::Path) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows_sys::Win32::UI::Shell::DROPFILES;

    const CF_HDROP: u32 = 15;
    let wide: Vec<u16> = OsStr::new(path)
        .encode_wide()
        .chain([0u16, 0u16])
        .collect();
    let header_size = std::mem::size_of::<DROPFILES>();
    let total_bytes = header_size + wide.len() * 2;

    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, total_bytes);
        if hmem.is_null() {
            return Err("GlobalAlloc 失败".into());
        }
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            return Err("GlobalLock 失败".into());
        }
        let drop_ptr = ptr as *mut DROPFILES;
        (*drop_ptr).pFiles = header_size as u32;
        (*drop_ptr).pt.x = 0;
        (*drop_ptr).pt.y = 0;
        (*drop_ptr).fNC = 0;
        (*drop_ptr).fWide = 1;
        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr.add(header_size), wide.len() * 2);
        GlobalUnlock(hmem);

        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err("无法打开剪贴板".into());
        }
        EmptyClipboard();
        let res = SetClipboardData(CF_HDROP, hmem);
        CloseClipboard();
        if res.is_null() {
            return Err("SetClipboardData 失败".into());
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn copy_file_to_clipboard(_path: &std::path::Path) -> Result<(), String> {
    Ok(())
}
