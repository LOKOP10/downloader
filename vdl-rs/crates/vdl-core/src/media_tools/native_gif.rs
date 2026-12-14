//! 用一帧前瞻确定各采样点正在显示的画面，首遍统计全局调色板，次遍直接写 GIF。
use super::{check_cancel as check, winframes, GifResult, Mp4ToGifOptions, VideoMeta};
use super::{GIF_MAX_DURATION_S, GIF_MAX_FRAMES, GIF_MAX_WIDTH};
use gif::{Encoder, Frame, Repeat};
use image::{imageops, ImageBuffer, Rgb};
use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const SECOND: u64 = 1_000_000;
const MAX_DURATION_US: u64 = (GIF_MAX_DURATION_S * SECOND as f64) as u64;
const MAX_PIXELS: u64 = 16_000_000;
const BINS: usize = 1 << 15;
const CHANGED: &str = "两次解码的画面或时间戳不一致，未保存 GIF";
type Visit<'a> = dyn FnMut(u64, u32, u32, &[u8]) -> Result<bool, String> + 'a;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Canvas {
    src: (u32, u32),
    width: u16,
    height: u16,
}

impl Canvas {
    fn new(w: u32, h: u32, size: usize, width: Option<u32>) -> Result<Self, String> {
        let pixels = u64::from(w) * u64::from(h);
        if pixels == 0 || w.max(h) > 8192 || pixels > 8192 * 4320 || size != pixels as usize * 3 {
            return Err("视频帧数据损坏或尺寸超限".into());
        }
        let width = u64::from(width.unwrap_or(w).min(GIF_MAX_WIDTH));
        let height = ((width * u64::from(h) + u64::from(w / 2)) / u64::from(w)).max(1);
        // image 的 Lanczos 纵向缩放会创建源宽 × 目标高的浮点中间图。
        if width == 0 || height > u16::MAX as u64 || width.max(u64::from(w)) * height > MAX_PIXELS {
            return Err("GIF 缩放尺寸超出限制，请减小输出宽度".into());
        }
        Ok(Self {
            src: (w, h),
            width: width as u16,
            height: height as u16,
        })
    }

    fn scale(self, rgb: &[u8]) -> Result<Cow<'_, [u8]>, String> {
        let (w, h) = self.src;
        if w == u32::from(self.width) {
            return Ok(Cow::Borrowed(rgb));
        }
        let src = ImageBuffer::<Rgb<u8>, _>::from_raw(w, h, rgb).ok_or("视频帧数据损坏")?;
        let scaled = imageops::resize(
            &src,
            self.width.into(),
            self.height.into(),
            imageops::Lanczos3,
        );
        Ok(Cow::Owned(scaled.into_raw()))
    }
}

// 以 RGB555 为直方图索引，色值用原始 RGB 的加权均值，保留纯色。
fn bin(rgb: &[u8]) -> usize {
    ((rgb[0] as usize >> 3) << 10) | ((rgb[1] as usize >> 3) << 5) | (rgb[2] as usize >> 3)
}

#[derive(Clone, Copy, Default)]
struct Bucket {
    count: u64,
    sum: [u64; 3],
}

impl Bucket {
    fn color(&self) -> [u8; 3] {
        self.sum.map(|v| ((v + self.count / 2) / self.count) as u8)
    }
}

struct Histogram {
    bins: Vec<Bucket>,
    previous: Vec<u8>,
}

impl Histogram {
    fn add(&mut self, rgb: &[u8], cancel: Option<&AtomicBool>) -> Result<(), String> {
        // 和原有 stats_mode=diff 一样，仅对变化的像素重复计数。
        for (i, pixel) in rgb.chunks_exact(3).enumerate() {
            if i % 65536 == 0 {
                check(cancel)?;
            }
            if self.previous.get(i * 3..i * 3 + 3) == Some(pixel) {
                continue;
            }
            let entry = &mut self.bins[bin(pixel)];
            entry.count += 1;
            for (sum, &v) in entry.sum.iter_mut().zip(pixel) {
                *sum += u64::from(v);
            }
        }
        self.previous.clear();
        self.previous.extend_from_slice(rgb);
        Ok(())
    }

