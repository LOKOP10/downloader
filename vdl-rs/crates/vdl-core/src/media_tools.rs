//! 本地媒体处理工具（基于内置/同级 ffmpeg.exe：WebP 转换、MP4→GIF、帧导出、封面抽取）。
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// 定位 `ffmpeg.exe`：程序目录/tools -> 祖先级 tools / vdl-rs/tools / sidecar/tools -> PATH。
pub fn find_ffmpeg(base_dir: &Path) -> Option<PathBuf> {
    let mut candidates = vec![
        base_dir.join("tools").join("ffmpeg.exe"),
        base_dir.join("ffmpeg.exe"),
    ];
    for root in base_dir.ancestors().take(6) {
        candidates.push(root.join("tools").join("ffmpeg.exe"));
        candidates.push(root.join("vdl-rs").join("tools").join("ffmpeg.exe"));
        candidates.push(root.join("sidecar").join("tools").join("ffmpeg.exe"));
    }
    if let Ok(exe) = std::env::current_exe() {
        for root in exe.ancestors().take(6) {
            candidates.push(root.join("tools").join("ffmpeg.exe"));
            candidates.push(root.join("vdl-rs").join("tools").join("ffmpeg.exe"));
            candidates.push(root.join("sidecar").join("tools").join("ffmpeg.exe"));
        }
    }
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    // 查系统 PATH
    if let Ok(output) = new_hidden_cmd("where").arg("ffmpeg").output() {
        if output.status.success() {
            let line = String::from_utf8_lossy(&output.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !line.is_empty() && Path::new(&line).is_file() {
                return Some(PathBuf::from(line));
            }
        }
    }
    None
}

pub fn find_ffprobe(base_dir: &Path) -> Option<PathBuf> {
    find_ffmpeg(base_dir).and_then(|ff| {
        let probe = ff.with_file_name("ffprobe.exe");
        if probe.is_file() {
            Some(probe)
        } else {
            None
        }
    })
}

fn new_hidden_cmd(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

fn check_ffmpeg_cancel(cancel: Option<&AtomicBool>) -> Result<(), String> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("已取消".into());
    }
    Ok(())
}

