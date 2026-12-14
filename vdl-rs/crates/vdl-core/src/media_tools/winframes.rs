//! 本地文件由 Media Foundation 逐帧解码，导出的像素按显示方向排列。
use super::{check_cancel, RawFramesOptions, RawFramesResult, VideoMeta};
use image::codecs::{bmp::BmpEncoder, jpeg::JpegEncoder, png, tiff::TiffEncoder};
use image::{ExtendedColorType, ImageEncoder};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;
use windows::core::{Error as WinError, Result as WinResult, GUID, HSTRING};
use windows::Win32::Foundation::{E_POINTER, REGDB_E_CLASSNOTREG, RPC_E_CHANGED_MODE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, StructuredStorage::PROPVARIANT, COINIT_MULTITHREADED,
};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const MAX_IMAGES: usize = 100_000;
const IMAGE_LIMIT: &str = "单次导出不能超过 100000 张图片";
const NO_FRAMES: &str = "所选时间段内没有可解码的视频帧";

fn mf_error(e: WinError) -> String {
    format!("Windows 视频读取失败：{e}")
}

// 区分容器或输出格式不受支持和开始解码后的错误。
fn supported<T>(result: WinResult<T>) -> Result<Option<T>, String> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e)
            if matches!(
                e.code(),
                MF_E_UNSUPPORTED_BYTESTREAM_TYPE
                    | MF_E_UNSUPPORTED_FORMAT
                    | MF_E_INVALIDMEDIATYPE
                    | MF_E_TOPO_CODEC_NOT_FOUND
                    | MF_E_TOPO_CANNOT_CONNECT
                    | MF_E_TOPO_UNSUPPORTED
                    | MF_E_TRANSFORM_NOT_POSSIBLE_FOR_CURRENT_MEDIATYPE_COMBINATION
                    | REGDB_E_CLASSNOTREG
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(mf_error(e)),
    }
}

// 保持当前工作线程的 COM 初始化计数平衡，先释放 Reader 再关闭 MF。
struct Runtime {
    owns_com: bool,
    started: bool,
}

impl Runtime {
    fn start() -> WinResult<Self> {
        unsafe {
            let status = CoInitializeEx(None, COINIT_MULTITHREADED);
            if status != RPC_E_CHANGED_MODE {
                status.ok()?;
            }
            let mut runtime = Self {
                owns_com: status.is_ok(),
                started: false,
            };
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)?;
            runtime.started = true;
            Ok(runtime)
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            if self.started {
                let _ = MFShutdown();
            }
            if self.owns_com {
                CoUninitialize();
            }
        }
    }
}

fn dimensions(ty: &IMFMediaType) -> Result<(u32, u32), String> {
    let size = unsafe { ty.GetUINT64(&MF_MT_FRAME_SIZE) }.map_err(mf_error)?;
    check_size((size >> 32) as u32, size as u32)
}

fn check_size(w: u32, h: u32) -> Result<(u32, u32), String> {
    if w == 0 || h == 0 || w > 8192 || h > 8192 || w * h > 8192 * 4320 {
        return Err(format!("视频尺寸无效或超出解码上限：{w}×{h}"));
    }
    Ok((w, h))
}

