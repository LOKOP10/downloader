//! 异步任务调度管理器（多并发队列 + 候选源降级 + DASH 合并 + 实时进度广播 + 剪贴板）。
use crate::http_pool::HttpPool;
use crate::media_tools::{mp4_to_gif_advanced, mux_video_audio_cancellable, Mp4ToGifOptions};
use crate::models::{DownloadTaskInfo, TaskStatus};
use crate::transport::{
    cleanup_temp_artifacts, download_to_file, prepare_target_path, temp_mux_path, TransportError,
    TEMP_PATH_SUFFIXES,
};
use futures_util::FutureExt;
use indexmap::IndexMap;
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc, Notify};

#[derive(Debug, Clone, Default)]
pub struct DownloadCandidate {
    pub video_urls: Vec<String>,
    pub audio_urls: Vec<String>,
    /// 可选高音质伴随源。优先通过 Rust 合流替换音轨，失败时保留原视频。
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

const DOWNLOAD_CANCELLED: &str = "下载已取消";

type ExternalFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'static>>;
type ExternalRun = dyn Fn(String, Arc<AtomicBool>) -> ExternalFuture + Send + Sync + 'static;

#[derive(Clone)]
enum TaskWork {
    Download(Arc<EnqueueRequest>),
    External(Arc<ExternalRun>),
}

enum RunOutput {
    Download(u64),
    External(String),
}

struct TaskEntry {
    info: DownloadTaskInfo,
    work: TaskWork,
    paths: HashSet<PathBuf>,
    active: Option<Arc<AtomicBool>>,
    removed: bool,
}

impl TaskEntry {
    fn cancel(&mut self) -> bool {
        if !matches!(
            self.info.status,
            TaskStatus::Waiting | TaskStatus::Downloading | TaskStatus::Merging
        ) {
            return false;
        }
        if let Some(token) = &self.active {
            token.store(true, Ordering::Relaxed);
        }
        self.info.status = TaskStatus::Cancelled;
        self.info.speed = 0.0;
        true
    }
}

struct Scheduler {
    // 按入队顺序追加，快照逆序读取，任务 ID 可直接定位。
    tasks: IndexMap<String, TaskEntry>,
    pending: VecDeque<String>,
    reserved_paths: HashSet<PathBuf>,
    running: usize,
    max_concurrent: usize,
    stopped: bool,
    completion_tx: Option<mpsc::UnboundedSender<DownloadTaskInfo>>,
}

impl Scheduler {
    fn task_index(&self, task_id: &str) -> Option<usize> {
        self.tasks.get_index_of(task_id)
    }

    fn remove_task_at(&mut self, index: usize) {
        let (_, task) = self.tasks.shift_remove_index(index).expect("移除的任务应存在");
        for path in task.paths {
            self.reserved_paths.remove(&path);
        }
    }