fn start_ffmpeg(
    ffmpeg: &Path,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    stderr: Stdio,
    cancel: Option<&AtomicBool>,
) -> Result<Child, String> {
    check_ffmpeg_cancel(cancel)?;
    new_hidden_cmd(ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .map_err(|e| format!("无法启动 ffmpeg: {e}"))
}

fn stop_ffmpeg(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn wait_ffmpeg(
    child: &mut Child,
    cancel: Option<&AtomicBool>,
    mut on_tick: Option<&mut dyn FnMut()>,
) -> Result<ExitStatus, String> {
    let outcome = if cancel.is_none() && on_tick.is_none() {
        child.wait().map_err(|e| format!("等待 ffmpeg 状态失败: {e}"))
    } else {
        let mut last_tick: Option<Instant> = None;
        loop {
            if let Err(err) = check_ffmpeg_cancel(cancel) {
                break Err(err);
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Err(e) => break Err(format!("等待 ffmpeg 状态失败: {e}")),
                Ok(None) => {}
            }
            if let Some(tick) = &mut on_tick {
                if last_tick.is_none_or(|t| t.elapsed() >= Duration::from_millis(180)) {
                    last_tick = Some(Instant::now());
                    tick();
                }
            }
            std::thread::sleep(Duration::from_millis(60));
        }
    };
    if outcome.is_err() {
        stop_ffmpeg(child);
    }
    outcome
}

fn ffmpeg_log_tail(log: &str) -> String {
    let mut lines = log.lines().rev().take(6).collect::<Vec<_>>();
    lines.reverse();
    lines.join("\n")
}

pub fn run_ffmpeg(ffmpeg: &Path, args: &[&str]) -> Result<(), String> {
    run_ffmpeg_cancellable(ffmpeg, args, None)
}

fn run_ffmpeg_cancellable(
    ffmpeg: &Path,
    args: &[&str],
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    let mut child = start_ffmpeg(ffmpeg, args, Stdio::piped(), cancel)?;
    let mut stderr = child.stderr.take().expect("ffmpeg 的标准错误已重定向");
    let reader = match std::thread::Builder::new().spawn(move || {
        let mut log = Vec::new();
        let _ = stderr.read_to_end(&mut log);
        log
    }) {
        Ok(reader) => reader,
        Err(err) => {
            stop_ffmpeg(&mut child);
            return Err(format!("无法读取 ffmpeg 日志: {err}"));
        }
    };
    let status = wait_ffmpeg(&mut child, cancel, None);
    let log = reader.join().unwrap_or_default();
    if !status?.success() {
        let tail = ffmpeg_log_tail(&String::from_utf8_lossy(&log));
        return Err(format!("ffmpeg 执行失败: {tail}"));
    }
    Ok(())
}

/// DASH / 双源音视频无损合并：明确映射 `0:v:0` + `1:a:0` 并执行 `-c copy -movflags +faststart`。
pub fn mux_video_audio(ffmpeg: &Path, video: &Path, audio: &Path, output: &Path) -> Result<(), String> {
    mux_video_audio_cancellable(ffmpeg, video, audio, output, None)
}

pub(crate) fn mux_video_audio_cancellable(
    ffmpeg: &Path,
    video: &Path,
    audio: &Path,
    output: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    let v = video.to_string_lossy();
    let a = audio.to_string_lossy();
    let o = output.to_string_lossy();
    run_ffmpeg_cancellable(
        ffmpeg,
        &[
            "-y",
            "-i",
            &v,
            "-i",
            &a,
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
            &o,
        ],
        cancel,
    )
}

/// MP4/动图 转 WebP 或 MP4（支持批量、极速）。
pub fn convert_media_ffmpeg(ffmpeg: &Path, input: &Path, output: &Path, target_fmt: &str) -> Result<(), String> {
    let inp = input.to_string_lossy();
    let out = output.to_string_lossy();
    match target_fmt.to_ascii_lowercase().as_str() {
        "mp4" => run_ffmpeg(
            ffmpeg,
            &["-y", "-i", &inp, "-movflags", "+faststart", "-pix_fmt", "yuv420p", &out],
        ),
        "gif" => mp4_to_gif(ffmpeg, input, output, 0.0, 0.0, 15, 540),
        "png" | "jpg" | "jpeg" => run_ffmpeg(ffmpeg, &["-y", "-i", &inp, &out]),
        _ => Err(format!("不支持的转换格式: {target_fmt}")),
    }
}

/// 高质量调色板两步法 MP4 → GIF（向后兼容旧签名，内部委托给 `mp4_to_gif_advanced`）。
pub fn mp4_to_gif(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    start_sec: f64,
    duration_sec: f64,
    fps: u32,
    width: u32,
) -> Result<(), String> {
    let opts = Mp4ToGifOptions {
        start_sec: start_sec.max(0.0),
        duration_sec: if duration_sec > 0.0 { Some(duration_sec) } else { None },
        fps: fps.clamp(1, 30),
        width: Some(width.clamp(16, 1920)),
        colors: 256,
        dither: "bayer".into(),
        loop_count: 0,
        overwrite: true,
    };
    mp4_to_gif_advanced(ffmpeg, input, output, &opts, None, |_, _, _| {}).map(|_| ())
}

pub const GIF_MIN_FPS: u32 = 1;
pub const GIF_MAX_FPS: u32 = 30;
pub const GIF_MIN_WIDTH: u32 = 16;
pub const GIF_MAX_WIDTH: u32 = 1920;
pub const GIF_MIN_COLORS: u32 = 2;
pub const GIF_MAX_COLORS: u32 = 256;
pub const GIF_MAX_START_S: f64 = 3600.0;
pub const GIF_MAX_DURATION_S: f64 = 300.0;
pub const GIF_MAX_FRAMES: usize = 1500;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Mp4ToGifOptions {
    pub start_sec: f64,
    pub duration_sec: Option<f64>,
    pub fps: u32,
    pub width: Option<u32>,
    pub colors: u32,
    pub dither: String,
    pub loop_count: i32,
    pub overwrite: bool,
}

impl Default for Mp4ToGifOptions {
    fn default() -> Self {
        Self {
            start_sec: 0.0,
            duration_sec: None,
            fps: 15,
            width: Some(480),
            colors: 256,
            dither: "bayer".into(),
            loop_count: 0,
            overwrite: false,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, Default)]
pub struct GifResult {
    pub output: String,
    pub frames: usize,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RawFramesOptions {
    pub start_sec: f64,
    pub end_sec: f64,
    pub format: String,
    pub compression_level: u8,
}

impl Default for RawFramesOptions {
    fn default() -> Self {
        Self {
            start_sec: 0.0,
            end_sec: 5.0,
            format: "png".into(),
            compression_level: 1,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, Default)]
pub struct RawFramesResult {
    pub frames: usize,
    pub expected: usize,
    pub out_dir: String,
    pub files: Vec<String>,
    pub elapsed_secs: f64,
    pub fps: f64,
}

/// 解析 `83.5` / `01:23.5` / `00:01:23.500` 为秒（对齐 Python `frame_export.parse_time`）。
pub fn parse_time_sec(text: &str) -> Result<f64, String> {
    let raw = text.trim();
    if raw.is_empty() {
        return Err("时间不能为空".into());
    }
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() > 3 {
        return Err(format!("看不懂的时间：{raw}（示例 00:01:23.500 或 83.5）"));
    }
    let mut total = 0.0;
    for part in parts {
        let v: f64 = part
            .trim()
            .parse()
            .map_err(|_| format!("看不懂的时间：{raw}（示例 00:01:23.500 或 83.5）"))?;
        if !v.is_finite() || v < 0.0 {
            return Err("时间不能为负数或无效数值".into());
        }
        total = total * 60.0 + v;
    }
    Ok(total)
}

/// 毫秒 → `HH:MM:SS.mmm`（对齐 Python `format_time`）。
pub fn format_time_ms(ms: u64) -> String {
    let rem_ms = ms % 1000;
    let total_s = ms / 1000;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        total_s / 3600,
        (total_s % 3600) / 60,
        total_s % 60,
        rem_ms
    )
}

fn same_canonical_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()),
    }
}

fn parse_ffmpeg_progress_time_ms(progress_path: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(progress_path).ok()?;
    let mut sec: Option<f64> = None;
    let mut us: Option<u64> = None;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            if k == "out_time" {
                if let Ok(s) = parse_time_sec(v.trim()) {
                    sec = Some(s);
                }
            } else if k == "out_time_us" {
                if let Ok(u) = v.trim().parse::<u64>() {
                    us = Some(u);
                }
            }
        }
    }
    sec.map(|s| (s * 1000.0).round() as u64)
        .or_else(|| us.map(|u| u / 1000))
}

fn parse_ffmpeg_progress_frame(progress_path: &Path) -> usize {
    let Ok(text) = std::fs::read_to_string(progress_path) else {
        return 0;
    };
    let mut frame = 0usize;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("frame=") {
            if let Ok(v) = rest.trim().parse::<usize>() {
                frame = v;
            }
        }
    }
    frame
}

fn run_ffmpeg_with_progress(
    ffmpeg: &Path,
    args: &[String],
    progress_path: &Path,
    log_path: &Path,
    cancel: Option<&AtomicBool>,
    mut on_tick: impl FnMut(&Path),
) -> Result<(), String> {
    check_ffmpeg_cancel(cancel)?;
    let log_file = std::fs::File::create(log_path).map_err(|e| format!("无法创建日志: {e}"))?;
    let mut child = start_ffmpeg(ffmpeg, args, Stdio::from(log_file), cancel)?;
    let status = wait_ffmpeg(&mut child, cancel, Some(&mut || on_tick(progress_path)))?;
    if !status.success() {
        let log = std::fs::read_to_string(log_path).unwrap_or_default();
        let tail = ffmpeg_log_tail(&log);
        return Err(format!("FFmpeg 执行失败（{}）：{tail}", status.code().unwrap_or(-1)));
    }
    Ok(())
}