fn local_path(input: &Path) -> Result<PathBuf, String> {
    let path = std::path::absolute(input).map_err(|e| e.to_string())?;
    let mut parts = path.components();
    if !matches!(parts.next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        || parts.any(|p| p.as_os_str().as_encoded_bytes().contains(&b':'))
    {
        return Err("只支持本地磁盘视频文件".into());
    }
    Ok(path)
}

// 部分系统解码器会把截断的 mdat 当成正常 EOF。先跳过媒体数据核对顶层长度。
fn validate_input(path: &Path, cancel: Option<&AtomicBool>) -> Result<(), String> {
    let mut file = File::open(path).map_err(|e| format!("打开视频失败：{e}"))?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    let mut first = [0; 8];
    if !meta.is_file() || file.read_exact(&mut first).is_err() {
        return Err("视频为空或文件头不完整".into());
    }
    if matches!(&first[4..], b"ftyp" | b"moov" | b"mdat" | b"styp") {
        let mut pos = 0;
        for _ in 0..100_000 {
            check_cancel(cancel)?;
            let (_, span) =
                super::isomux::header(&mut file, pos, meta.len()).map_err(|e| e.to_string())?;
            pos = span.end;
            if pos == meta.len() {
                return Ok(());
            }
        }
        return Err("视频分片数超出上限".into());
    }
    Ok(())
}

struct Reader {
    raw: IMFSourceReader,
    native: IMFMediaType,
    _runtime: Runtime,
}

impl Reader {
    fn open(input: &Path, cancel: Option<&AtomicBool>) -> Result<Option<Self>, String> {
        check_cancel(cancel)?;
        let path = local_path(input)?;
        validate_input(&path, cancel)?;
        let Some(reader) = supported(Self::source(&path))? else {
            return Ok(None);
        };
        dimensions(&reader.native)?;
        Ok(Some(reader))
    }

    fn source(path: &Path) -> WinResult<Self> {
        let runtime = Runtime::start()?;
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.ok_or_else(|| WinError::from_hresult(E_POINTER))?;
            // 高级视频处理会重采样为恒定帧率，导致可变帧率源插帧、丢帧。
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            let stream = MFCreateFile(
                MF_ACCESSMODE_READ,
                MF_OPENMODE_FAIL_IF_NOT_EXIST,
                MF_FILEFLAGS_NONE,
                &HSTRING::from(path),
            )?;
            let raw = MFCreateSourceReaderFromByteStream(&stream, &attrs)?;
            raw.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            raw.SetStreamSelection(VIDEO, true)?;
            let native = raw.GetNativeMediaType(VIDEO, 0)?;
            Ok(Self {
                raw,
                native,
                _runtime: runtime,
            })
        }
    }

    fn rgb32(&self) -> WinResult<()> {
        unsafe {
            let ty = MFCreateMediaType()?;
            ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            ty.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            self.raw.SetCurrentMediaType(VIDEO, None, &ty)
        }
    }

    fn next(&self, cancel: Option<&AtomicBool>) -> Result<Option<(i64, IMFSample, bool)>, String> {
        let mut changed = false;
        for _ in 0..4096 {
            check_cancel(cancel)?;
            let (mut flags, mut time, mut sample) = (0, 0, None);
            unsafe {
                self.raw.ReadSample(
                    VIDEO,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut time),
                    Some(&mut sample),
                )
            }
            .map_err(mf_error)?;
            check_cancel(cancel)?;
            if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                return Err("视频流解码失败".into());
            }
            changed |= flags
                & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0
                    | MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED.0) as u32
                != 0;
            if let Some(frame) = sample {
                if unsafe { frame.GetUINT32(&MFSampleExtension_FrameCorruption) }.unwrap_or(0) != 0
                {
                    return Err("检测到损坏的视频帧".into());
                }
                return Ok(Some((time, frame, changed)));
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Ok(None);
            }
        }
        Err("连续读取不到有效视频帧".into())
    }
}

pub(super) fn probe(input: &Path) -> Result<Option<VideoMeta>, String> {
    let Some(reader) = Reader::open(input, None)? else {
        return Ok(None);
    };
    let (cols, rows) = dimensions(&reader.native)?;
    let (_, _, width, height) = visible_area(&reader.native, cols, rows)?;
    let rate = unsafe { reader.native.GetUINT64(&MF_MT_FRAME_RATE) }.unwrap_or(0);
    let duration = unsafe {
        reader
            .raw
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
    }
    .and_then(|v| u64::try_from(&v))
    .unwrap_or(0);
    Ok(Some(VideoMeta {
        width,
        height,
        nb_frames: 0,
        duration_ms: duration.saturating_add(5_000) / 10_000,
        fps: if rate as u32 == 0 {
            0.0
        } else {
            (rate >> 32) as f64 / rate as u32 as f64
        },
    }))
}

