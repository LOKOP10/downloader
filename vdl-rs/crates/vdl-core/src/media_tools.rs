//! 本地媒体工具使用 Rust 处理封装和图片，在 Windows 上通过 Media Foundation 编解码视频。
mod isomux;
mod isoprobe;
#[cfg(windows)]
mod native_gif;
pub mod webp;
#[cfg(windows)]
mod winencode;
#[cfg(windows)]
mod winframes;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<(), String> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("已取消".into());
    }
    Ok(())
}

/// 无损合并 MP4 的首条视频轨与另一份 MP4 或 M4A 的首条音轨。
pub fn mux_video_audio(video: &Path, audio: &Path, output: &Path) -> Result<(), String> {
    mux_video_audio_cancellable(video, audio, output, None)
}

pub(crate) fn mux_video_audio_cancellable(
    video: &Path,
    audio: &Path,
    output: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    isomux::mux(video, audio, output, cancel)
}

/// 使用默认调色和循环设置生成 GIF。
pub fn mp4_to_gif(
    input: &Path,
    output: &Path,
    start_sec: f64,
    duration_sec: f64,
    fps: u32,
    width: u32,
) -> Result<(), String> {
    let opts = Mp4ToGifOptions {
        start_sec: start_sec.max(0.0),
        duration_sec: if duration_sec > 0.0 {
            Some(duration_sec)
        } else {
            None
        },
        fps: fps.clamp(1, 30),
        width: Some(width.clamp(16, 1920)),
        colors: 256,
        dither: "bayer".into(),
        loop_count: 0,
        overwrite: false,
    };
    mp4_to_gif_advanced(input, output, &opts, None, |_, _, _| {}).map(|_| ())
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

/// 解析 `83.5` / `01:23.5` / `00:01:23.500` 为秒。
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

/// 毫秒 → `HH:MM:SS.mmm`。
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
        _ => a
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy()),
    }
}