/// 进阶 MP4 → GIF：对齐 Python `mp4_to_gif.py`（palettegen+paletteuse、抖动、色彩数、循环、覆盖保护、取消与进度）。
pub fn mp4_to_gif_advanced(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    opts: &Mp4ToGifOptions,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    mut on_progress: impl FnMut(u64, u64, &str),
) -> Result<GifResult, String> {
    check_ffmpeg_cancel(cancel)?;
    if !input.is_file() {
        return Err(format!("找不到输入文件：{}", input.display()));
    }
    let ext_in = input
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext_in != "mp4" {
        return Err("输入文件必须是 .mp4".into());
    }
    if output
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        != "gif"
    {
        return Err("输出文件扩展名必须为 .gif".into());
    }
    if same_canonical_path(input, output) {
        return Err("输入和输出不能是同一个文件".into());
    }
    if output.exists() && !opts.overwrite {
        return Err(format!("输出已存在：{}", output.display()));
    }
    if !(GIF_MIN_FPS..=GIF_MAX_FPS).contains(&opts.fps) {
        return Err(format!("帧率必须为 {GIF_MIN_FPS} 到 {GIF_MAX_FPS} 之间"));
    }
    if let Some(w) = opts.width {
        if !(GIF_MIN_WIDTH..=GIF_MAX_WIDTH).contains(&w) {
            return Err(format!("宽度必须为 {GIF_MIN_WIDTH} 到 {GIF_MAX_WIDTH} 像素"));
        }
    }
    if !(0.0..=GIF_MAX_START_S).contains(&opts.start_sec) {
        return Err(format!("起始时间必须在 0 到 {GIF_MAX_START_S:.0} 秒之间"));
    }
    if let Some(d) = opts.duration_sec {
        if d <= 0.0 || d > GIF_MAX_DURATION_S {
            return Err(format!("时长必须大于 0 且不超过 {GIF_MAX_DURATION_S:.0} 秒"));
        }
    }
    if !(GIF_MIN_COLORS..=GIF_MAX_COLORS).contains(&opts.colors) {
        return Err(format!("颜色数必须为 {GIF_MIN_COLORS} 到 {GIF_MAX_COLORS} 之间"));
    }
    let dither = opts.dither.trim().to_ascii_lowercase();
    if !matches!(dither.as_str(), "bayer" | "none" | "floyd_steinberg") {
        return Err("抖动方式仅支持 bayer / none / floyd_steinberg".into());
    }
    if !(-1..=1000).contains(&opts.loop_count) {
        return Err("循环次数必须为 -1 到 1000 之间".into());
    }

    on_progress(0, 0, "正在读取视频信息 …");
    let meta = ffmpeg
        .with_file_name("ffprobe.exe")
        .is_file()
        .then(|| ffmpeg.with_file_name("ffprobe.exe"))
        .and_then(|p| probe_video(&p, input).ok())
        .unwrap_or_default();

    let total_dur_s = if meta.duration_ms > 0 {
        Some(meta.duration_ms as f64 / 1000.0)
    } else {
        None
    };
    if let Some(tot) = total_dur_s {
        if opts.start_sec >= tot && opts.start_sec > 0.0 {
            return Err(format!("起始时间 {} 秒超出视频时长 {tot:.1} 秒", opts.start_sec));
        }
    }
    let clip = opts
        .duration_sec
        .or_else(|| total_dur_s.map(|t| (t - opts.start_sec).max(0.0)));
    if let Some(c) = clip {
        if c > GIF_MAX_DURATION_S {
            return Err(format!(
                "转换时长 {c:.1} 秒超过 {GIF_MAX_DURATION_S:.0} 秒上限；请填写更短的转换时长"
            ));
        }
        let predicted = (c * opts.fps as f64).ceil() as usize;
        if predicted > GIF_MAX_FRAMES {
            return Err(format!(
                "按当前帧率会生成约 {predicted} 帧，超过 {GIF_MAX_FRAMES} 帧上限；请降低帧率或缩短时长"
            ));
        }
    }
    let out_width = match opts.width {
        Some(w) => Some(w),
        None => (meta.width > 0).then(|| meta.width.min(GIF_MAX_WIDTH)),
    };

    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建输出目录失败: {e}"))?;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let work_dir = output
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".vdl-gif-{stamp}"));
    std::fs::create_dir_all(&work_dir).map_err(|e| format!("创建临时工作目录失败: {e}"))?;

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(work_dir.clone());

    let progress_path = work_dir.join("progress.txt");
    let log_path = work_dir.join("ffmpeg.log");
    let encoded = work_dir.join("encoded.gif");

    let mut vf_parts = vec![format!("fps={}", opts.fps)];
    if let Some(w) = out_width {
        vf_parts.push(format!("scale={w}:-1:flags=lanczos"));
    }
    let vf = format!(
        "{},split[s0][s1];[s0]palettegen=max_colors={}:stats_mode=diff[p];[s1][p]paletteuse=dither={}:diff_mode=rectangle",
        vf_parts.join(","),
        opts.colors,
        dither
    );

    let mut args = vec![
        "-hide_banner".to_string(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
        "-y".into(),
        "-progress".into(),
        progress_path.to_string_lossy().into_owned(),
        "-nostats".into(),
        "-stats_period".into(),
        "0.25".into(),
    ];
    if opts.start_sec > 0.0 {
        args.push("-ss".into());
        args.push(format!("{:.3}", opts.start_sec));
    }
    if let Some(c) = clip {
        if c > 0.0 {
            args.push("-t".into());
            args.push(format!("{c:.3}"));
        }
    }
    args.extend([
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-vf".into(),
        vf,
        "-loop".into(),
        opts.loop_count.to_string(),
        "-f".into(),
        "gif".into(),
        encoded.to_string_lossy().into_owned(),
    ]);

    let total_ms = clip.map(|c| (c * 1000.0).round() as u64).unwrap_or(0);
    run_ffmpeg_with_progress(ffmpeg, &args, &progress_path, &log_path, cancel, |pp| {
        let done_ms = parse_ffmpeg_progress_time_ms(pp).unwrap_or(0);
        let msg = if total_ms > 0 {
            format!(
                "正在生成 GIF … {:.1} / {:.1} 秒",
                done_ms.min(total_ms) as f64 / 1000.0,
                total_ms as f64 / 1000.0
            )
        } else {
            format!("正在生成 GIF … 已处理 {:.1} 秒", done_ms as f64 / 1000.0)
        };
        on_progress(done_ms.min(total_ms), total_ms, &msg);
    })?;

    if !encoded.is_file() || std::fs::metadata(&encoded).map(|m| m.len()).unwrap_or(0) == 0 {
        return Err("FFmpeg 未生成有效 GIF 输出".into());
    }
    on_progress(total_ms, total_ms, "编码完成，正在保存 …");
    check_ffmpeg_cancel(cancel)?;

    if output.exists() {
        if !opts.overwrite {
            return Err(format!("输出已存在：{}", output.display()));
        }
        let _ = std::fs::remove_file(output);
    }
    if std::fs::rename(&encoded, output).is_err() {
        std::fs::copy(&encoded, output).map_err(|e| format!("保存 GIF 失败: {e}"))?;
    }
    let out_meta = ffmpeg
        .with_file_name("ffprobe.exe")
        .is_file()
        .then(|| ffmpeg.with_file_name("ffprobe.exe"))
        .and_then(|p| probe_video(&p, output).ok())
        .unwrap_or_default();
    let size_bytes = std::fs::metadata(output).map(|m| m.len()).unwrap_or(0);
    Ok(GifResult {
        output: output.to_string_lossy().into_owned(),
        frames: out_meta.nb_frames as usize,
        duration_ms: if out_meta.duration_ms > 0 { out_meta.duration_ms } else { total_ms },
        width: out_meta.width,
        height: out_meta.height,
        size_bytes,
    })
}