// 解码表面可能按宏块对齐。MFVideoArea 含两个 16.16 偏移和两个有符号尺寸。
fn visible_area(ty: &IMFMediaType, cols: u32, rows: u32) -> Result<(u32, u32, u32, u32), String> {
    for key in [MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_GEOMETRIC_APERTURE] {
        let mut bytes = [0; 16];
        let mut len = 0;
        match unsafe { ty.GetBlob(&key, &mut bytes, Some(&mut len)) } {
            Err(e) if e.code() == MF_E_ATTRIBUTENOTFOUND => continue,
            Err(e) => return Err(mf_error(e)),
            Ok(()) => {}
        }
        let field = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
        if len != 16 || field(0) as u16 != 0 || field(4) as u16 != 0 {
            return Err("视频可见区域无效或含非整数偏移".into());
        }
        let (left, top) = (field(0) >> 16, field(4) >> 16);
        let (width, height) = check_size(field(8), field(12))?;
        if left + width > cols || top + height > rows {
            return Err("视频可见区域越界".into());
        }
        return Ok((left, top, width, height));
    }
    Ok((0, 0, cols, rows))
}

#[derive(Clone, Copy)]
struct Layout {
    width: u32,
    height: u32,
    left: u32,
    top: u32,
    rows: u32,
    stride: i32,
    rotation: u32,
}