    fn palette(self, limit: usize, cancel: Option<&AtomicBool>) -> Result<Palette, String> {
        // 按像素权重与色差选择需要再细分的颜色盒，在跨度最大的轴上做加权中位切分。
        let measure = |bins: Vec<Bucket>| {
            let mut bounds = [(255u8, 0u8); 3];
            let mut count = 0;
            for b in &bins {
                count += b.count;
                for ((lo, hi), v) in bounds.iter_mut().zip(b.color()) {
                    *lo = (*lo).min(v);
                    *hi = (*hi).max(v);
                }
            }
            let span = bounds.map(|(lo, hi)| u64::from(hi - lo));
            let axis = (0..3).max_by_key(|&i| span[i]).unwrap();
            (span[axis].pow(2) * count, axis, count, bins)
        };
        let bins: Vec<_> = self.bins.into_iter().filter(|b| b.count > 0).collect();
        if bins.is_empty() {
            return Err("没有可用于 GIF 调色的视频帧".into());
        }
        let mut boxes = vec![measure(bins)];
        while boxes.len() < limit {
            check(cancel)?;
            let i = (0..boxes.len()).max_by_key(|&i| boxes[i].0).unwrap();
            if boxes[i].0 == 0 {
                break;
            }
            let (_, axis, count, mut bins) = boxes.swap_remove(i);
            bins.sort_unstable_by_key(|b| b.color()[axis]);
            let (mut split, mut weight) = (0, 0);
            while split + 1 < bins.len() && weight * 2 < count {
                weight += bins[split].count;
                split += 1;
            }
            let right = bins.split_off(split);
            boxes.extend([measure(bins), measure(right)]);
        }
        let mut colors = Vec::with_capacity(boxes.len());
        for (_, _, count, bins) in boxes {
            let mut total = Bucket {
                count,
                ..Bucket::default()
            };
            for b in bins {
                for (sum, v) in total.sum.iter_mut().zip(b.sum) {
                    *sum += v;
                }
            }
            colors.push(total.color());
        }
        Ok(Palette {
            colors,
            lookup: vec![u16::MAX; BINS],
        })
    }
}

struct Palette {
    colors: Vec<[u8; 3]>,
    lookup: Vec<u16>,
}

impl Palette {
    fn nearest(&mut self, rgb: [u8; 3]) -> u8 {
        let id = &mut self.lookup[bin(&rgb)];
        if *id == u16::MAX {
            let center = rgb.map(|v| i32::from(v & 0xf8) + 4);
            *id = (0..self.colors.len())
                .min_by_key(|&i| {
                    let [r, g, b] = self.colors[i].map(i32::from);
                    (r - center[0]).pow(2) + (g - center[1]).pow(2) + (b - center[2]).pow(2)
                })
                .unwrap() as u16;
        }
        *id as u8
    }