    fn is_idle(&self) -> bool {
        self.running == 0 && self.pending.is_empty()
    }
}

#[derive(Clone)]
pub struct DownloadManager {
    pool: HttpPool,
    scheduler: Arc<Mutex<Scheduler>>,
    idle: Arc<Notify>,
    segment_enabled: Arc<AtomicBool>,
    segment_connections: Arc<AtomicUsize>,
    tx: broadcast::Sender<DownloadTaskInfo>,
    next_id: Arc<AtomicU64>,
}

impl DownloadManager {
    pub fn new(
        pool: HttpPool,
        max_concurrent: usize,
        segment_enabled: bool,
        segment_connections: usize,
    ) -> Self {
        let (tx, _) = broadcast::channel(512);
        Self {
            pool,
            scheduler: Arc::new(Mutex::new(Scheduler {
                tasks: IndexMap::new(),
                pending: VecDeque::new(),
                reserved_paths: HashSet::new(),
                running: 0,
                max_concurrent: max_concurrent.clamp(1, 16),
                stopped: false,
                completion_tx: None,
            })),
            idle: Arc::new(Notify::new()),
            segment_enabled: Arc::new(AtomicBool::new(segment_enabled)),
            segment_connections: Arc::new(AtomicUsize::new(segment_connections.clamp(1, 32))),
            tx,
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DownloadTaskInfo> {
        self.tx.subscribe()
    }

    pub fn set_completion_sender(&self, tx: mpsc::UnboundedSender<DownloadTaskInfo>) {
        self.scheduler.lock().unwrap().completion_tx = Some(tx);
    }

    pub fn set_max_concurrent(&self, max_concurrent: usize) {
        self.scheduler.lock().unwrap().max_concurrent = max_concurrent.clamp(1, 16);
        self.start_queued();
    }

    pub fn update_settings(&self, segment_enabled: bool, connections: usize) {
        self.segment_enabled.store(segment_enabled, Ordering::Relaxed);
        self.segment_connections
            .store(connections.clamp(1, 32), Ordering::Relaxed);
    }

    pub fn all_tasks(&self) -> Vec<DownloadTaskInfo> {
        self.scheduler
            .lock()
            .unwrap()
            .tasks
            .values()
            .rev()
            .filter(|t| !t.removed)
            .map(|t| t.info.clone())
            .collect()
    }

    pub fn enqueue(&self, mut req: EnqueueRequest) -> DownloadTaskInfo {
        let primary_url = req
            .plans
            .first()
            .and_then(|p| p.video_urls.first())
            .cloned()
            .unwrap_or_default();
        let mut info = self.new_task_info(req.name.clone(), req.quality.clone(), primary_url);
        let info = {
            let mut state = self.scheduler.lock().unwrap();
            let paths = reserve_request_paths(&mut req, &state.reserved_paths);
            state.reserved_paths.extend(paths.iter().cloned());
            info.save_path = req.save_path.to_string_lossy().into_owned();
            info.cover_url = req.cover_url.clone();
            info.convert_to_gif = req.convert_to_gif;
            info.gif_path = req
                .gif_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            self.push_task(&mut state, info, TaskWork::Download(Arc::new(req)), paths)
        };
        crate::applog::info(
            "download",
            format!("入队 {} | {} | 保存到 {}", info.task_id, info.name, info.save_path),
        );
        self.start_queued();
        info
    }

    /// 外部下载的 future 返回后才会释放并发名额，进度回调应在这次运行内结束。
    pub fn enqueue_external<F, Fut>(
        &self,
        name: &str,
        quality: &str,
        url: &str,
        run: F,
    ) -> DownloadTaskInfo
    where
        F: Fn(String, Arc<AtomicBool>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String, String>> + Send + 'static,
    {
        let info = self.new_task_info(name.into(), quality.into(), url.into());
        let work = TaskWork::External(Arc::new(move |id, cancel| -> ExternalFuture {
            Box::pin(run(id, cancel))
        }));
        let info = self.push_task(
            &mut self.scheduler.lock().unwrap(),
            info,
            work,
            HashSet::new(),
        );
        self.start_queued();
        info
    }

    pub fn cancel(&self, task_id: &str) {
        let mut state = self.scheduler.lock().unwrap();
        if let Some(index) = state.task_index(task_id) {
            let task = &mut state.tasks[index];
            if !task.removed && task.cancel() {
                let _ = self.tx.send(task.info.clone());
                state.pending.retain(|id| id != task_id);
            }
        }
        if state.is_idle() {
            self.idle.notify_waiters();
        }
    }

    /// 停止调度并请求取消全部任务。已经运行的任务会收尾后退出。
    pub fn cancel_all(&self) {
        let mut state = self.scheduler.lock().unwrap();
        state.stopped = true;
        state.pending.clear();
        for task in state.tasks.values_mut().rev() {
            if !task.removed && task.cancel() {
                let _ = self.tx.send(task.info.clone());
            }
        }
        if state.is_idle() {
            self.idle.notify_waiters();
        }
    }

    /// 等待队列清空以及运行中的任务完成进程回收和文件清理。
    pub async fn wait_idle(&self) {
        loop {
            let notified = self.idle.notified();
            if self.scheduler.lock().unwrap().is_idle() {
                return;
            }
            notified.await;
        }
    }

    pub fn retry(&self, task_id: &str) -> bool {
        {
            let mut state = self.scheduler.lock().unwrap();
            let Some(index) = state.task_index(task_id) else {
                return false;
            };
            if state.stopped || state.tasks[index].removed {
                return false;
            }
            let task = &mut state.tasks[index];
            let should_queue = task.active.is_none() && task.info.status != TaskStatus::Waiting;
            if let Some(cancel) = &task.active {
                cancel.store(true, Ordering::Relaxed);
            }
            if matches!(task.work, TaskWork::External(_)) {
                task.info.save_path.clear();
            }
            task.info.status = TaskStatus::Waiting;
            task.info.error.clear();
            task.info.total = 0;
            task.info.downloaded = 0;
            task.info.speed = 0.0;
            let _ = self.tx.send(task.info.clone());
            if should_queue {
                state.pending.push_back(task_id.to_owned());
            }
        }
        crate::applog::info("download", format!("重试任务 {task_id}"));
        self.start_queued();
        true
    }

    pub fn remove_task(&self, task_id: &str) {
        {
            let mut state = self.scheduler.lock().unwrap();
            if let Some(index) = state.task_index(task_id) {
                state.pending.retain(|id| id != task_id);
                let task = &mut state.tasks[index];
                if task.active.is_some() {
                    task.cancel();
                    task.removed = true;
                } else {
                    state.remove_task_at(index);
                }
            }
            if state.is_idle() {
                self.idle.notify_waiters();
            }
        }
        crate::applog::info("download", format!("移除任务 {task_id}"));
    }

    /// 一次移除已完成和已取消的记录。运行中的取消项仍由 finish_run 释放路径。
    pub fn clear_finished(&self) {
        let mut removed = 0;
        {
            let mut state = self.scheduler.lock().unwrap();
            let Scheduler { tasks, reserved_paths, .. } = &mut *state;
            // pending 只包含等待项，取消时已从中移除。
            tasks.retain(|_, task| {
                if task.removed || !matches!(task.info.status, TaskStatus::Completed | TaskStatus::Cancelled) {
                    return true;
                }
                removed += 1;
                if task.active.is_some() {
                    task.removed = true;
                    return true;
                }
                for path in &task.paths {
                    reserved_paths.remove(path);
                }
                false
            });
        }
        if removed > 0 {
            crate::applog::info("download", format!("清理已结束任务 {removed} 条"));
        }
    }

    pub fn update_external_progress(&self, task_id: &str, downloaded: u64, total: u64) {
        self.mutate_running(Some(task_id), |t| {
            t.downloaded = downloaded;
            t.total = total.max(downloaded);
        });
    }

    fn new_task_info(&self, name: String, quality: String, url: String) -> DownloadTaskInfo {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        DownloadTaskInfo {
            task_id: format!("t_{seq:06}"),
            url,
            save_path: String::new(),
            name,
            quality,
            total: 0,
            downloaded: 0,
            speed: 0.0,
            status: TaskStatus::Waiting,
            error: String::new(),
            cover_url: String::new(),
            convert_to_gif: false,
            gif_path: String::new(),
        }
    }

    fn push_task(
        &self,
        state: &mut Scheduler,
        mut info: DownloadTaskInfo,
        work: TaskWork,
        paths: HashSet<PathBuf>,
    ) -> DownloadTaskInfo {
        if state.stopped {
            info.status = TaskStatus::Cancelled;
        } else {
            state.pending.push_back(info.task_id.clone());
        }
        state.tasks.insert(
            info.task_id.clone(),
            TaskEntry {
                info: info.clone(),
                work,
                paths,
                active: None,
                removed: false,
            },
        );
        let _ = self.tx.send(info.clone());
        info
    }

    fn mutate_running(&self, task_id: Option<&str>, update: impl FnOnce(&mut DownloadTaskInfo)) {
        let Some(task_id) = task_id else {
            return;
        };
        let mut state = self.scheduler.lock().unwrap();
        let Some(index) = state.task_index(task_id) else {
            return;
        };
        let task = &mut state.tasks[index];
        if task.active.as_ref().is_some_and(|c| !c.load(Ordering::Relaxed)) {
            update(&mut task.info);
            let _ = self.tx.send(task.info.clone());
        }
    }

    fn start_queued(&self) {
        let ready = {
            let mut state = self.scheduler.lock().unwrap();
            let mut ready = Vec::new();
            while !state.stopped && state.running < state.max_concurrent {
                let Some(task_id) = state.pending.pop_front() else {
                    break;
                };
                let index = state.task_index(&task_id).expect("等待任务应存在");
                let task = &mut state.tasks[index];
                let cancel = Arc::new(AtomicBool::new(false));
                task.active = Some(cancel.clone());
                task.info.status = TaskStatus::Downloading;
                let _ = self.tx.send(task.info.clone());
                ready.push((task_id, task.work.clone(), cancel));
                state.running += 1;
            }
            ready
        };
        for (task_id, work, cancel) in ready {
            let manager = self.clone();
            tokio::spawn(async move {
                let result = AssertUnwindSafe(async {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(DOWNLOAD_CANCELLED.into());
                    }
                    match work {
                        TaskWork::Download(req) => manager
                            .run_task(Some(&task_id), &req, cancel.clone(), None)
                            .await
                            .map(RunOutput::Download),
                        TaskWork::External(run) => run(task_id.clone(), cancel.clone())
                            .await
                            .map(RunOutput::External),
                    }
                })
                .catch_unwind()
                .await
                .unwrap_or_else(|_| Err("下载运行异常".into()));
                manager.finish_run(&task_id, result);
            });
        }
    }

    fn finish_run(&self, task_id: &str, result: Result<RunOutput, String>) {
        let updated = {
            let mut state = self.scheduler.lock().unwrap();
            let index = state.task_index(task_id).expect("运行任务应存在");
            let cancel = state.tasks[index].active.take().expect("任务应处于运行中");
            state.running -= 1;
            let task = &mut state.tasks[index];
            let updated = if task.removed {
                state.remove_task_at(index);
                None
            } else if task.info.status == TaskStatus::Waiting {
                // 重试仍在等待旧运行释放目标和临时文件。
                state.pending.push_back(task_id.to_owned());
                None
            } else if task.info.status == TaskStatus::Cancelled {
                None
            } else {
                let info = &mut task.info;
                info.speed = 0.0;
                if cancel.load(Ordering::Relaxed) {
                    info.status = TaskStatus::Cancelled;
                } else {
                    match result {
                        Ok(RunOutput::Download(bytes)) => {
                            info.status = TaskStatus::Completed;
                            info.downloaded = bytes.max(info.downloaded);
                            info.total = info.total.max(info.downloaded);
                        }
                        Ok(RunOutput::External(path)) => {
                            info.status = TaskStatus::Completed;
                            info.save_path = path;
                            info.total = info.total.max(1);
                            info.downloaded = info.total;
                        }
                        Err(err) if err == DOWNLOAD_CANCELLED => {
                            info.status = TaskStatus::Cancelled;
                        }
                        Err(err) => {
                            info.status = TaskStatus::Failed;
                            info.error = err;
                        }
                    }
                }
                let info = info.clone();
                let _ = self.tx.send(info.clone());
                if info.status == TaskStatus::Completed {
                    if let Some(tx) = &state.completion_tx {
                        let _ = tx.send(info.clone());
                    }
                }
                Some(info)
            };
            if state.is_idle() {
                self.idle.notify_waiters();
            }
            updated
        };
        if let Some(info) = updated {
            match info.status {
                TaskStatus::Completed => crate::applog::info(
                    "download",
                    format!("下载完成 {task_id} | {}", info.save_path),
                ),
                TaskStatus::Failed => crate::applog::error(
                    "download",
                    format!("下载失败 {task_id}: {}", info.error),
                ),
                TaskStatus::Cancelled => {
                    crate::applog::warn("download", format!("下载取消 {task_id}"));
                }
                _ => {}
            }
        }
        self.start_queued();
    }

    /// 执行单次显式目标下载（例如 CLI），沿用该路径的覆盖语义。
    pub async fn download_direct(
        &self,
        req: EnqueueRequest,
        cancel: Arc<AtomicBool>,
        on_progress: impl Fn(u64, u64, f64) + Send + Sync + 'static,
    ) -> Result<u64, String> {
        self.run_task(None, &req, cancel, Some(Arc::new(on_progress))).await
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
                Err(e) if matches!(e, TransportError::Cancelled) || e.stops_automatic_retries() => {
                    return Err(e);
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    async fn run_task(
        &self,
        task_id: Option<&str>,
        req: &EnqueueRequest,
        cancel: Arc<AtomicBool>,
        on_progress: Option<Arc<dyn Fn(u64, u64, f64) + Send + Sync>>,
    ) -> Result<u64, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err(DOWNLOAD_CANCELLED.into());
        }
        let log_id = task_id.unwrap_or(&req.name);
        let clean_target = prepare_target_path(&req.save_path).map_err(|e| e.to_string())?;
        let seg_on = self.segment_enabled.load(Ordering::Relaxed);
        let conns = self.segment_connections.load(Ordering::Relaxed);
        let mut last_err = String::from("没有可用下载地址");
        let mut exhausted_audio = HashSet::new();

        for plan in &req.plans {
            let has_audio = !plan.audio_urls.is_empty();
            let mut audio_cands = self.pool.health.sort_candidates(plan.audio_urls.clone());
            audio_cands.retain(|url| !exhausted_audio.contains(url));
            if has_audio && audio_cands.is_empty() {
                continue;
            }
            let video_cands = self.pool.health.sort_candidates(plan.video_urls.clone());
            let upgrade_cands = if has_audio || req.convert_to_gif {
                Vec::new()
            } else {
                self.pool.health.sort_candidates(plan.audio_upgrade_urls.clone())
            };
            let use_temp_video = has_audio || !upgrade_cands.is_empty();

            for v_url in &video_cands {
                if cancel.load(Ordering::Relaxed) {
                    return Err(DOWNLOAD_CANCELLED.into());
                }
                let video_dest = if use_temp_video {
                    append_suffix(&clean_target, ".vpart")
                } else {
                    clean_target.clone()
                };

                let mgr_cb = self.clone();
                let tid_cb = task_id.map(str::to_owned);
                let progress = on_progress.clone();
                let res = download_to_file(
                    &self.pool,
                    v_url,
                    &req.cookie,
                    &video_dest,
                    conns,
                    seg_on,
                    cancel.clone(),
                    move |got, total, bps| {
                        if let Some(progress) = &progress {
                            progress(got, total, bps);
                        }
                        mgr_cb.mutate_running(tid_cb.as_deref(), |t| {
                            t.downloaded = got;
                            if total > 0 {
                                t.total = total;
                            }
                            t.speed = bps;
                        });
                    },
                )
                .await;

                let v_bytes = match res {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        if use_temp_video {
                            let _ = fs::remove_file(&video_dest);
                        }
                        if matches!(e, TransportError::SignedUrlExpired | TransportError::Cancelled)
                            || e.stops_automatic_retries()
                        {
                            return Err(e.to_string());
                        }
                        crate::applog::warn(
                            "download",
                            format!(
                                "候选源失败 {log_id} ({})，尝试下一源: {e}",
                                crate::domain::host_of(v_url)
                            ),
                        );
                        last_err = e.to_string();
                        continue;
                    }
                };

                if has_audio {
                    let audio_dest = append_suffix(&clean_target, ".apart");
                    if let Err(e) = self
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
                        let _ = fs::remove_file(&video_dest);
                        let _ = fs::remove_file(&audio_dest);
                        if matches!(e, TransportError::Cancelled) || e.stops_automatic_retries() {
                            return Err(e.to_string());
                        }
                        last_err = format!("伴随音频轨下载失败: {e}");
                        exhausted_audio.extend(audio_cands.iter().cloned());
                        break;
                    }
                    self.mark_merging(task_id);
                    let merged = mux_atomic(
                        video_dest,
                        audio_dest,
                        clean_target.clone(),
                        true,
                        cancel.clone(),
                    )
                    .await;
                    cleanup_temp_artifacts(&clean_target);
                    merged?;
                    if cancel.load(Ordering::Relaxed) {
                        let _ = fs::remove_file(&clean_target);
                        cleanup_temp_artifacts(&clean_target);
                        return Err(DOWNLOAD_CANCELLED.into());
                    }
                    self.finish_live_gif(task_id, req, &clean_target, cancel.clone()).await?;
                    return Ok(fs::metadata(&clean_target).map_or(v_bytes, |m| m.len()));
                }

                if !upgrade_cands.is_empty() {
                    self.mark_merging(task_id);
                    let audio_dest = append_suffix(&clean_target, ".apart");
                    let upgrade = match self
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
                            mux_atomic(
                                video_dest.clone(),
                                audio_dest,
                                clean_target.clone(),
                                false,
                                cancel.clone(),
                            )
                            .await
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&audio_dest);
                            Err(e.to_string())
                        }
                    };
                    if cancel.load(Ordering::Relaxed) {
                        let _ = fs::remove_file(&video_dest);
                        if upgrade.is_ok() {
                            let _ = fs::remove_file(&clean_target);
                        }
                        cleanup_temp_artifacts(&clean_target);
                        return Err(DOWNLOAD_CANCELLED.into());
                    }
                    let final_bytes = match upgrade {
                        Ok(()) => {
                            let _ = fs::remove_file(&video_dest);
                            let final_bytes = fs::metadata(&clean_target).map_or(v_bytes, |m| m.len());
                            crate::applog::info(
                                "download",
                                format!("音质自动升级完成 {log_id}: 无损替换为高音质伴音 ({final_bytes} 字节)"),
                            );
                            final_bytes
                        }
                        Err(e) => {
                            crate::applog::warn(
                                "download",
                                format!("高音质伴音升级失败 {log_id}（保留原视频轨）: {e}"),
                            );
                            fs::rename(&video_dest, &clean_target)
                                .map_err(|e| format!("还原原视频失败: {e}"))?;
                            v_bytes
                        }
                    };
                    cleanup_temp_artifacts(&clean_target);
                    return Ok(final_bytes);
                }