impl Layout {
    fn current(reader: &Reader) -> Result<Self, String> {
        let ty = unsafe { reader.raw.GetCurrentMediaType(VIDEO) }.map_err(mf_error)?;
        if unsafe { ty.GetGUID(&MF_MT_SUBTYPE) }.map_err(mf_error)? != MFVideoFormat_RGB32 {
            return Err("解码中的像素格式发生变化".into());
        }
        let (cols, rows) = dimensions(&ty)?;
        let stride = unsafe { ty.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .map(|v| v as i32)
            .or_else(|_| unsafe { MFGetStrideForBitmapInfoHeader(MFVideoFormat_RGB32.data1, cols) })
            .map_err(mf_error)?;
        let rotation = unsafe {
            ty.GetUINT32(&MF_MT_VIDEO_ROTATION)
                .or_else(|_| reader.native.GetUINT32(&MF_MT_VIDEO_ROTATION))
        }
        .unwrap_or(0);
        let (left, top, width, height) = visible_area(&ty, cols, rows)?;
        if stride.unsigned_abs() < cols * 4 || !matches!(rotation, 0 | 90 | 180 | 270) {
            return Err("视频旋转角度或行距非法".into());
        }
        Ok(Self {
            width,
            height,
            left,
            top,
            rows,
            stride,
            rotation,
        })
    }

    fn rgb(self, bytes: &[u8], dest: &mut Vec<u8>) -> Result<(u32, u32), String> {
        let pitch = self.stride.unsigned_abs() as usize;
        let (w, h) = (self.width as usize, self.height as usize);
        if pitch
            .checked_mul(self.rows as usize)
            .is_none_or(|n| n > bytes.len())
        {
            return Err("视频帧缓冲区长度不足".into());
        }
        let len = w * h * 3;
        dest.try_reserve_exact(len.saturating_sub(dest.len()))
            .map_err(|_| "RGB 帧内存不足")?;
        dest.resize(len, 0);
        for y in 0..h {
            let row = self.top as usize + y;
            let row = if self.stride < 0 {
                self.rows as usize - 1 - row
            } else {
                row
            };
            let begin = row * pitch + self.left as usize * 4;
            let pixels = bytes[begin..begin + w * 4].chunks_exact(4);
            if self.rotation == 0 {
                let out = &mut dest[y * w * 3..(y + 1) * w * 3];
                for (bgr, rgb) in pixels.zip(out.chunks_exact_mut(3)) {
                    rgb.copy_from_slice(&[bgr[2], bgr[1], bgr[0]]);
                }
            } else {
                for (x, bgr) in pixels.enumerate() {
                    let i = 3 * match self.rotation {
                        90 => x * h + (h - 1 - y),
                        180 => w * h - 1 - (y * w + x),
                        _ => (w - 1 - x) * h + y,
                    };
                    dest[i..i + 3].copy_from_slice(&[bgr[2], bgr[1], bgr[0]]);
                }
            }
        }
        Ok(if self.rotation % 180 == 0 {
            (self.width, self.height)
        } else {
            (self.height, self.width)
        })
    }
}

struct Frame {
    pts_us: u64,
    sample: IMFSample,
    layout: Layout,
}

impl Frame {
    fn rgb(&self, rgb: &mut Vec<u8>) -> Result<(u32, u32), String> {
        let buffer = unsafe { self.sample.ConvertToContiguousBuffer() }.map_err(mf_error)?;
        let (mut ptr, mut capacity, mut len) = (std::ptr::null_mut(), 0, 0);
        unsafe { buffer.Lock(&mut ptr, Some(&mut capacity), Some(&mut len)) }.map_err(mf_error)?;
        let pixels = if ptr.is_null() || len > capacity || len as usize > isize::MAX as usize {
            Err("无效的视频帧缓冲区".into())
        } else {
            // Lock 保证解锁前 ptr 指向 len 个连续有效字节，转换后立即释放锁，不向外传递指针。
            let data = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
            self.layout.rgb(data, rgb)
        };
        unsafe { buffer.Unlock() }.map_err(mf_error)?;
        pixels
    }
}

fn packed(
    mut visit: impl FnMut(u64, u32, u32, &[u8]) -> Result<bool, String>,
) -> impl FnMut(Frame) -> Result<bool, String> {
    let mut rgb = Vec::new();
    move |frame| {
        let (w, h) = frame.rgb(&mut rgb)?;
        visit(frame.pts_us, w, h, &rgb)
    }
}

fn micros(sec: f64) -> Result<u64, String> {
    if !(0.0..i64::MAX as f64 / 10_000_000.0).contains(&sec) {
        return Err("视频时间超出有效范围".into());
    }
    Ok((sec * 1_000_000.0).round() as u64)
}

fn timestamp(raw: i64, origin: i64) -> Result<u64, String> {
    let delta = raw
        .checked_sub(origin)
        .filter(|n| *n >= 0)
        .ok_or("视频时间戳无效")?;
    Ok((delta as u64 + 5) / 10)
}

pub(super) fn decode(
    input: &Path,
    start_sec: f64,
    end_sec: f64,
    cancel: Option<&AtomicBool>,
    visit: impl FnMut(u64, u32, u32, &[u8]) -> Result<bool, String>,
) -> Result<bool, String> {
    read_range(input, start_sec, end_sec, cancel, false, packed(visit))
}

/// GIF 的区间起点可能落在两帧之间，此时先给出当时仍在显示的上一帧。
pub(super) fn decode_with_preroll(
    input: &Path,
    start_sec: f64,
    end_sec: f64,
    cancel: Option<&AtomicBool>,
    visit: impl FnMut(u64, u32, u32, &[u8]) -> Result<bool, String>,
) -> Result<bool, String> {
    read_range(input, start_sec, end_sec, cancel, true, packed(visit))
}

fn read_range(
    input: &Path,
    start_sec: f64,
    end_sec: f64,
    cancel: Option<&AtomicBool>,
    preroll: bool,
    mut visit: impl FnMut(Frame) -> Result<bool, String>,
) -> Result<bool, String> {
    let start = micros(start_sec)?;
    let end = if end_sec == 0.0 {
        u64::MAX
    } else {
        micros(end_sec)?
    };
    if end <= start {
        return Err("结束时间必须晚于开始时间".into());
    }
    let Some(reader) = Reader::open(input, cancel)? else {
        return Ok(false);
    };
    if supported(reader.rgb32())?.is_none() {
        return Ok(false);
    }
    let (mut origin, mut current, mut previous) = (None, None, None::<Frame>);
    let mut last = None;
    let mut delivered = false;
    while let Some((raw, sample, changed)) = reader.next(cancel)? {
        let layout = match current {
            Some(layout) if !changed => layout,
            _ => *current.insert(Layout::current(&reader)?),
        };
        // 带 B 帧的 MP4 在 MF 中常有非零首个 PTS。先读首帧，再按同一时间基寻址。
        let first = origin.is_none();
        let base = *origin.get_or_insert(raw);
        if first && start > 2_000_000 {
            let seek = raw
                .checked_add(((start - 1_000_000) * 10) as i64)
                .ok_or("定位时间溢出")?;
            if unsafe {
                reader
                    .raw
                    .SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(seek))
            }
            .is_ok()
            {
                continue;
            }
        }
        let pts_us = timestamp(raw, base)?;
        if last.is_some_and(|n| n >= pts_us) {
            return Err("视频帧时间戳未递增".into());
        }
        last = Some(pts_us);
        let frame = Frame {
            pts_us,
            sample,
            layout,
        };
        if pts_us < start {
            if preroll {
                previous = Some(frame);
            }
            continue;
        }
        if let Some(prev) = previous.take().filter(|_| pts_us > start) {
            delivered = true;
            if !visit(prev)? {
                break;
            }
            check_cancel(cancel)?;
        }
        if pts_us >= end {
            break;
        }
        delivered = true;
        if !visit(frame)? {
            break;
        }
    }
    if let Some(prev) = previous {
        let duration = unsafe { prev.sample.GetSampleDuration() }
            .unwrap_or(0)
            .max(0) as u64;
        if duration == 0 || prev.pts_us + (duration + 5) / 10 > start {
            visit(prev)?;
            delivered = true;
        }
    }
    check_cancel(cancel)?;
    if !delivered {
        return Err(NO_FRAMES.into());
    }
    Ok(true)
}