/// 自然排序列出已导出的原始帧图片（对齐 Python `frame_export.frame_files`）。
pub fn list_frame_files(out_dir: &Path, ext: &str) -> Vec<PathBuf> {
    let suffix = ext.trim_start_matches('.').to_ascii_lowercase();
    let Ok(rd) = std::fs::read_dir(out_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case(&suffix))
        })
        .collect();
    files.sort_by(|a, b| {
        let num = |p: &Path| -> u64 {
            p.file_stem()
                .and_then(|s| s.to_str())
                .map(|s| {
                    let d: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
                    d.parse::<u64>().unwrap_or(0)
                })
                .unwrap_or(0)
        };
        num(a).cmp(&num(b)).then_with(|| a.cmp(b))
    });
    files
}

/// 区间原始帧精确导出：逐帧无损导出 `[start_sec, end_sec)` 为 `%06d.{png,bmp,tif}`（对齐 Python `frame_export.py`）。
pub fn export_raw_frames_range(
    ffmpeg: &Path,
    input: &Path,
    out_dir: &Path,
    opts: &RawFramesOptions,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    mut on_progress: impl FnMut(usize, usize, &str),
) -> Result<RawFramesResult, String> {
    if !input.is_file() {
        return Err(format!("文件不存在：{}", input.display()));
    }
    let duration = opts.end_sec - opts.start_sec;
    if duration <= 0.0 {
        return Err("结束时间必须晚于开始时间".into());
    }
    let fmt = opts.format.trim().trim_start_matches('.').to_ascii_lowercase();
    if !matches!(fmt.as_str(), "png" | "bmp" | "tif") {
        return Err(format!("不支持的输出格式：{}", opts.format));
    }

    let ffprobe = find_ffprobe(ffmpeg.parent().unwrap_or_else(|| Path::new(".")))
        .ok_or_else(|| "找不到 ffprobe，无法读取视频信息".to_string())?;
    let meta = probe_video(&ffprobe, input)?;
    if meta.duration_ms > 0 {
        let total_s = meta.duration_ms as f64 / 1000.0;
        if opts.start_sec >= total_s - 1e-3 {
            return Err(format!(
                "开始时间超出视频时长（{}）",
                format_time_ms(meta.duration_ms)
            ));
        }
    }
    let expected = if meta.fps > 0.0 {
        (duration * meta.fps).round().max(1.0) as usize
    } else {
        0
    };
    std::fs::create_dir_all(out_dir).map_err(|e| format!("输出目录建不了：{} ({e})", out_dir.display()))?;

    let progress_path = out_dir.join(".frame_export_progress");
    let log_path = out_dir.join(".frame_export_err.log");
    struct TempCleanup(PathBuf, PathBuf);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(&self.1);
        }
    }
    let _temp_clean = TempCleanup(progress_path.clone(), log_path.clone());

    let pattern = out_dir.join(format!("%06d.{fmt}"));
    let mut args = vec![
        "-hide_banner".to_string(),
        "-nostdin".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostats".into(),
        "-progress".into(),
        progress_path.to_string_lossy().into_owned(),
        "-y".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-ss".into(),
        format!("{:.3}", opts.start_sec),
        "-t".into(),
        format!("{duration:.3}"),
        "-map".into(),
        "0:v:0".into(),
        "-fps_mode".into(),
        "passthrough".into(),
        "-sws_flags".into(),
        "accurate_rnd+full_chroma_int".into(),
        "-pix_fmt".into(),
        "rgb24".into(),
    ];
    if matches!(fmt.as_str(), "png" | "tif") {
        args.push("-compression_level".into());
        args.push(opts.compression_level.min(9).to_string());
    }
    args.push("-start_number".into());
    args.push("1".into());
    args.push(pattern.to_string_lossy().into_owned());

    let started = std::time::Instant::now();
    let init_msg = if expected > 0 {
        format!("正在导出：0/{expected} 帧")
    } else {
        "正在导出：0 帧".to_string()
    };
    on_progress(0, expected, &init_msg);

    run_ffmpeg_with_progress(ffmpeg, &args, &progress_path, &log_path, cancel, |pp| {
        let done = parse_ffmpeg_progress_frame(pp);
        let msg = if expected > 0 {
            format!("正在导出：{done}/{expected} 帧")
        } else {
            format!("正在导出：{done} 帧")
        };
        on_progress(done, expected, &msg);
    })?;

    let files = list_frame_files(out_dir, &fmt);
    if files.is_empty() {
        return Err("ffmpeg 没有产出任何帧：请检查时间段是否落在画面内".into());
    }
    let count = files.len();
    on_progress(count, count, &format!("已导出 {count} 帧"));
    Ok(RawFramesResult {
        frames: count,
        expected,
        out_dir: out_dir.to_string_lossy().into_owned(),
        files: files
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        elapsed_secs: started.elapsed().as_secs_f64(),
        fps: meta.fps,
    })
}