                self.finish_live_gif(task_id, req, &clean_target, cancel.clone()).await?;
                return Ok(v_bytes);
            }
        }
        Err(last_err)
    }

    fn mark_merging(&self, task_id: Option<&str>) {
        self.mutate_running(task_id, |t| {
            t.status = TaskStatus::Merging;
            t.speed = 0.0;
        });
    }

    async fn finish_live_gif(
        &self,
        task_id: Option<&str>,
        req: &EnqueueRequest,
        source: &Path,
        cancel: Arc<AtomicBool>,
    ) -> Result<(), String> {
        if !req.convert_to_gif {
            return Ok(());
        }
        self.mark_merging(task_id);
        let result = async {
            if cancel.load(Ordering::Relaxed) {
                return Err(DOWNLOAD_CANCELLED.into());
            }
            let output = req.gif_path.clone().ok_or("缺少 GIF 输出路径")?;
            let source = source.to_owned();
            let convert_cancel = cancel.clone();
            tokio::task::spawn_blocking(move || {
                let opts = Mp4ToGifOptions {
                    width: Some(540),
                    ..Default::default()
                };
                mp4_to_gif_advanced(&source, &output, &opts, Some(&convert_cancel), |_, _, _| {})
                    .map(|_| ())
            })
            .await
            .map_err(|e| format!("GIF 转换线程异常: {e}"))?
        }
        .await;
        if cancel.load(Ordering::Relaxed) {
            let _ = fs::remove_file(source);
            if result.is_ok() {
                if let Some(output) = &req.gif_path {
                    let _ = fs::remove_file(output);
                }
            }
            cleanup_temp_artifacts(source);
            return Err(DOWNLOAD_CANCELLED.into());
        }
        result.map_err(|e| format!("Live GIF 转换失败：{e}"))
    }
}