fn format_ext(text: &str) -> Result<String, String> {
    let ext = text.trim().trim_start_matches('.').to_ascii_lowercase();
    match ext.as_str() {
        "png" | "bmp" | "tif" | "tiff" | "jpg" | "jpeg" => Ok(ext),
        _ => Err(format!("不支持的图片格式：{text}")),
    }
}

fn write_image(file: File, ext: &str, level: u8, w: u32, h: u32, rgb: &[u8]) -> Result<(), String> {
    let mut out = BufWriter::new(file);
    let color = ExtendedColorType::Rgb8;
    match ext {
        "png" => png::PngEncoder::new_with_quality(
            &mut out,
            png::CompressionType::Level(level.min(9)),
            png::FilterType::Adaptive,
        )
        .write_image(rgb, w, h, color),
        "bmp" => BmpEncoder::new(&mut out).write_image(rgb, w, h, color),
        "tif" | "tiff" => TiffEncoder::new(&mut out).write_image(rgb, w, h, color),
        "jpg" | "jpeg" => JpegEncoder::new_with_quality(&mut out, 92).write_image(rgb, w, h, color),
        _ => return Err("无效的图片格式".into()),
    }
    .map_err(|e| format!("图像编码失败：{e}"))?;
    out.flush().map_err(|e| format!("写入图片失败：{e}"))
}

// 全部图片先写入同卷独立目录。成功后按文件替换，失败则逆序恢复旧文件。
#[derive(Default)]
struct Batch {
    temp: Option<PathBuf>,
    files: Vec<PathBuf>,
}

impl Drop for Batch {
    fn drop(&mut self) {
        if let Some(temp) = &self.temp {
            let _ = fs::remove_dir_all(temp);
        }
    }
}