/// 视频关键帧 / 按固定步长导出帧序列。
pub fn export_video_frames(
    ffmpeg: &Path,
    input: &Path,
    out_dir: &Path,
    interval_sec: f64,
    ext: &str,
) -> Result<usize, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("创建输出目录失败: {e}"))?;
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("frame");
    let pattern = out_dir.join(format!("{stem}_%04d.{ext}"));
    let vf = if interval_sec <= 0.0 {
        "select=eq(pict_type\\,I)".to_string()
    } else {
        format!("fps=1/{interval_sec:.3}")
    };
    let inp = input.to_string_lossy();
    let pat = pattern.to_string_lossy();
    run_ffmpeg(ffmpeg, &["-y", "-i", &inp, "-vf", &vf, "-vsync", "vfr", &pat])?;
    let count = std::fs::read_dir(out_dir)
        .map(|rd| rd.flatten().filter(|e| e.file_name().to_string_lossy().starts_with(stem)).count())
        .unwrap_or(0);
    Ok(count)
}

/// 抽取第 1 秒缩略图作为本地视频封面。
pub fn extract_cover_frame(ffmpeg: &Path, video: &Path, cover_out: &Path) -> Result<(), String> {
    if let Some(p) = cover_out.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let v = video.to_string_lossy();
    let o = cover_out.to_string_lossy();
    run_ffmpeg(
        ffmpeg,
        &["-y", "-ss", "00:00:01", "-i", &v, "-frames:v", "1", "-q:v", "4", &o],
    )
}

#[derive(Debug, Clone, serde::Serialize, Default)]
pub struct VideoMeta {
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub nb_frames: u64,
}

/// 通过 `ffprobe.exe` 读取视频时长/分辨率/帧率（供 GIF/抽帧区间控件使用）。
pub fn probe_video(ffprobe: &Path, source: &Path) -> Result<VideoMeta, String> {
    let out = new_hidden_cmd(ffprobe.to_str().unwrap_or("ffprobe"))
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,r_frame_rate,avg_frame_rate,nb_frames,duration:format=duration",
            "-of",
            "json",
        ])
        .arg(source)
        .output()
        .map_err(|e| format!("无法启动 ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ffprobe 解析失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("ffprobe JSON 失败: {e}"))?;
    let stream = &v["streams"][0];
    let dur_s = stream["duration"]
        .as_str()
        .or_else(|| v["format"]["duration"].as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let parse_rate = |s: &str| -> f64 {
        if let Some((a, b)) = s.split_once('/') {
            let num = a.parse::<f64>().unwrap_or(0.0);
            let den = b.parse::<f64>().unwrap_or(0.0);
            if den > 0.0 {
                return num / den;
            }
        }
        s.parse::<f64>().unwrap_or(0.0)
    };
    let fps = parse_rate(
        stream["avg_frame_rate"]
            .as_str()
            .or_else(|| stream["r_frame_rate"].as_str())
            .unwrap_or("0"),
    );
    Ok(VideoMeta {
        duration_ms: (dur_s * 1000.0).round() as u64,
        width: stream["width"].as_u64().unwrap_or(0) as u32,
        height: stream["height"].as_u64().unwrap_or(0) as u32,
        fps,
        nb_frames: stream["nb_frames"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
    })
}

const DEFAULT_FFMPEG_MIRRORS: &[&str] = &[
    "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip",
    "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip",
];

fn format_error_chain(err: &dyn std::error::Error) -> String {
    let mut parts = vec![err.to_string()];
    let mut cur = err.source();
    while let Some(src) = cur {
        let msg = src.to_string();
        if !msg.is_empty() && parts.last().is_none_or(|p| !p.contains(&msg)) {
            parts.push(msg);
        }
        cur = src.source();
    }
    parts.join(" -> ")
}

fn mirror_label(url: &str) -> String {
    let host = crate::domain::host_of(url);
    if host.is_empty() {
        url.to_string()
    } else {
        host
    }
}

fn cleanup_download_artifacts(tools_dir: &Path, zip_path: &Path, extract_dir: &Path) {
    let _ = std::fs::remove_file(zip_path);
    let _ = std::fs::remove_file(format!("{}.part", zip_path.display()));
    let _ = std::fs::remove_dir_all(extract_dir);
    // 清理早期版本遗留的无后缀或临时替换产物
    for stale in ["ffmpeg.exe.new", "ffprobe.exe.new"] {
        let _ = std::fs::remove_file(tools_dir.join(stale));
    }
}

fn install_binary_safely(src: &Path, dst: &Path) -> Result<(), String> {
    let tmp = dst.with_extension("exe.new");
    std::fs::copy(src, &tmp).map_err(|e| format!("写入临时文件 {} 失败: {e}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, dst) {
        if let Err(copy_err) = std::fs::copy(&tmp, dst) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "替换 {} 失败（可能正被占用）: {e}; {copy_err}",
                dst.display()
            ));
        }
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(())
}

fn embed_install_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

fn has_valid_binary(path: &Path) -> bool {
    std::fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false)
}

fn extract_ffmpeg_zip_selective_inner(
    zip_path: &Path,
    extract_dir: &Path,
    tools_dir: &Path,
    overwrite_existing: bool,
) -> Result<(PathBuf, u64, u64), String> {
    struct ExtractGuard(PathBuf);
    impl Drop for ExtractGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _ = std::fs::remove_dir_all(extract_dir);
    std::fs::create_dir_all(extract_dir).map_err(|e| format!("创建临时解压目录失败: {e}"))?;
    let _extract_guard = ExtractGuard(extract_dir.to_path_buf());

    let out = new_hidden_cmd("tar.exe")
        .args([
            "-xf",
            &zip_path.to_string_lossy(),
            "-C",
            &extract_dir.to_string_lossy(),
        ])
        .output()
        .map_err(|e| format!("启动 tar.exe 解压失败: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("解压压缩包失败（tar 退出码 {:?}）", out.status.code())
        } else {
            format!("解压压缩包失败: {detail}")
        });
    }

    let mut found_ffmpeg: Option<PathBuf> = None;
    let mut found_ffprobe: Option<PathBuf> = None;
    let mut stack = vec![extract_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    stack.push(p);
                } else if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    if name.eq_ignore_ascii_case("ffmpeg.exe") {
                        found_ffmpeg = Some(p);
                    } else if name.eq_ignore_ascii_case("ffprobe.exe") {
                        found_ffprobe = Some(p);
                    }
                }
            }
        }
    }

    let final_ff = tools_dir.join("ffmpeg.exe");
    let ff_size = if !overwrite_existing && has_valid_binary(&final_ff) {
        std::fs::metadata(&final_ff).map(|m| m.len()).unwrap_or(0)
    } else {
        let src_ff = found_ffmpeg.ok_or_else(|| "压缩包内未发现 ffmpeg.exe".to_string())?;
        let sz = std::fs::metadata(&src_ff).map(|m| m.len()).unwrap_or(0);
        if sz == 0 {
            return Err("解压出的 ffmpeg.exe 大小为 0 字节".into());
        }
        install_binary_safely(&src_ff, &final_ff)?;
        sz
    };

    let final_fp = tools_dir.join("ffprobe.exe");
    let fp_size = if !overwrite_existing && has_valid_binary(&final_fp) {
        std::fs::metadata(&final_fp).map(|m| m.len()).unwrap_or(0)
    } else if let Some(src_fp) = found_ffprobe {
        let sz = std::fs::metadata(&src_fp).map(|m| m.len()).unwrap_or(0);
        if sz > 0 {
            install_binary_safely(&src_fp, &final_fp)?;
            sz
        } else {
            0
        }
    } else {
        0
    };
    Ok((final_ff, ff_size, fp_size))
}