async fn mux_atomic(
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
            return Err(DOWNLOAD_CANCELLED.into());
        }
        let merged = mux_video_audio_cancellable(
            &guard.v_src,
            &guard.a_src,
            &guard.mux_part,
            Some(&cancel),
        );
        if cancel.load(Ordering::Relaxed) {
            return Err(DOWNLOAD_CANCELLED.into());
        }
        merged?;
        fs::rename(&guard.mux_part, &dst).map_err(|e| format!("提交合并结果失败: {e}"))?;
        if cancel.load(Ordering::Relaxed) {
            let _ = fs::remove_file(&dst);
            return Err(DOWNLOAD_CANCELLED.into());
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("合并线程异常: {e}"))?
}

fn reserve_request_paths(req: &mut EnqueueRequest, reserved: &HashSet<PathBuf>) -> HashSet<PathBuf> {
    let save = std::path::absolute(&req.save_path).unwrap_or_else(|_| req.save_path.clone());
    if save.file_name().is_none() {
        return HashSet::new();
    }
    let gif = req
        .gif_path
        .as_ref()
        .filter(|p| req.convert_to_gif && p.file_name().is_some())
        .map(|path| std::path::absolute(path).unwrap_or_else(|_| path.clone()));
    for suffix in 0usize.. {
        let save_path = numbered_path(&save, suffix);
        let gif_path = gif.as_ref().map(|p| numbered_path(p, suffix));
        if save_path.symlink_metadata().is_ok()
            || gif_path.as_deref().is_some_and(|p| p.symlink_metadata().is_ok())
        {
            continue;
        }

        let key = path_key(&save_path);
        let mux_key = temp_mux_path(&key);
        let mut paths: HashSet<_> = TEMP_PATH_SUFFIXES
            .iter()
            .map(|suffix| append_suffix(&key, suffix))
            .collect();
        paths.insert(append_suffix(&mux_key, ".part"));
        paths.insert(mux_key);
        if let Some(gif_path) = &gif_path {
            paths.insert(path_key(gif_path));
        }
        if reserved.is_disjoint(&paths) {
            req.save_path = save_path;
            if let Some(gif_path) = gif_path {
                req.gif_path = Some(gif_path);
            }
            return paths;
        }
    }
    unreachable!()
}