impl Batch {
    fn stage(
        &mut self,
        target: PathBuf,
        w: u32,
        h: u32,
        rgb: &[u8],
        ext: &str,
        level: u8,
    ) -> Result<(), String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let i = self.files.len();
        if i >= MAX_IMAGES {
            return Err(IMAGE_LIMIT.into());
        }
        if self.temp.is_none() {
            let dir = target.parent().ok_or("缺少输出目录")?;
            fs::create_dir_all(dir).map_err(|e| format!("创建输出目录失败：{e}"))?;
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let stage = dir.join(format!(".vdl-frames-{}-{id}", std::process::id()));
            fs::create_dir(&stage).map_err(|e| format!("创建图片暂存目录失败：{e}"))?;
            self.temp = Some(stage);
        }
        let dir = self.temp.as_ref().unwrap();
        if super::webp::disk_budget(dir)? < rgb.len() as u64 {
            return Err("输出磁盘空间不足".into());
        }
        let file =
            File::create_new(dir.join(i.to_string())).map_err(|e| format!("创建图片失败：{e}"))?;
        write_image(file, ext, level, w, h, rgb)?;
        self.files.push(target);
        Ok(())
    }

    fn publish(&mut self, input: &Path, cancel: Option<&AtomicBool>) -> Result<(), String> {
        let dir = self.temp.as_ref().ok_or(NO_FRAMES)?;
        let mut done = 0;
        let result = (|| {
            for (i, target) in self.files.iter().enumerate() {
                check_cancel(cancel)?;
                if target.try_exists().map_err(|e| e.to_string())? {
                    if !target.is_file()
                        || target.is_symlink()
                        || super::same_canonical_path(input, target)
                        || target
                            .metadata()
                            .map_err(|e| e.to_string())?
                            .permissions()
                            .readonly()
                    {
                        return Err(format!("不能替换输出文件：{}", target.display()));
                    }
                    let old = dir.join(format!("old-{i}"));
                    fs::hard_link(target, &old)
                        .or_else(|_| fs::copy(target, &old).map(|_| ()))
                        .map_err(|e| format!("保留原有图片失败：{e}"))?;
                }
                fs::rename(dir.join(i.to_string()), target)
                    .map_err(|e| format!("保存图片失败：{e}"))?;
                done += 1;
            }
            check_cancel(cancel)
        })();
        if let Err(e) = result {
            let mut failed = false;
            for i in (0..done).rev() {
                let old = dir.join(format!("old-{i}"));
                let target = &self.files[i];
                let restored = match old.try_exists() {
                    Ok(true) => fs::rename(old, target),
                    Ok(false) => fs::remove_file(target),
                    Err(error) => Err(error),
                };
                failed |= restored.is_err();
            }
            if failed {
                let backup = self.temp.take().unwrap();
                return Err(format!(
                    "{e}，部分图片恢复失败，已保留备份目录：{}",
                    backup.display()
                ));
            }
            return Err(e);
        }
        Ok(())
    }
}

pub(super) fn export(
    input: &Path,
    out_dir: &Path,
    opts: &RawFramesOptions,
    meta: &VideoMeta,
    cancel: Option<&AtomicBool>,
    progress: &mut impl FnMut(usize, usize, &str),
) -> Result<Option<RawFramesResult>, String> {
    check_cancel(cancel)?;
    let ext = format_ext(&opts.format)?;
    let duration = opts.end_sec - opts.start_sec;
    if duration <= 0.0 || !duration.is_finite() {
        return Err("结束时间必须晚于开始时间".into());
    }
    let full_range = opts.start_sec == 0.0
        && meta.duration_ms > 0
        && opts.end_sec * 1000.0 >= meta.duration_ms as f64;
    if full_range && meta.nb_frames > MAX_IMAGES as u64 {
        return Err(IMAGE_LIMIT.into());
    }
    let expected = if meta.fps > 0.0 {
        (duration * meta.fps).round().max(1.0) as usize
    } else {
        0
    };
    let mut batch = Batch::default();
    let started = Instant::now();
    let mut last = started;
    progress(0, expected, "正在准备导出视频帧");
    if !decode(
        input,
        opts.start_sec,
        opts.end_sec,
        cancel,
        |_, w, h, rgb| {
            let n = batch.files.len() + 1;
            batch.stage(
                out_dir.join(format!("{n:06}.{ext}")),
                w,
                h,
                rgb,
                &ext,
                opts.compression_level,
            )?;
            if n == 1 || last.elapsed().as_millis() >= 100 {
                let total = if expected == 0 { 0 } else { expected.max(n) };
                progress(n, total, &format!("正在导出：{n} 帧"));
                last = Instant::now();
            }
            Ok(true)
        },
    )? {
        return Ok(None);
    }
    let frames = batch.files.len();
    if full_range
        && opts.end_sec * 1000.0 > meta.duration_ms as f64 + 1.0
        && (frames as u64) < meta.nb_frames
    {
        return Err(format!(
            "解码提前结束：读取到 {frames} 帧，视频索引含 {} 帧",
            meta.nb_frames
        ));
    }
    batch.publish(input, cancel)?;
    progress(frames, frames, &format!("已导出 {frames} 帧"));
    Ok(Some(RawFramesResult {
        frames,
        expected,
        fps: meta.fps,
        elapsed_secs: started.elapsed().as_secs_f64(),
        out_dir: out_dir.to_string_lossy().into_owned(),
        files: batch
            .files
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
    }))
}