fn extract_ffmpeg_zip(
    zip_path: &Path,
    extract_dir: &Path,
    tools_dir: &Path,
) -> Result<(PathBuf, u64, u64), String> {
    let _guard = embed_install_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    extract_ffmpeg_zip_selective_inner(zip_path, extract_dir, tools_dir, true)
}

/// 若目标 `tools/` 目录缺少 `ffmpeg.exe` 或 `ffprobe.exe`（含 0 字节损坏文件），
/// 从编译期内嵌 ZIP 归档中自动解包并仅补齐缺失项；已有有效二进制绝不覆盖。
/// 返回 `Ok(Some(ffmpeg_path))` 表示本次执行了释出并就绪，`Ok(None)` 表示目标目录已完整无需写入。
pub fn ensure_ffmpeg_from_zip_bytes(
    tools_dir: &Path,
    zip_bytes: &[u8],
) -> Result<Option<PathBuf>, String> {
    let _guard = embed_install_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let dst_ff = tools_dir.join("ffmpeg.exe");
    let dst_fp = tools_dir.join("ffprobe.exe");
    let has_ff = has_valid_binary(&dst_ff);
    let has_fp = has_valid_binary(&dst_fp);
    if has_ff && has_fp {
        return Ok(None);
    }
    if zip_bytes.is_empty() {
        return Err("内置 FFmpeg 归档为空".into());
    }
    std::fs::create_dir_all(tools_dir).map_err(|e| format!("创建 tools 目录失败: {e}"))?;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_zip = tools_dir.join(format!("_ffmpeg_embedded_{stamp}.zip"));
    let tmp_zip_part = tools_dir.join(format!("_ffmpeg_embedded_{stamp}.zip.part"));
    let extract_dir = tools_dir.join(format!("_embed_extract_{stamp}"));

    struct EmbedGuard(PathBuf, PathBuf, PathBuf, PathBuf);
    impl Drop for EmbedGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.1);
            let _ = std::fs::remove_file(&self.2);
            let _ = std::fs::remove_dir_all(&self.3);
            for stale in ["ffmpeg.exe.new", "ffprobe.exe.new"] {
                let _ = std::fs::remove_file(self.0.join(stale));
            }
        }
    }
    let _cleanup = EmbedGuard(
        tools_dir.to_path_buf(),
        tmp_zip.clone(),
        tmp_zip_part.clone(),
        extract_dir.clone(),
    );

    crate::applog::info(
        "ffmpeg",
        format!(
            "检测到本地 tools 缺少组件（ffmpeg={}, ffprobe={}），开始从内置归档自动释出至 {}",
            has_ff,
            has_fp,
            tools_dir.display()
        ),
    );
    let started = std::time::Instant::now();
    std::fs::write(&tmp_zip_part, zip_bytes)
        .map_err(|e| format!("写入内置 FFmpeg 缓存失败: {e}"))?;
    std::fs::rename(&tmp_zip_part, &tmp_zip)
        .map_err(|e| format!("提交内置 FFmpeg 缓存失败: {e}"))?;

    let (final_ff, ff_size, fp_size) =
        extract_ffmpeg_zip_selective_inner(&tmp_zip, &extract_dir, tools_dir, false)?;
    let secs = started.elapsed().as_secs_f64();
    crate::applog::info(
        "ffmpeg",
        format!(
            "内置 FFmpeg 自动释出就绪（用时 {secs:.2}s）：ffmpeg.exe ({:.1} MB), ffprobe.exe ({:.1} MB) -> {}",
            ff_size as f64 / (1024.0 * 1024.0),
            fp_size as f64 / (1024.0 * 1024.0),
            tools_dir.display()
        ),
    );
    Ok(Some(final_ff))
}

fn connections_for_mirror(url: &str) -> usize {
    // 源站 Apache（如 gyan.dev）高并发易限流超时；CDN 镜像可使用 4 并发
    if url.to_ascii_lowercase().contains("gyan.dev") {
        2
    } else {
        4
    }
}

/// 在线并发分段下载并解压 ffmpeg/ffprobe 到 `tools/`（无进度回调兼容入口）。
pub async fn download_ffmpeg_bundle(
    pool: &crate::http_pool::HttpPool,
    tools_dir: &Path,
) -> Result<PathBuf, String> {
    download_ffmpeg_bundle_with_progress(pool, tools_dir, None, |_, _, _, _| {}).await
}