fn numbered_path(path: &Path, suffix: usize) -> PathBuf {
    let Some(stem) = path.file_stem().filter(|_| suffix > 0) else {
        return path.to_owned();
    };
    let mut name = stem.to_owned();
    name.push(format!("_{suffix}"));
    if let Some(ext) = path.extension() {
        name.push(".");
        name.push(ext);
    }
    path.with_file_name(name)
}

fn path_key(path: &Path) -> PathBuf {
    // 即使末级目录尚未创建，也识别父路径经过符号链接或目录联接的别名。
    let resolved = path
        .ancestors()
        .skip(1)
        .find_map(|parent| {
            let relative = path.strip_prefix(parent).ok()?;
            fs::canonicalize(parent).ok().map(|p| p.join(relative))
        })
        .unwrap_or_else(|| path.to_owned());
    #[cfg(windows)]
    let resolved = PathBuf::from(resolved.to_string_lossy().to_lowercase());
    resolved
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_owned();
    value.push(suffix);
    PathBuf::from(value)
}

pub use crate::clipboard::copy_file_to_clipboard;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::{ProxyManager, ProxyMode};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    fn manager(max_concurrent: usize) -> DownloadManager {
        DownloadManager::new(
            HttpPool::new(ProxyManager::new(ProxyMode::Off, "")),
            max_concurrent,
            false,
            1,
        )
    }

    fn task(manager: &DownloadManager, id: &str) -> DownloadTaskInfo {
        manager.all_tasks().into_iter().find(|t| t.task_id == id).unwrap()
    }

    async fn receive<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> T {
        timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap()
    }

    fn request(save_path: PathBuf) -> EnqueueRequest {
        EnqueueRequest {
            name: "测试下载".into(),
            quality: String::new(),
            save_path,
            cookie: String::new(),
            cover_url: String::new(),
            convert_to_gif: false,
            gif_path: None,
            plans: Vec::new(),
        }
    }

    #[tokio::test]
    async fn clear_finished_preserves_queue_order_and_active_reservations() {
        let manager = manager(1);
        let failed = manager.enqueue_external("失败", "", "", |_, _| async { Err("test".into()) });
        let done = manager.enqueue_external("完成", "", "", |_, _| async { Ok("done".into()) });
        manager.wait_idle().await;
        assert_eq!(task(&manager, &done.task_id).status, TaskStatus::Completed);

        // 当前线程尚未让出执行权，第一项占用运行名额，其余仍在等待。
        let dir = std::env::temp_dir().join(format!("_tmp_vdl_clear_{}", std::process::id()));
        let active = manager.enqueue(request(dir.join("active.mp4")));
        let cancelled = manager.enqueue(request(dir.join("cancelled.mp4")));
        let waiting = manager.enqueue(request(dir.join("waiting.mp4")));
        manager.cancel(&active.task_id);
        manager.cancel(&cancelled.task_id);
        manager.clear_finished();
        manager.clear_finished();
        let visible = manager.all_tasks();
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[0].task_id, waiting.task_id);
        assert_eq!(visible[0].status, TaskStatus::Waiting);
        assert_eq!(visible[1].task_id, failed.task_id);
        assert_eq!(visible[1].status, TaskStatus::Failed);
        assert!(!manager.retry(&active.task_id));

        let blocked = manager.enqueue(request(dir.join("active.mp4")));
        let freed = manager.enqueue(request(dir.join("cancelled.mp4")));
        assert_ne!(blocked.save_path, active.save_path);
        assert_eq!(freed.save_path, cancelled.save_path);
        manager.cancel_all();
        manager.clear_finished();
        timeout(Duration::from_secs(5), manager.wait_idle()).await.unwrap();
        let state = manager.scheduler.lock().unwrap();
        assert!(state.reserved_paths.is_empty());
        assert_eq!(state.tasks.len(), 1);
    }

    #[tokio::test]
    async fn retry_waits_for_cancelled_run_and_ignores_its_progress_and_success() {
        let manager = manager(2);
        let (complete_tx, mut completed) = mpsc::unbounded_channel();
        manager.set_completion_sender(complete_tx);
        let (started_tx, mut started) = mpsc::unbounded_channel();
        let release_old = Arc::new(Notify::new());
        let release = release_old.clone();
        let run_count = AtomicUsize::new(0);
        let mut progress = manager.subscribe();
        let info = manager.enqueue_external("外部下载", "", "", move |_, cancel| {
            let attempt = run_count.fetch_add(1, Ordering::Relaxed);
            let started = started_tx.clone();
            let release = release.clone();
            async move {
                started.send((attempt, cancel)).unwrap();
                if attempt == 0 {
                    release.notified().await;
                    Ok("旧产物".into())
                } else {
                    Ok("新产物".into())
                }
            }
        });
        let (attempt, token) = receive(&mut started).await;
        assert_eq!(attempt, 0);
        for downloaded in 0..520 {
            manager.update_external_progress(&info.task_id, downloaded, 520);
        }
        assert!(matches!(progress.try_recv(), Err(broadcast::error::TryRecvError::Lagged(_))));
        manager.cancel(&info.task_id);
        assert!(manager.retry(&info.task_id));
        manager.update_external_progress(&info.task_id, 9, 9);
        let waiting = task(&manager, &info.task_id);
        assert_eq!(waiting.status, TaskStatus::Waiting);
        assert_eq!((waiting.downloaded, waiting.total), (0, 0));
        assert!(token.load(Ordering::Relaxed));
        assert_eq!(manager.scheduler.lock().unwrap().running, 1);
        assert!(started.try_recv().is_err());
        assert!(completed.try_recv().is_err());

        release_old.notify_one();
        assert_eq!(receive(&mut started).await.0, 1);
        let finished = receive(&mut completed).await;
        assert_eq!(finished.task_id, info.task_id);
        assert_eq!(finished.save_path, "新产物");
        assert_eq!(finished.status, TaskStatus::Completed);
        assert_eq!(finished.downloaded, 1);
        assert!(completed.try_recv().is_err());
    }

    #[tokio::test]
    async fn runtime_limit_and_shutdown_hold_slots_until_runs_exit() {
        let manager = manager(1);
        let (done_tx, mut completed) = mpsc::unbounded_channel();
        manager.set_completion_sender(done_tx);
        let (started_tx, mut started) = mpsc::unbounded_channel();
        let gate_a = Arc::new(Notify::new());
        let gate_b = Arc::new(Notify::new());
        let enqueue = |name: &str, gate: Arc<Notify>| {
            let started = started_tx.clone();
            manager.enqueue_external(name, "", "", move |id, cancel| {
                let gate = gate.clone();
                let started = started.clone();
                async move {
                    started.send((id.clone(), cancel)).unwrap();
                    gate.notified().await;
                    Ok(id)
                }
            })
        };
        let a = enqueue("甲", gate_a.clone());
        let b = enqueue("乙", gate_b.clone());
        assert_eq!(receive(&mut started).await.0, a.task_id);
        assert_eq!(task(&manager, &b.task_id).status, TaskStatus::Waiting);

        manager.set_max_concurrent(2);
        let (started_b, cancel_b) = receive(&mut started).await;
        assert_eq!(started_b, b.task_id);
        manager.set_max_concurrent(1);
        let queued = manager.enqueue(request(std::env::temp_dir().join("_tmp_vdl_queued.mp4")));
        gate_a.notify_one();
        assert_eq!(receive(&mut completed).await.task_id, a.task_id);
        assert_eq!(task(&manager, &queued.task_id).status, TaskStatus::Waiting);
        manager.remove_task(&b.task_id);
        assert!(cancel_b.load(Ordering::Relaxed));
        assert_eq!(task(&manager, &queued.task_id).status, TaskStatus::Waiting);

        manager.cancel_all();
        assert_eq!(task(&manager, &queued.task_id).status, TaskStatus::Cancelled);
        assert!(!manager.retry(&queued.task_id));
        assert!(timeout(Duration::from_millis(20), manager.wait_idle()).await.is_err());
        gate_b.notify_one();
        timeout(Duration::from_secs(5), manager.wait_idle()).await.unwrap();
        assert!(completed.try_recv().is_err());
        assert!(manager.all_tasks().iter().all(|t| t.task_id != b.task_id));
    }

    #[tokio::test]
    async fn enqueues_distinct_target_pairs_and_reserves_temporary_names() {
        let manager = manager(1);
        let dir = std::env::temp_dir().join(format!("_tmp_vdl_reserve_{}", std::process::id()));
        let mut first = request(dir.join("clip.mp4"));
        first.convert_to_gif = true;
        first.gif_path = Some(dir.join("clip.gif"));
        let mut duplicate = first.clone();
        if cfg!(windows) {
            duplicate.save_path = dir.join("CLIP.mp4");
            duplicate.gif_path = Some(dir.join("CLIP.gif"));
        }
        let a = manager.enqueue(first);
        let b = manager.enqueue(duplicate);
        let overlaps_temp = manager.enqueue(request(dir.join("clip.mp4.vpart")));
        assert_eq!(Path::new(&a.save_path).file_name().unwrap(), "clip.mp4");
        assert_eq!(Path::new(&b.save_path).file_name().unwrap().to_string_lossy().to_ascii_lowercase(), "clip_1.mp4");
        assert_eq!(Path::new(&b.gif_path).file_name().unwrap().to_string_lossy().to_ascii_lowercase(), "clip_1.gif");
        assert_eq!(Path::new(&overlaps_temp.save_path).file_name().unwrap(), "clip.mp4_1.vpart");
        manager.cancel_all();
        timeout(Duration::from_secs(5), manager.wait_idle()).await.unwrap();
    }

    #[tokio::test]
    async fn missing_live_gif_output_fails_after_download_without_a_completion_event() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}/live.mp4", listener.local_addr().unwrap());
        let origin = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut input = BufReader::new(&mut socket);
            let mut line = Vec::new();
            loop {
                line.clear();
                if input.read_until(b'\n', &mut line).await.unwrap() == 0 || line == b"\r\n" {
                    break;
                }
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 8\r\nConnection: close\r\n\r\nlive-mp4").await.unwrap();
        });
        let dir = std::env::temp_dir().join(format!("_tmp_vdl_live_{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        let mut req = request(dir.join("live.mp4"));
        req.convert_to_gif = true;
        req.plans.push(DownloadCandidate {
            video_urls: vec![url],
            ..Default::default()
        });
        let manager = manager(1);
        let (done_tx, mut completed) = mpsc::unbounded_channel();
        manager.set_completion_sender(done_tx);
        let info = manager.enqueue(req);
        timeout(Duration::from_secs(5), manager.wait_idle()).await.unwrap();
        timeout(Duration::from_secs(5), origin).await.unwrap().unwrap();
        let failure = task(&manager, &info.task_id);
        assert_eq!(failure.status, TaskStatus::Failed);
        assert!(failure.error.contains("缺少 GIF 输出路径"), "{}", failure.error);
        assert_eq!(fs::read(&info.save_path).unwrap(), b"live-mp4");
        assert!(completed.try_recv().is_err());
    }
}