pub(super) fn cover(input: &Path, output: &Path) -> Result<bool, String> {
    let ext = format_ext(output.extension().and_then(|s| s.to_str()).unwrap_or("jpg"))?;
    let mut rgb = Vec::new();
    let mut chosen = None;
    if !read_range(input, 0.0, 0.0, None, false, |frame| {
        // 不足一秒时使用首帧，否则与既有封面规则相同，选取一秒处的画面。
        let at_cover = frame.pts_us >= 1_000_000;
        if chosen.is_none() || at_cover {
            chosen = Some(frame.rgb(&mut rgb)?);
        }
        Ok(!at_cover)
    })? {
        return Ok(false);
    }
    let (w, h) = chosen.ok_or(NO_FRAMES)?;
    let mut batch = Batch::default();
    batch.stage(output.to_owned(), w, h, &rgb, &ext, 1)?;
    batch.publish(input, None)?;
    Ok(true)
}

// RGB 样本均标为可独立解码。需从原始压缩流读取 CleanPoint，再按 PTS 对齐。
fn key_times(input: &Path) -> Result<Option<HashSet<u64>>, String> {
    let Some(reader) = Reader::open(input, None)? else {
        return Ok(None);
    };
    let mut result = HashSet::new();
    let mut origin = None;
    while let Some((raw, sample, _)) = reader.next(None)? {
        let first = *origin.get_or_insert(raw);
        if unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0 {
            result.insert(timestamp(raw, first)?);
            if result.len() > MAX_IMAGES {
                return Err(IMAGE_LIMIT.into());
            }
        }
    }
    if origin.is_none() {
        return Err(NO_FRAMES.into());
    }
    Ok((!result.is_empty()).then_some(result))
}