    fn map(
        &mut self,
        rgb: &[u8],
        width: usize,
        dither: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<u8>, String> {
        const BAYER: [[i32; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
        let mut out = Vec::with_capacity(rgb.len() / 3);
        let mut current = vec![[0i32; 3]; width + 2];
        let mut next = current.clone();
        for (y, row) in rgb.chunks_exact(width * 3).enumerate() {
            if y % 32 == 0 {
                check(cancel)?;
            }
            for (x, p) in row.chunks_exact(3).enumerate() {
                let rgb = std::array::from_fn(|i| {
                    let correction = match dither {
                        "bayer" => BAYER[y % 4][x % 4] - 8,
                        "floyd_steinberg" => (current[x + 1][i] + 8) >> 4,
                        _ => 0,
                    };
                    (i32::from(p[i]) + correction).clamp(0, 255) as u8
                });
                let id = self.nearest(rgb);
                out.push(id);
                if dither == "floyd_steinberg" {
                    for (i, &v) in rgb.iter().enumerate() {
                        let error = i32::from(v) - i32::from(self.colors[id as usize][i]);
                        current[x + 2][i] += error * 7;
                        next[x][i] += error * 3;
                        next[x + 1][i] += error * 5;
                        next[x + 2][i] += error;
                    }
                }
            }
            if dither == "floyd_steinberg" {
                std::mem::swap(&mut current, &mut next);
                next.fill([0; 3]);
            }
        }
        Ok(out)
    }
}

// GIF 的帧延迟以 10 ms 为单位，分别对累计边界取整，避免 15/24/30 fps 逐帧漂移。
fn boundary(index: usize, count: usize, fps: u64, total_cs: u64) -> u64 {
    if index == count {
        total_cs
    } else {
        // 不少播放器会把 1 cs 当作 10 cs；仅极短单帧片段无法避免。
        ((index as u64 * 100 + fps / 2) / fps).min(total_cs.saturating_sub(2))
    }
}

struct Pending(PathBuf);

impl Pending {
    fn publish(mut self, dest: &Path, overwrite: bool) -> Result<(), String> {
        if overwrite {
            fs::rename(&self.0, dest).map_err(io_error)?;
        } else {
            // 同目录改名并排他创建目标，兼容不支持硬链接的移动磁盘。
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Storage::FileSystem::MoveFileW;
            let wide = |path: &Path| {
                path.as_os_str()
                    .encode_wide()
                    .chain([0])
                    .collect::<Vec<_>>()
            };
            let (src, dst) = (wide(&self.0), wide(dest));
            if dst[..dst.len() - 1].contains(&0) {
                return Err("GIF 输出路径无效".into());
            }
            // 两个路径的缓冲区均以 NUL 结尾，并存活至调用返回。
            if unsafe { MoveFileW(src.as_ptr(), dst.as_ptr()) } == 0 {
                return Err(io_error(std::io::Error::last_os_error()));
            }
        }
        self.0.clear();
        Ok(())
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

fn io_error(e: std::io::Error) -> String {
    format!("保存 GIF 失败：{e}")
}
fn gif_error(e: gif::EncodingError) -> String {
    format!("编码 GIF 失败：{e}")
}

pub(super) fn convert(
    input: &Path,
    output: &Path,
    opts: &Mp4ToGifOptions,
    meta: &VideoMeta,
    cancel: Option<&AtomicBool>,
    progress: &mut impl FnMut(u64, u64, &str),
) -> Result<Option<GifResult>, String> {
    check(cancel)?;
    // 两次打开解码器期间，禁止源文件被并发写入或替换。
    let mut open = File::options();
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(
        &mut open,
        windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ,
    );
    let _source = open
        .read(true)
        .open(input)
        .map_err(|e| format!("打开视频失败：{e}"))?;
    encode(output, opts, meta, cancel, progress, |end, visit| {
        winframes::decode_with_preroll(input, opts.start_sec, end, cancel, visit)
    })
}

fn encode(
    output: &Path,
    opts: &Mp4ToGifOptions,
    meta: &VideoMeta,
    cancel: Option<&AtomicBool>,
    progress: &mut impl FnMut(u64, u64, &str),
    mut decode: impl FnMut(f64, &mut Visit<'_>) -> Result<bool, String>,
) -> Result<Option<GifResult>, String> {
    check(cancel)?;
    let fps = u64::from(opts.fps);
    let micros = |s: f64| (s * SECOND as f64).round() as u64;
    let start = micros(opts.start_sec);
    let available = meta.duration_ms.saturating_mul(1000).saturating_sub(start);
    let known = meta.duration_ms != 0;
    let mut limit =
        opts.duration_sec
            .map(micros)
            .unwrap_or(if known { available } else { MAX_DURATION_US });
    if known {
        limit = limit.min(available);
    }
    let frame_count = |duration: u64| ((duration * fps + SECOND / 2) / SECOND).max(1) as usize;
    if limit == 0
        || limit > MAX_DURATION_US
        || (known || opts.duration_sec.is_some())
            && (limit * fps).div_ceil(SECOND) > GIF_MAX_FRAMES as u64
    {
        return Err("GIF 转换区间无效或超过帧数、时长限制".into());
    }
    let end = start + limit;
    let decode_end = if known {
        end as f64 / SECOND as f64
    } else {
        0.0
    };
    let max_frames = frame_count(limit).min(GIF_MAX_FRAMES);
    let mut hist = Histogram {
        bins: vec![Bucket::default(); BINS],
        previous: Vec::new(),
    };
    let mut times = Vec::with_capacity(max_frames);
    let mut canvas: Option<Canvas> = None;
    let mut pending = Vec::new();
    let mut last = None;
    let mut interval = 0;
    let mut reached_end = false;
    let total_ms = if known { limit.div_ceil(1000) } else { 0 };
    progress(0, total_ms, "正在分析 GIF 调色板 …");
    check(cancel)?;
    // 上一帧在 [上一 PTS, 本 PTS) 内可见。只保存至多 1500 个目标采样点。
    let supported = decode(decode_end, &mut |pts, w, h, rgb| {
        check(cancel)?;
        let size = Canvas::new(w, h, rgb.len(), opts.width)?;
        if let Some(prev) = last {
            if pts <= prev || canvas != Some(size) {
                return Err("视频时间戳倒退或画面尺寸变化".into());
            }
            interval = pts - prev;
            let before = times.len();
            while times.len() < max_frames
                && start + (times.len() as u64 * SECOND + fps / 2) / fps < pts
            {
                times.push(prev);
            }
            if times.len() != before {
                hist.add(&size.scale(&pending)?, cancel)?;
                let done = (pts.saturating_sub(start) / 2000).min(total_ms / 2);
                progress(done, total_ms, "正在分析 GIF 调色板 …");
                check(cancel)?;
            }
        }
        if pts >= end {
            if !known && opts.duration_sec.is_none() {
                return Err("视频超过 GIF 时长上限".into());
            }
            reached_end = true;
            return Ok(false);
        }
        pending.clear();
        pending.extend_from_slice(rgb);
        canvas = Some(size);
        last = Some(pts);
        Ok(true)
    })?;
    check(cancel)?;
    if !supported && canvas.is_none() {
        return Ok(None);
    }
    if !supported {
        return Err(CHANGED.into());
    }
    let (Some(size), Some(last)) = (canvas, last) else {
        return Err("所选区间没有视频帧".into());
    };
    let duration = if known || reached_end {
        limit
    } else {
        // 容器没有时长时才估计末帧。优先取最近的真实帧间隔。
        let tail = if interval != 0 {
            interval
        } else if meta.fps.is_finite() && meta.fps > 0.0 {
            micros(1.0 / meta.fps)
        } else {
            SECOND / fps
        };
        let estimated = last.saturating_add(tail).saturating_sub(start);
        if opts.duration_sec.is_some() {
            estimated.min(limit)
        } else {
            estimated
        }
    };
    if duration == 0
        || duration > MAX_DURATION_US
        || (duration * fps).div_ceil(SECOND) > GIF_MAX_FRAMES as u64
    {
        return Err("实际 GIF 时长或帧数超限，或区间内没有画面".into());
    }
    let count = frame_count(duration);
    if times.len() < count {
        hist.add(&size.scale(&pending)?, cancel)?;
    }
    times.resize(count, last);
    drop(pending);
    let total_cs = ((duration + 5000) / 10_000).max(1);
    let total_ms = duration.div_ceil(1000);
    progress(total_ms / 2, total_ms, "正在生成 GIF 调色板 …");
    check(cancel)?;
    let mut palette = hist.palette(opts.colors as usize, cancel)?;

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dest = std::path::absolute(output).map_err(io_error)?;
    fs::create_dir_all(dest.parent().ok_or("GIF 输出目录无效")?).map_err(io_error)?;
    let path = dest.with_file_name(format!(
        ".vdl-gif-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let file = File::create_new(&path).map_err(io_error)?;
    let temp = Pending(path);
    let mut encoder = Encoder::new(
        BufWriter::new(file),
        size.width,
        size.height,
        palette.colors.as_flattened(),
    )
    .map_err(gif_error)?;
    match opts.loop_count {
        -1 => (),
        0 => encoder.set_repeat(Repeat::Infinite).map_err(gif_error)?,
        n => encoder
            .set_repeat(Repeat::Finite(n as u16))
            .map_err(gif_error)?,
    }
    let mut written = 0;
    let mut elapsed = 0;
    let dither = opts.dither.trim().to_ascii_lowercase();
    let ok = decode(decode_end, &mut |pts, w, h, rgb| {
        check(cancel)?;
        if written >= count
            || pts > times[written]
            || Canvas::new(w, h, rgb.len(), opts.width)? != size
        {
            return Err(CHANGED.into());
        }
        if pts < times[written] {
            return Ok(true);
        }
        let pixels = palette.map(&size.scale(rgb)?, size.width.into(), &dither, cancel)?;
        let mut frame = Frame {
            width: size.width,
            height: size.height,
            buffer: Cow::Borrowed(&pixels),
            ..Frame::default()
        };
        while written < count && times[written] == pts {
            check(cancel)?;
            let next = boundary(written + 1, count, fps, total_cs);
            frame.delay = (next - elapsed) as u16;
            encoder.write_frame(&frame).map_err(gif_error)?;
            elapsed = next;
            written += 1;
            let done = total_ms / 2 + (total_ms - total_ms / 2) * written as u64 / count as u64;
            progress(done, total_ms, "正在生成 GIF …");
            // 低帧率/VFR 视频同一帧可覆盖多个采样点，保留画布并仅重画首个像素。
            frame.width = 1;
            frame.height = 1;
            frame.buffer = Cow::Borrowed(&pixels[..1]);
        }
        Ok(written < count)
    })?;
    check(cancel)?;
    if !ok || written != count || elapsed != total_cs {
        return Err(CHANGED.into());
    }
    let mut writer = encoder.into_inner().map_err(io_error)?;
    writer.flush().map_err(io_error)?;
    writer.get_ref().sync_all().map_err(io_error)?;
    let size_bytes = writer.get_ref().metadata().map_err(io_error)?.len();
    drop(writer);
    progress(total_ms, total_ms, "编码完成，正在保存 …");
    check(cancel)?;
    temp.publish(&dest, opts.overwrite)?;
    Ok(Some(GifResult {
        output: output.to_string_lossy().into_owned(),
        frames: written,
        duration_ms: elapsed * 10,
        width: size.width.into(),
        height: size.height.into(),
        size_bytes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(case: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("_tmp_vdl_gif_{case}_{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir.join("result.gif"))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
            let _ = fs::remove_dir(self.0.parent().unwrap());
        }
    }

    fn colors(_: f64, visit: &mut Visit<'_>) -> Result<bool, String> {
        for (pts, color) in [
            (0, [255, 0, 0]),
            (120_000, [0, 255, 0]),
            (460_000, [0, 0, 255]),
        ] {
            if !visit(pts, 8, 4, &color.repeat(32))? {
                break;
            }
        }
        Ok(true)
    }

    #[test]
    fn vfr_preroll_scale_duration_palette_and_repeat() {
        let out = Fixture::new("vfr");
        let meta = VideoMeta {
            duration_ms: 700,
            ..Default::default()
        };
        for (dither, loops, repeat) in [
            ("none", -1, Repeat::Finite(0)),
            ("bayer", 0, Repeat::Infinite),
            (" Floyd_Steinberg ", 3, Repeat::Finite(3)),
        ] {
            let opts = Mp4ToGifOptions {
                start_sec: 0.05,
                duration_sec: Some(0.9),
                fps: 10,
                width: Some(16),
                colors: 3,
                dither: dither.into(),
                loop_count: loops,
                overwrite: true,
            };
            let mut previous = 0;
            let result = encode(
                &out.0,
                &opts,
                &meta,
                None,
                &mut |done, total, _| {
                    assert!(previous <= done && done <= total);
                    previous = done;
                },
                colors,
            )
            .unwrap()
            .unwrap();
            assert_eq!((result.frames, result.duration_ms, previous), (7, 650, 650));
            assert_eq!((result.width, result.height), (16, 8));
            assert_eq!(result.size_bytes, out.0.metadata().unwrap().len());
            let mut reader = gif::Decoder::new(File::open(&out.0).unwrap()).unwrap();
            assert_eq!(
                (reader.width(), reader.height(), reader.repeat()),
                (16, 8, repeat)
            );
            let table = reader.global_palette().unwrap().to_vec();
            let mut actual = Vec::new();
            let mut delays = Vec::new();
            while let Some(frame) = reader.read_next_frame().unwrap() {
                assert!(frame.palette.is_none() && frame.buffer.iter().all(|&i| i < 3));
                let offset = 3 * frame.buffer[0] as usize;
                actual.push(&table[offset..offset + 3]);
                delays.push(frame.delay);
            }
            assert_eq!(delays, [10, 10, 10, 10, 10, 10, 5]);
            let [r, g, b] = [[255, 0, 0], [0, 255, 0], [0, 0, 255]];
            assert_eq!(actual, [&r, &g, &g, &g, &g, &b, &b]);
        }
    }

    #[test]
    fn short_unknown_fractional_and_maximum_duration() {
        let out = Fixture::new("time");
        for (ms, fps, count, expected) in [
            (1, 15, 1, 10),
            (23, 15, 1, 20),
            (0, 25, 1, 40),
            (1010, 24, 24, 1010),
            (50_000, 30, GIF_MAX_FRAMES, 50_000),
            (300_000, 1, 300, 300_000),
        ] {
            let meta = VideoMeta {
                duration_ms: ms,
                fps: 25.0,
                ..Default::default()
            };
            let opts = Mp4ToGifOptions {
                fps,
                width: None,
                overwrite: true,
                ..Default::default()
            };
            let result = encode(&out.0, &opts, &meta, None, &mut |_, _, _| {}, |_, visit| {
                visit(0, 2, 1, &[17; 6])?;
                Ok(true)
            })
            .unwrap()
            .unwrap();
            assert_eq!(
                (result.frames, result.duration_ms, result.width),
                (count, expected, 2)
            );
            let mut reader = gif::Decoder::new(File::open(&out.0).unwrap()).unwrap();
            let (mut frames, mut end) = (0, 0);
            while let Some(frame) = reader.read_next_frame().unwrap() {
                assert!(frame.delay > 0);
                frames += 1;
                end += u64::from(frame.delay) * 10;
            }
            assert_eq!((frames, end), (count, expected));
        }
    }

    #[test]
    fn color_limit_and_dithers_are_effective() {
        let mut hist = Histogram {
            bins: vec![Bucket::default(); BINS],
            previous: Vec::new(),
        };
        let gradient: Vec<_> = (0..=255).flat_map(|x| [x; 3]).collect();
        hist.add(&gradient, None).unwrap();
        let mut palette = hist.palette(2, None).unwrap();
        assert_eq!(palette.colors.len(), 2);
        let mut map = |mode| palette.map(&[127; 16 * 16 * 3], 16, mode, None).unwrap();
        let plain = map("none");
        let bayer = map("bayer");
        let floyd = map("floyd_steinberg");
        assert!(plain.iter().all(|&i| i == plain[0]));
        assert_ne!(plain, bayer);
        assert_ne!(bayer, floyd);
        assert_ne!(plain, floyd);
    }

    #[test]
    fn cancellation_second_pass_failure_and_publish_race_keep_existing_output() {
        let out = Fixture::new("preserve");
        let meta = VideoMeta {
            duration_ms: 700,
            ..Default::default()
        };
        let mut opts = Mp4ToGifOptions {
            width: None,
            overwrite: true,
            ..Default::default()
        };
        fs::write(&out.0, b"original").unwrap();
        let preserved = || {
            assert_eq!(fs::read(&out.0).unwrap(), b"original");
            assert_eq!(fs::read_dir(out.0.parent().unwrap()).unwrap().count(), 1);
        };
        for phase in ["正在分析 GIF 调色板", "正在生成 GIF …", "编码完成"] {
            let cancel = AtomicBool::new(false);
            let err = encode(
                &out.0,
                &opts,
                &meta,
                Some(&cancel),
                &mut |_, _, msg| {
                    if msg.starts_with(phase) {
                        cancel.store(true, Ordering::Relaxed);
                    }
                },
                colors,
            )
            .unwrap_err();
            assert!(err.contains("取消"));
            preserved();
        }
        let mut passes = 0;
        let err = encode(
            &out.0,
            &opts,
            &meta,
            None,
            &mut |_, _, _| {},
            |end, visit| {
                passes += 1;
                if passes == 1 {
                    colors(end, visit)
                } else {
                    Ok(false)
                }
            },
        )
        .unwrap_err();
        assert_eq!(err, CHANGED);
        preserved();
        opts.overwrite = false;
        assert!(encode(&out.0, &opts, &meta, None, &mut |_, _, _| {}, colors).is_err());
        preserved();
        let fresh = Fixture::new("fresh");
        assert!(
            encode(&fresh.0, &opts, &meta, None, &mut |_, _, _| {}, colors)
                .unwrap()
                .is_some()
        );
        assert!(fresh.0.is_file());
    }

    #[test]
    fn only_initial_unsupported_decode_returns_none() {
        let out = Fixture::new("invalid");
        let opts = Mp4ToGifOptions {
            width: None,
            fps: 30,
            ..Default::default()
        };
        for duration_ms in [50_001, 300_001, u64::MAX] {
            let meta = VideoMeta {
                duration_ms,
                ..Default::default()
            };
            assert!(encode(
                &out.0,
                &opts,
                &meta,
                None,
                &mut |_, _, _| {},
                |_, _| unreachable!()
            )
            .is_err());
        }
        let meta = VideoMeta::default();
        assert!(
            encode(&out.0, &opts, &meta, None, &mut |_, _, _| {}, |_, _| Ok(
                false
            ))
            .unwrap()
            .is_none()
        );
        for kind in 0..6 {
            let result = encode(&out.0, &opts, &meta, None, &mut |_, _, _| {}, |_, visit| {
                match kind {
                    0 => return Ok(true),
                    1 => {
                        visit(0, u32::MAX, u32::MAX, &[])?;
                    }
                    2 => {
                        visit(0, 2, 2, &[0; 11])?;
                    }
                    3 => {
                        visit(100, 1, 1, &[0; 3])?;
                        visit(0, 1, 1, &[0; 3])?;
                    }
                    4 => {
                        visit(0, 1, 1, &[0; 3])?;
                        visit(MAX_DURATION_US, 1, 1, &[0; 3])?;
                    }
                    _ => {
                        visit(0, 1, 1, &[0; 3])?;
                        return Ok(false);
                    }
                }
                Ok(true)
            });
            assert!(result.is_err());
        }
        assert!(Canvas::new(1, 8192, 3 * 8192, Some(1920)).is_err());
        assert_eq!(fs::read_dir(out.0.parent().unwrap()).unwrap().count(), 0);
    }
}
