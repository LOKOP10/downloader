//! 异步任务调度管理器（多并发队列 + 候选源降级 + DASH 合并 + 实时进度广播 + 剪贴板）。
use crate::http_pool::HttpPool;
use crate::media_tools::{find_ffmpeg, mp4_to_gif_advanced, mux_video_audio, Mp4ToGifOptions};
use crate::models::{DownloadTaskInfo, TaskStatus};
use crate::transport::{
    cleanup_temp_artifacts, download_to_file, prepare_target_path, temp_mux_path, TransportError,
};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, Semaphore};

#[derive(Debug, Clone, Default)]
pub struct DownloadCandidate {
    pub video_urls: Vec<String>,
    pub audio_urls: Vec<String>,
    /// 可选高音质伴随源（如抖音 720p `128k AAC-LC` MP4）：
    /// 本机存在 `ffmpeg` 且抓包合并成功时执行 `-map 0:v:0 -map 1:a:0 -c copy` 无损替换音频；
    /// 缺 `ffmpeg` 或伴随源/混流失败时安全保留原视频轨。
    pub audio_upgrade_urls: Vec<String>,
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
    generation: u64,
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
                    generation: 1,
                },
            );
        }
        let _ = self.tx.send(info.clone());
        crate::applog::info(
            "download",
            format!("入队 {} | {} | 保存到 {}", info.task_id, info.name, info.save_path),
        );

        self.spawn_worker(task_id, req, cancel, 1);
        info
    }

    pub fn cancel(&self, task_id: &str) {
        if let Some(ctrl) = self.controls.lock().unwrap().get(task_id) {
            ctrl.cancel.store(true, Ordering::Relaxed);
        }
        self.mutate_task(task_id, |t| {
            if matches!(
                t.status,
                TaskStatus::Waiting | TaskStatus::Downloading | TaskStatus::Merging
            ) {
                t.status = TaskStatus::Cancelled;
            }
        });
    }

    pub fn retry(&self, task_id: &str) -> bool {
        let (req, cancel, run_gen, name) = {
            let mut ctrls = self.controls.lock().unwrap();
            let Some(ctrl) = ctrls.get_mut(task_id) else {
                return false;
            };
            ctrl.cancel.store(true, Ordering::Relaxed);
            ctrl.cancel = Arc::new(AtomicBool::new(false));
            ctrl.generation = ctrl.generation.saturating_add(1);
            (
                ctrl.req.clone(),
                ctrl.cancel.clone(),
                ctrl.generation,
                ctrl.req.name.clone(),
            )
        };
        crate::applog::info("download", format!("重试任务 {task_id} (#{run_gen}) | {name}"));
        self.mutate_task(task_id, |t| {
            t.status = TaskStatus::Waiting;
            t.error.clear();
            t.downloaded = 0;
            t.speed = 0.0;
        });
        self.spawn_worker(task_id.to_string(), req, cancel, run_gen);
        true
    }

    pub fn remove_task(&self, task_id: &str) {
        if let Some(ctrl) = self.controls.lock().unwrap().remove(task_id) {
            ctrl.cancel.store(true, Ordering::Relaxed);
        }
        self.tasks.lock().unwrap().retain(|t| t.task_id != task_id);
        crate::applog::info("download", format!("移除任务 {task_id}"));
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
                generation: 1,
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

    fn is_current_generation(&self, task_id: &str, run_gen: u64) -> bool {
        self.controls
            .lock()
            .unwrap()
            .get(task_id)
            .is_some_and(|c| c.generation == run_gen)
    }

    fn mutate_task_for_gen(
        &self,
        task_id: &str,
        run_gen: u64,
        f: impl FnOnce(&mut DownloadTaskInfo),
    ) {
        if !self.is_current_generation(task_id, run_gen) {
            return;
        }
        self.mutate_task(task_id, f);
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

    fn spawn_worker(
        &self,
        task_id: String,
        req: EnqueueRequest,
        cancel: Arc<AtomicBool>,
        run_gen: u64,
    ) {
        let mgr = self.clone();
        tokio::spawn(async move {
            let _permit = mgr.semaphore.acquire().await;
            if cancel.load(Ordering::Relaxed) || !mgr.is_current_generation(&task_id, run_gen) {
                mgr.mutate_task_for_gen(&task_id, run_gen, |t| t.status = TaskStatus::Cancelled);
                return;
            }
            mgr.mutate_task_for_gen(&task_id, run_gen, |t| t.status = TaskStatus::Downloading);

            match mgr.run_task(&task_id, &req, cancel.clone(), run_gen).await {
                Ok(final_bytes) => {
                    if !mgr.is_current_generation(&task_id, run_gen) {
                        return;
                    }
                    crate::applog::info(
                        "download",
                        format!("下载完成 {task_id} | {final_bytes} 字节 | {}", req.save_path.display()),
                    );
                    mgr.mutate_task_for_gen(&task_id, run_gen, |t| {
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
                    if !mgr.is_current_generation(&task_id, run_gen) {
                        return;
                    }
                    let cancelled = cancel.load(Ordering::Relaxed) || err == "下载已取消";
                    if cancelled {
                        crate::applog::warn("download", format!("下载取消 {task_id}"));
                    } else {
                        crate::applog::error("download", format!("下载失败 {task_id}: {err}"));
                    }
                    mgr.mutate_task_for_gen(&task_id, run_gen, |t| {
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

    async fn download_first_candidate(
        &self,
        cands: &[String],
        cookie: &str,
        dest: &Path,
        conns: usize,
        seg_on: bool,
        cancel: &Arc<AtomicBool>,
    ) -> Result<(), TransportError> {
        let mut last_err = TransportError::InvalidContent("无可用伴音候选地址".into());
        for url in cands {
            if cancel.load(Ordering::Relaxed) {
                return Err(TransportError::Cancelled);
            }
            match download_to_file(
                &self.pool,
                url,
                cookie,
                dest,
                conns,
                seg_on,
                cancel.clone(),
                |_, _, _| {},
            )
            .await
            {
                Ok(_) => return Ok(()),
                Err(TransportError::Cancelled) => return Err(TransportError::Cancelled),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    async fn run_task(
        &self,
        task_id: &str,
        req: &EnqueueRequest,
        cancel: Arc<AtomicBool>,
        run_gen: u64,
    ) -> Result<u64, String> {
        let clean_target = prepare_target_path(&req.save_path).map_err(|e| e.to_string())?;
        let seg_on = self.segment_enabled.load(Ordering::Relaxed);
        let conns = self.segment_connections.load(Ordering::Relaxed);
        let mut last_err = String::from("没有可用下载地址");

        for plan in &req.plans {
            let video_cands = self.pool.health.sort_candidates(plan.video_urls.clone());
            let audio_cands = self.pool.health.sort_candidates(plan.audio_urls.clone());
            let has_audio = !audio_cands.is_empty();
            let upgrade_cands = if has_audio || req.convert_to_gif {
                Vec::new()
            } else {
                self.pool.health.sort_candidates(plan.audio_upgrade_urls.clone())
            };
            let upgrade_ffmpeg = if !upgrade_cands.is_empty() {
                find_ffmpeg(&self.base_dir)
            } else {
                None
            };
            if !upgrade_cands.is_empty() && upgrade_ffmpeg.is_none() {
                crate::applog::info(
                    "download",
                    format!("未检测到 ffmpeg.exe，跳过音质自动升级 {task_id}，将保留原视频"),
                );
            }
            let use_temp_video = has_audio || upgrade_ffmpeg.is_some();

            for v_url in &video_cands {
                if cancel.load(Ordering::Relaxed) {
                    return Err("下载已取消".into());
                }
                let video_dest = if use_temp_video {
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
                        mgr_cb.mutate_task_for_gen(&tid_cb, run_gen, |t| {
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
                            match self
                                .download_first_candidate(
                                    &audio_cands,
                                    &req.cookie,
                                    &audio_dest,
                                    conns.min(4),
                                    seg_on,
                                    &cancel,
                                )
                                .await
                            {
                                Ok(()) => {}
                                Err(TransportError::Cancelled) => {
                                    let _ = fs::remove_file(&video_dest);
                                    let _ = fs::remove_file(&audio_dest);
                                    return Err("下载已取消".into());
                                }
                                Err(_) => {
                                    let _ = fs::remove_file(&video_dest);
                                    let _ = fs::remove_file(&audio_dest);
                                    last_err = "伴随音频轨下载失败".into();
                                    continue;
                                }
                            }
                            self.mutate_task_for_gen(task_id, run_gen, |t| {
                                t.status = TaskStatus::Merging;
                                t.speed = 0.0;
                            });
                            if let Err(e) = mux_atomic(
                                ffmpeg,
                                video_dest.clone(),
                                audio_dest.clone(),
                                clean_target.clone(),
                                true,
                                cancel.clone(),
                            )
                            .await
                            {
                                cleanup_temp_artifacts(&clean_target);
                                return Err(e);
                            }
                            let final_sz = fs::metadata(&clean_target)
                                .map(|m| m.len())
                                .unwrap_or(v_bytes);
                            return Ok(final_sz);
                        }

                        if let Some(ffmpeg) = upgrade_ffmpeg.clone() {
                            if cancel.load(Ordering::Relaxed) {
                                let _ = fs::remove_file(&video_dest);
                                cleanup_temp_artifacts(&clean_target);
                                return Err("下载已取消".into());
                            }
                            self.mutate_task_for_gen(task_id, run_gen, |t| {
                                t.status = TaskStatus::Merging;
                                t.speed = 0.0;
                            });
                            let audio_dest =
                                PathBuf::from(format!("{}.apart", clean_target.display()));
                            match self
                                .download_first_candidate(
                                    &upgrade_cands,
                                    &req.cookie,
                                    &audio_dest,
                                    conns.min(4),
                                    seg_on,
                                    &cancel,
                                )
                                .await
                            {
                                Ok(()) => {
                                    let mux_res = mux_atomic(
                                        ffmpeg,
                                        video_dest.clone(),
                                        audio_dest.clone(),
                                        clean_target.clone(),
                                        false,
                                        cancel.clone(),
                                    )
                                    .await;

                                    match mux_res {
                                        Ok(()) => {
                                            let _ = fs::remove_file(&video_dest);
                                            cleanup_temp_artifacts(&clean_target);
                                            let final_sz = fs::metadata(&clean_target)
                                                .map(|m| m.len())
                                                .unwrap_or(v_bytes);
                                            crate::applog::info(
                                                "download",
                                                format!(
                                                    "音质自动升级完成 {task_id}: 无损替换为高音质伴音 ({final_sz} 字节)"
                                                ),
                                            );
                                            return Ok(final_sz);
                                        }
                                        Err(_) if cancel.load(Ordering::Relaxed) => {
                                            let _ = fs::remove_file(&video_dest);
                                            cleanup_temp_artifacts(&clean_target);
                                            return Err("下载已取消".into());
                                        }
                                        Err(e) => {
                                            if cancel.load(Ordering::Relaxed) {
                                                let _ = fs::remove_file(&video_dest);
                                                cleanup_temp_artifacts(&clean_target);
                                                return Err("下载已取消".into());
                                            }
                                            crate::applog::warn(
                                                "download",
                                                format!("高音质轨重封装失败 {task_id}（已保留原视频轨）: {e}"),
                                            );
                                            replace_file_from_temp(&video_dest, &clean_target)
                                                .map_err(|ioe| format!("还原原视频失败: {ioe}"))?;
                                            cleanup_temp_artifacts(&clean_target);
                                            return Ok(v_bytes);
                                        }
                                    }
                                }
                                Err(TransportError::Cancelled) => {
                                    let _ = fs::remove_file(&video_dest);
                                    let _ = fs::remove_file(&audio_dest);
                                    cleanup_temp_artifacts(&clean_target);
                                    return Err("下载已取消".into());
                                }
                                Err(e) => {
                                    let _ = fs::remove_file(&audio_dest);
                                    if cancel.load(Ordering::Relaxed) {
                                        let _ = fs::remove_file(&video_dest);
                                        cleanup_temp_artifacts(&clean_target);
                                        return Err("下载已取消".into());
                                    }
                                    crate::applog::warn(
                                        "download",
                                        format!("高音质伴音拉取失败 {task_id}（已保留原视频轨）: {e}"),
                                    );
                                    replace_file_from_temp(&video_dest, &clean_target)
                                        .map_err(|ioe| format!("还原原视频失败: {ioe}"))?;
                                    cleanup_temp_artifacts(&clean_target);
                                    return Ok(v_bytes);
                                }
                            }
                        }

                        if req.convert_to_gif {
                            if cancel.load(Ordering::Relaxed) {
                                let _ = fs::remove_file(&clean_target);
                                if let Some(ref gp) = req.gif_path {
                                    let _ = fs::remove_file(gp);
                                }
                                cleanup_temp_artifacts(&clean_target);
                                return Err("下载已取消".into());
                            }
                            if let (Some(ffmpeg), Some(gif_p)) =
                                (find_ffmpeg(&self.base_dir), req.gif_path.clone())
                            {
                                let src = clean_target.clone();
                                let gif_out = gif_p.clone();
                                let cancel_c = cancel.clone();
                                let opts = Mp4ToGifOptions {
                                    width: Some(540),
                                    overwrite: true,
                                    ..Default::default()
                                };
                                let _ = tokio::task::spawn_blocking(move || {
                                    let _ = mp4_to_gif_advanced(
                                        &ffmpeg,
                                        &src,
                                        &gif_out,
                                        &opts,
                                        Some(&cancel_c),
                                        |_, _, _| {},
                                    );
                                })
                                .await;
                                if cancel.load(Ordering::Relaxed) {
                                    let _ = fs::remove_file(&clean_target);
                                    let _ = fs::remove_file(&gif_p);
                                    cleanup_temp_artifacts(&clean_target);
                                    return Err("下载已取消".into());
                                }
                            }
                        }
                        return Ok(v_bytes);
                    }
                    Err(TransportError::SignedUrlExpired) => {
                        if use_temp_video {
                            let _ = fs::remove_file(&video_dest);
                        }
                        return Err(TransportError::SignedUrlExpired.to_string());
                    }
                    Err(TransportError::Cancelled) => {
                        if use_temp_video {
                            let _ = fs::remove_file(&video_dest);
                        }
                        return Err("下载已取消".into());
                    }
                    Err(e) => {
                        if use_temp_video {
                            let _ = fs::remove_file(&video_dest);
                        }
                        crate::applog::warn(
                            "download",
                            format!(
                                "候选源失败 {task_id} ({})，尝试下一源: {e}",
                                crate::domain::host_of(v_url)
                            ),
                        );
                        last_err = e.to_string();
                    }
                }
            }
        }
        Err(last_err)
    }
}

async fn mux_atomic(
    ffmpeg: PathBuf,
    v_src: PathBuf,
    a_src: PathBuf,
    dst: PathBuf,
    remove_video: bool,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let mux_part = temp_mux_path(&dst);
    tokio::task::spawn_blocking(move || {
        struct MuxTempGuard {
            v_src: PathBuf,
            a_src: PathBuf,
            mux_part: PathBuf,
            remove_video: bool,
        }
        impl Drop for MuxTempGuard {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.a_src);
                let _ = fs::remove_file(&self.mux_part);
                if self.remove_video {
                    let _ = fs::remove_file(&self.v_src);
                }
            }
        }
        let guard = MuxTempGuard {
            v_src,
            a_src,
            mux_part,
            remove_video,
        };
        if cancel.load(Ordering::Relaxed) {
            return Err("下载已取消".to_string());
        }
        mux_video_audio(&ffmpeg, &guard.v_src, &guard.a_src, &guard.mux_part)?;
        if cancel.load(Ordering::Relaxed) {
            return Err("下载已取消".to_string());
        }
        replace_file_from_temp(&guard.mux_part, &dst)
            .map_err(|e| format!("提交合并结果失败: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| format!("合并线程异常: {e}"))?
}

fn replace_file_from_temp(src: &Path, dst: &Path) -> std::io::Result<()> {
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    fs::copy(src, dst)?;
    let _ = fs::remove_file(src);
    Ok(())
}

pub use crate::clipboard::copy_file_to_clipboard;