pub(super) fn interval(
    input: &Path,
    out_dir: &Path,
    interval_sec: f64,
    ext: &str,
) -> Result<Option<usize>, String> {
    let ext = format_ext(ext)?;
    if !interval_sec.is_finite() {
        return Err("抽帧间隔无效".into());
    }
    let step = micros(interval_sec.max(0.0))?;
    let keys = if interval_sec <= 0.0 {
        let Some(keys) = key_times(input)? else {
            return Ok(None);
        };
        Some(keys)
    } else {
        if step == 0 {
            return Err("抽帧间隔过小".into());
        }
        None
    };
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("frame");
    let mut batch = Batch::default();
    let mut next = 0;
    let mut rgb = Vec::new();
    if !read_range(input, 0.0, 0.0, None, false, |frame| {
        let pts = frame.pts_us;
        if let Some(keys) = &keys {
            if !keys.contains(&pts) {
                return Ok(true);
            }
        } else {
            if pts < next {
                return Ok(true);
            }
            next = (pts / step + 1) * step;
        }
        let n = batch.files.len() + 1;
        let (w, h) = frame.rgb(&mut rgb)?;
        batch.stage(
            out_dir.join(format!("{stem}_{n:04}.{ext}")),
            w,
            h,
            &rgb,
            &ext,
            1,
        )?;
        Ok(true)
    })? {
        return Ok(None);
    }
    if keys.is_some_and(|k| batch.files.len() != k.len()) {
        return Err("视频关键帧时间戳与解码结果不一致".into());
    }
    batch.publish(input, None)?;
    Ok(Some(batch.files.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_padded_bgra_in_both_directions_and_rotates_visible_pixels() {
        let mut rgb = Vec::new();
        let mut bytes = [0; 64];
        bytes[20..28].copy_from_slice(&[3, 2, 1, 0, 6, 5, 4, 0]);
        bytes[36..44].copy_from_slice(&[9, 8, 7, 0, 12, 11, 10, 0]);
        let mut layout = Layout {
            width: 2,
            height: 2,
            left: 1,
            top: 1,
            rows: 4,
            stride: 16,
            rotation: 0,
        };
        assert_eq!(layout.rgb(&bytes, &mut rgb).unwrap(), (2, 2));
        assert_eq!(rgb, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        layout.stride = -16;
        layout.rgb(&bytes, &mut rgb).unwrap();
        assert_eq!(rgb, [7, 8, 9, 10, 11, 12, 1, 2, 3, 4, 5, 6]);
        layout.width = 1;
        layout.rotation = 90;
        assert_eq!(layout.rgb(&bytes, &mut rgb).unwrap(), (2, 1));
        assert_eq!(rgb, [1, 2, 3, 7, 8, 9]);
        layout.rotation = 270;
        layout.rgb(&bytes, &mut rgb).unwrap();
        assert_eq!(rgb, [7, 8, 9, 1, 2, 3]);
        assert!(layout.rgb(&bytes[..40], &mut rgb).is_err());
    }

    #[test]
    fn rejects_invalid_times_sizes_and_non_file_inputs_before_decoding() {
        assert_eq!(timestamp(14_000_000, 4_000_000).unwrap(), 1_000_000);
        assert_eq!(timestamp(333_667, 0).unwrap(), 33_367);
        assert!(timestamp(10, 11).is_err());
        assert!(micros(f64::NAN).is_err());
        assert!(micros(f64::INFINITY).is_err());
        assert!(micros(-1.0).is_err());
        assert!(check_size(8192, 4320).is_ok());
        assert!(check_size(8192, 4321).is_err());
        assert!(check_size(u32::MAX, u32::MAX).is_err());
        assert!(local_path(Path::new("https://invalid.example/video")).is_err());
        assert!(local_path(Path::new("//invalid.example/share/video")).is_err());
        assert!(format_ext("../png").is_err());
        let cancel = AtomicBool::new(true);
        let result = decode(
            Path::new("absent"),
            0.0,
            1.0,
            Some(&cancel),
            |_, _, _, _| unreachable!(),
        );
        assert_eq!(result.unwrap_err(), "已取消");
    }

    #[test]
    fn encodes_and_rolls_back_without_touching_existing_frames() {
        struct Temp(PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let dir =
            std::env::temp_dir().join(format!("_tmp_vdl_winframes_test_{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let _temp = Temp(dir.clone());
        let input = dir.join("input.mp4");
        fs::write(&input, []).unwrap();
        assert!(probe(&input).is_err());
        fs::write(&input, [0, 0, 1, 0, b'f', b't', b'y', b'p']).unwrap();
        assert!(probe(&input).is_err());
        let first = dir.join("000001.png");
        fs::write(&first, b"old").unwrap();
        let blocked = dir.join("000003.png");
        fs::create_dir(&blocked).unwrap();
        let rgb = [255, 0, 0, 0, 255, 0];
        {
            let mut batch = Batch::default();
            for target in [first.clone(), dir.join("000002.png"), blocked] {
                batch.stage(target, 2, 1, &rgb, "png", 0).unwrap();
            }
            assert!(batch.publish(&input, Some(&AtomicBool::new(true))).is_err());
            assert!(batch.publish(&input, None).is_err());
        }
        assert_eq!(fs::read(&first).unwrap(), b"old");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
        let mut batch = Batch::default();
        for ext in ["png", "bmp", "tif", "jpg"] {
            batch
                .stage(first.with_extension(ext), 2, 1, &rgb, ext, 1)
                .unwrap();
        }
        batch.publish(&input, None).unwrap();
        for image in &batch.files {
            let decoded = image::open(image).unwrap().to_rgb8();
            assert_eq!(decoded.dimensions(), (2, 1));
            if image.extension().unwrap() != "jpg" {
                assert_eq!(decoded.as_raw(), &rgb);
            }
        }
    }
}