/// MP4 转 GIF，支持调色板、抖动、循环、覆盖保护、取消与进度。
pub fn mp4_to_gif_advanced(
    input: &Path,
    output: &Path,
    opts: &Mp4ToGifOptions,
    cancel: Option<&AtomicBool>,
    mut on_progress: impl FnMut(u64, u64, &str),
) -> Result<GifResult, String> {
    check_cancel(cancel)?;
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
            return Err(format!(
                "宽度必须为 {GIF_MIN_WIDTH} 到 {GIF_MAX_WIDTH} 像素"
            ));
        }
    }
    if !(0.0..=GIF_MAX_START_S).contains(&opts.start_sec) {
        return Err(format!("起始时间必须在 0 到 {GIF_MAX_START_S:.0} 秒之间"));
    }
    if let Some(d) = opts.duration_sec {
        if !d.is_finite() || d <= 0.0 || d > GIF_MAX_DURATION_S {
            return Err(format!(
                "时长必须大于 0 且不超过 {GIF_MAX_DURATION_S:.0} 秒"
            ));
        }
    }
    if !(GIF_MIN_COLORS..=GIF_MAX_COLORS).contains(&opts.colors) {
        return Err(format!(
            "颜色数必须为 {GIF_MIN_COLORS} 到 {GIF_MAX_COLORS} 之间"
        ));
    }
    let dither = opts.dither.trim().to_ascii_lowercase();
    if !matches!(dither.as_str(), "bayer" | "none" | "floyd_steinberg") {
        return Err("抖动方式仅支持 bayer / none / floyd_steinberg".into());
    }
    if !(-1..=1000).contains(&opts.loop_count) {
        return Err("循环次数必须为 -1 到 1000 之间".into());
    }

    on_progress(0, 0, "正在读取视频信息 …");
    check_cancel(cancel)?;
    let meta = probe_video(input)?;

    let total_dur_s = if meta.duration_ms > 0 {
        Some(meta.duration_ms as f64 / 1000.0)
    } else {
        None
    };
    if let Some(tot) = total_dur_s {
        if opts.start_sec >= tot && opts.start_sec > 0.0 {
            return Err(format!(
                "起始时间 {} 秒超出视频时长 {tot:.1} 秒",
                opts.start_sec
            ));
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
    #[cfg(windows)]
    if let Some(result) = native_gif::convert(input, output, opts, &meta, cancel, &mut on_progress)?
    {
        return Ok(result);
    }
    check_cancel(cancel)?;
    Err("系统无法解码此视频，无法生成 GIF".into())
}

/// 自然排序列出已导出的原始帧图片。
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

/// 按时间区间 `[start_sec, end_sec)` 逐帧导出图片。
pub fn export_raw_frames_range(
    input: &Path,
    out_dir: &Path,
    opts: &RawFramesOptions,
    cancel: Option<&AtomicBool>,
    mut on_progress: impl FnMut(usize, usize, &str),
) -> Result<RawFramesResult, String> {
    if !input.is_file() {
        return Err(format!("文件不存在：{}", input.display()));
    }
    check_cancel(cancel)?;
    if !opts.start_sec.is_finite() || opts.start_sec < 0.0 || !opts.end_sec.is_finite() {
        return Err("输入时间无效".into());
    }
    let duration = opts.end_sec - opts.start_sec;
    if duration <= 0.0 {
        return Err("结束时间必须晚于开始时间".into());
    }
    let fmt = opts
        .format
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    if !matches!(
        fmt.as_str(),
        "png" | "bmp" | "tif" | "tiff" | "jpg" | "jpeg"
    ) {
        return Err(format!("不支持的输出格式：{}", opts.format));
    }

    let meta = probe_video(input)?;
    if meta.duration_ms > 0 {
        let total_s = meta.duration_ms as f64 / 1000.0;
        if opts.start_sec >= total_s {
            return Err(format!(
                "开始时间超出视频时长（{}）",
                format_time_ms(meta.duration_ms)
            ));
        }
    }
    #[cfg(windows)]
    if let Some(result) = winframes::export(input, out_dir, opts, &meta, cancel, &mut on_progress)?
    {
        return Ok(result);
    }
    check_cancel(cancel)?;
    Err("系统无法解码此视频，无法导出原始帧".into())
}

/// 视频关键帧或按固定步长导出帧序列。
pub fn export_video_frames(
    input: &Path,
    out_dir: &Path,
    interval_sec: f64,
    ext: &str,
) -> Result<usize, String> {
    #[cfg(windows)]
    if let Some(count) = winframes::interval(input, out_dir, interval_sec, ext)? {
        return Ok(count);
    }
    Err("系统不支持此视频的间隔或关键帧提取".into())
}

/// 抽取第 1 秒的画面作为封面，短视频使用首帧。
pub fn extract_cover_frame(video: &Path, cover_out: &Path) -> Result<(), String> {
    #[cfg(windows)]
    if winframes::cover(video, cover_out)? {
        return Ok(());
    }
    Err("系统无法解码此视频，无法提取封面".into())
}

#[derive(Debug, Clone, serde::Serialize, Default)]
pub struct VideoMeta {
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub nb_frames: u64,
}

/// 优先读取视频轨索引，其他本地格式由 Windows Media Foundation 探测。
pub fn probe_video(source: &Path) -> Result<VideoMeta, String> {
    if !source.is_file() {
        return Err(format!("视频文件不存在：{}", source.display()));
    }
    if let Some(meta) = isoprobe::probe(source) {
        return Ok(meta);
    }
    #[cfg(windows)]
    if let Some(meta) = winframes::probe(source)? {
        return Ok(meta);
    }
    Err("无法读取视频信息，文件已损坏或系统不支持此格式".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_mux_stops_before_opening_input() {
        let missing = Path::new("missing.mp4");
        let cancel = AtomicBool::new(true);
        let err =
            mux_video_audio_cancellable(missing, missing, missing, Some(&cancel)).unwrap_err();
        assert_eq!(err, "已取消");
    }

    #[test]
    fn parse_and_format_time() {
        assert!((parse_time_sec("83.5").unwrap() - 83.5).abs() < 1e-6);
        assert!((parse_time_sec("01:23.5").unwrap() - 83.5).abs() < 1e-6);
        assert!((parse_time_sec("00:01:23.500").unwrap() - 83.5).abs() < 1e-6);
        assert!(parse_time_sec("-1").is_err());
        assert!(parse_time_sec("1:2:3:4").is_err());
        assert_eq!(format_time_ms(83500), "00:01:23.500");
        assert_eq!(format_time_ms(3661005), "01:01:01.005");
    }

    #[test]
    fn list_frame_files_sorts_naturally_and_rejects_bad_gif_fps() {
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
}