/// 在线并发分段下载并解压 ffmpeg/ffprobe（支持实时进度推送、取消及详细日志）。
pub async fn download_ffmpeg_bundle_with_progress<F>(
    pool: &crate::http_pool::HttpPool,
    tools_dir: &Path,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    on_progress: F,
) -> Result<PathBuf, String>
where
    F: Fn(u64, u64, f64, &str) + Send + Sync + 'static,
{
    download_ffmpeg_from_mirrors_with_progress(pool, tools_dir, DEFAULT_FFMPEG_MIRRORS, cancel, on_progress)
        .await
}

pub async fn download_ffmpeg_from_mirrors(
    pool: &crate::http_pool::HttpPool,
    tools_dir: &Path,
    mirrors: &[&str],
) -> Result<PathBuf, String> {
    download_ffmpeg_from_mirrors_with_progress(pool, tools_dir, mirrors, None, |_, _, _, _| {}).await
}

pub async fn download_ffmpeg_from_mirrors_with_progress<F>(
    pool: &crate::http_pool::HttpPool,
    tools_dir: &Path,
    mirrors: &[&str],
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    on_progress: F,
) -> Result<PathBuf, String>
where
    F: Fn(u64, u64, f64, &str) + Send + Sync + 'static,
{
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    std::fs::create_dir_all(tools_dir).map_err(|e| format!("创建 tools 目录失败: {e}"))?;
    let tmp_zip = tools_dir.join("_ffmpeg_download.zip");
    let extract_dir = tools_dir.join("_extract_tmp");
    cleanup_download_artifacts(tools_dir, &tmp_zip, &extract_dir);

    let outer_cancel = cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let progress_cb = Arc::new(on_progress);
    let mut errors: Vec<String> = Vec::new();
    let total_mirrors = mirrors.len();

    for (idx, &url) in mirrors.iter().enumerate() {
        if outer_cancel.load(Ordering::Relaxed) {
            crate::applog::warn("ffmpeg", "下载已由用户取消");
            return Err("下载已取消".into());
        }
        cleanup_download_artifacts(tools_dir, &tmp_zip, &extract_dir);
        let label = mirror_label(url);
        let conns = connections_for_mirror(url);
        let conn_msg = format!("正在连接镜像 {}/{total_mirrors}：{label}...", idx + 1);
        progress_cb(0, 0, 0.0, &conn_msg);
        crate::applog::info(
            "ffmpeg",
            format!("开始下载合并组件 ({}/{total_mirrors} · {label} · {conns}连接): {url}", idx + 1),
        );

        let last_ui_ms = Arc::new(AtomicU64::new(0));
        let last_log_secs = Arc::new(AtomicU64::new(0));
        let started = std::time::Instant::now();
        let url_label = label.clone();
        let ui_cb = progress_cb.clone();
        let dl_res = crate::transport::download_to_file(
            pool,
            url,
            "",
            &tmp_zip,
            conns,
            true,
            outer_cancel.clone(),
            move |got, total, bps| {
                let elapsed = started.elapsed();
                let ms = elapsed.as_millis() as u64;
                let prev_ms = last_ui_ms.load(Ordering::Relaxed);
                let finished = total > 0 && got >= total;
                if finished
                    || ms.saturating_sub(prev_ms) >= 180
                        && last_ui_ms
                            .compare_exchange(prev_ms, ms, Ordering::Relaxed, Ordering::Relaxed)
                            .is_ok()
                {
                    let mb = got as f64 / (1024.0 * 1024.0);
                    let speed_mb = bps / (1024.0 * 1024.0);
                    let stage_msg = if total > 0 {
                        let total_mb = total as f64 / (1024.0 * 1024.0);
                        let pct = ((got.saturating_mul(100)) / total).min(100);
                        format!("{url_label} · {pct}% · {mb:.1}/{total_mb:.1} MB · {speed_mb:.2} MB/s")
                    } else {
                        format!("{url_label} · {mb:.1} MB · {speed_mb:.2} MB/s")
                    };
                    ui_cb(got, total, bps, &stage_msg);
                }

                let secs = elapsed.as_secs();
                let prev_sec = last_log_secs.load(Ordering::Relaxed);
                if secs >= prev_sec + 2
                    && last_log_secs
                        .compare_exchange(prev_sec, secs, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                {
                    let mb = got as f64 / (1024.0 * 1024.0);
                    let speed_mb = bps / (1024.0 * 1024.0);
                    if total > 0 {
                        let total_mb = total as f64 / (1024.0 * 1024.0);
                        let pct = ((got.saturating_mul(100)) / total).min(100);
                        crate::applog::info(
                            "ffmpeg",
                            format!("{url_label} 下载中: {pct}% ({mb:.1}/{total_mb:.1} MB · {speed_mb:.2} MB/s)"),
                        );
                    } else {
                        crate::applog::info(
                            "ffmpeg",
                            format!("{url_label} 下载中: {mb:.1} MB ({speed_mb:.2} MB/s)"),
                        );
                    }
                }
            },
        )
        .await;

        let step_res = match dl_res {
            Ok(zip_bytes) => {
                let dl_secs = started.elapsed().as_secs_f64();
                let zip_mb = zip_bytes as f64 / (1024.0 * 1024.0);
                crate::applog::info(
                    "ffmpeg",
                    format!("{label} 下载完成: {zip_mb:.1} MB（用时 {dl_secs:.1}s），开始解压校验..."),
                );
                progress_cb(
                    zip_bytes,
                    zip_bytes.max(1),
                    0.0,
                    &format!("{label} 下载完成（{zip_mb:.1} MB），正在解压并安装 ffmpeg.exe ..."),
                );
                extract_ffmpeg_zip(&tmp_zip, &extract_dir, tools_dir)
            }
            Err(crate::transport::TransportError::Cancelled) if outer_cancel.load(Ordering::Relaxed) => {
                cleanup_download_artifacts(tools_dir, &tmp_zip, &extract_dir);
                crate::applog::warn("ffmpeg", "下载已由用户取消");
                return Err("下载已取消".into());
            }
            Err(e) => Err(format_error_chain(&e)),
        };
        cleanup_download_artifacts(tools_dir, &tmp_zip, &extract_dir);

        match step_res {
            Ok((final_ff, ff_size, fp_size)) => {
                let ff_mb = ff_size as f64 / (1024.0 * 1024.0);
                let fp_note = if fp_size > 0 {
                    format!("，ffprobe.exe ({:.1} MB)", fp_size as f64 / (1024.0 * 1024.0))
                } else {
                    String::new()
                };
                crate::applog::info(
                    "ffmpeg",
                    format!("安装完成：{} ({ff_mb:.1} MB){fp_note}", final_ff.display()),
                );
                return Ok(final_ff);
            }
            Err(detail) => {
                crate::applog::warn("ffmpeg", format!("镜像下载/安装失败 ({label}): {detail}"));
                errors.push(format!("{label}: {detail}"));
            }
        }
    }

    let summary = if errors.is_empty() {
        "未配置可用镜像".to_string()
    } else {
        errors.join("；")
    };
    crate::applog::error("ffmpeg", format!("下载 ffmpeg 失败：{summary}"));
    Err(format!("下载 ffmpeg 失败：{summary}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn ffmpeg_wait_kills_and_reaps_a_cancelled_process() {
        let mut child = new_hidden_cmd("cmd.exe")
            .args(["/d", "/c", "set /p vdl_test_wait="])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let _input = child.stdin.take().unwrap();
        let cancel = AtomicBool::new(false);
        let mut request_cancel = || cancel.store(true, Ordering::Relaxed);
        let result = wait_ffmpeg(&mut child, Some(&cancel), Some(&mut request_cancel));
        assert_eq!(result.unwrap_err(), "已取消");
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn parse_and_format_time_matches_py_frame_export() {
        assert!((parse_time_sec("83.5").unwrap() - 83.5).abs() < 1e-6);
        assert!((parse_time_sec("01:23.5").unwrap() - 83.5).abs() < 1e-6);
        assert!((parse_time_sec("00:01:23.500").unwrap() - 83.5).abs() < 1e-6);
        assert!(parse_time_sec("-1").is_err());
        assert!(parse_time_sec("1:2:3:4").is_err());
        assert_eq!(format_time_ms(83500), "00:01:23.500");
        assert_eq!(format_time_ms(3661005), "01:01:01.005");
    }

    #[test]
    fn list_frame_files_sorts_naturally_and_rejects_same_gif_io() {
        let dir = std::env::temp_dir().join(format!("vdl_frames_list_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["000010.png", "000002.png", "000001.png", "note.txt"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let files = list_frame_files(&dir, "png");
        let names: Vec<_> = files
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
            .collect();
        assert_eq!(names, ["000001.png", "000002.png", "000010.png"]);

        let mp4 = dir.join("a.mp4");
        std::fs::write(&mp4, b"xx").unwrap();
        let err = mp4_to_gif_advanced(
            Path::new("ffmpeg.exe"),
            &mp4,
            &dir.join("a.gif"),
            &Mp4ToGifOptions {
                fps: 99,
                ..Default::default()
            },
            None,
            |_, _, _| {},
        )
        .unwrap_err();
        assert!(err.contains("帧率"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_ffmpeg_from_zip_bytes_extracts_missing_and_preserves_existing() {
        let dir = std::env::temp_dir().join(format!("vdl_embed_ff_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let src_dir = dir.join("src");
        let tools_dir = dir.join("tools");
        std::fs::create_dir_all(&src_dir).unwrap();

        let bundled_ff = b"BUNDLED_FFMPEG_V1";
        let bundled_fp = b"BUNDLED_FFPROBE_V1";
        std::fs::write(src_dir.join("ffmpeg.exe"), bundled_ff).unwrap();
        std::fs::write(src_dir.join("ffprobe.exe"), bundled_fp).unwrap();

        let bundle_zip = dir.join("bundle.zip");
        let out = new_hidden_cmd("tar.exe")
            .args([
                "-a",
                "-cf",
                bundle_zip.to_str().unwrap(),
                "-C",
                src_dir.to_str().unwrap(),
                "ffmpeg.exe",
                "ffprobe.exe",
            ])
            .output()
            .expect("tar.exe 应能生成测试压缩包");
        assert!(out.status.success(), "tar 打包失败: {:?}", out);
        let zip_bytes = std::fs::read(&bundle_zip).unwrap();

        // 1. 首次空目录自动释出两者
        let first = ensure_ffmpeg_from_zip_bytes(&tools_dir, &zip_bytes).unwrap();
        assert_eq!(first, Some(tools_dir.join("ffmpeg.exe")));
        assert_eq!(std::fs::read(tools_dir.join("ffmpeg.exe")).unwrap(), bundled_ff);
        assert_eq!(std::fs::read(tools_dir.join("ffprobe.exe")).unwrap(), bundled_fp);

        // 确保无任何临时 zip / 解压目录残留
        let left: Vec<_> = std::fs::read_dir(&tools_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 2, "tools 目录应只保留两个正式 exe: {left:?}");

        // 2. 已完整存在时应直接跳过并返回 None
        assert_eq!(ensure_ffmpeg_from_zip_bytes(&tools_dir, &zip_bytes).unwrap(), None);

        // 3. 模拟用户手工/在线更新过 ffmpeg.exe，但仅缺少 ffprobe.exe：仅补齐缺失的 ffprobe.exe，绝不覆盖 ffmpeg.exe
        let custom_ff = b"USER_UPDATED_FFMPEG_KEEP_ME";
        std::fs::write(tools_dir.join("ffmpeg.exe"), custom_ff).unwrap();
        std::fs::remove_file(tools_dir.join("ffprobe.exe")).unwrap();
        assert!(ensure_ffmpeg_from_zip_bytes(&tools_dir, &zip_bytes).unwrap().is_some());
        assert_eq!(
            std::fs::read(tools_dir.join("ffmpeg.exe")).unwrap(),
            custom_ff,
            "已存在的 ffmpeg.exe 不应被内置旧版覆盖"
        );
        assert_eq!(std::fs::read(tools_dir.join("ffprobe.exe")).unwrap(), bundled_fp);

        // 4. 若原有文件为 0 字节损坏残片，应自动覆盖修复
        std::fs::write(tools_dir.join("ffmpeg.exe"), b"").unwrap();
        assert!(ensure_ffmpeg_from_zip_bytes(&tools_dir, &zip_bytes).unwrap().is_some());
        assert_eq!(std::fs::read(tools_dir.join("ffmpeg.exe")).unwrap(), bundled_ff);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
