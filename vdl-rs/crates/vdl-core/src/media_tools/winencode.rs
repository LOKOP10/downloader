//! Rust 流式读取 WebP，交给 Windows Media Foundation 写入单条 H.264 视频轨。
use super::{
    check_cancel,
    webp::{self, WebpInfo, WebpOptions},
};
use image_webp::WebPDecoder;
use std::{
    fs::{self, File},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    ops::Range,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};
use windows::{
    core::{Error, Result as WinResult, GUID, HSTRING, PCWSTR},
    Win32::{
        Foundation::{E_NOINTERFACE, E_NOTIMPL, REGDB_E_CLASSNOTREG, RPC_E_CHANGED_MODE},
        Media::MediaFoundation::*,
        System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED},
    },
};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

struct Platform {
    com: bool,
    mf: bool,
}

impl Platform {
    fn start() -> WinResult<Self> {
        // 调用线程可能已由宿主初始化为 STA，仅释放自己取得的引用。
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr != RPC_E_CHANGED_MODE {
                hr.ok()?;
            }
            let mut platform = Self {
                com: hr.is_ok(),
                mf: false,
            };
            MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
            platform.mf = true;
            Ok(platform)
        }
    }
}

impl Drop for Platform {
    fn drop(&mut self) {
        // 在创建线程上、所有媒体对象释放后与启动一一配对。
        unsafe {
            if self.mf {
                let _ = MFShutdown();
            }
            if self.com {
                CoUninitialize();
            }
        }
    }
}

fn unsupported(e: &Error) -> bool {
    matches!(
        e.code(),
        MF_E_INVALIDMEDIATYPE
            | MF_E_TOPO_CODEC_NOT_FOUND
            | MF_E_TOPO_CANNOT_CONNECT
            | MF_E_UNSUPPORTED_FORMAT
            | MF_E_UNSUPPORTED_RATE
            | MF_E_UNSUPPORTED_BYTESTREAM_TYPE
            | E_NOINTERFACE
            | E_NOTIMPL
            | REGDB_E_CLASSNOTREG
    )
}

fn attributes() -> WinResult<IMFAttributes> {
    let mut attrs = None;
    unsafe { MFCreateAttributes(&mut attrs, 3)? };
    attrs.ok_or_else(|| Error::from_hresult(E_NOINTERFACE))
}

fn media_type(size: (u32, u32), fps: u32, subtype: &GUID) -> WinResult<IMFMediaType> {
    // MF 的大小与有理数属性分别把宽、分子置于高 32 位。
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(size.0) << 32) | u64::from(size.1),
        )?;
        media.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps) << 32) | 1)?;
        media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
        Ok(media)
    }
}

fn create_writer(
    stream: &IMFByteStream,
    size: (u32, u32),
    fps: u32,
    quality: u32,
) -> WinResult<(IMFSinkWriter, u32)> {
    // 只使用本地排他创建的字节流。系统快启重排在部分版本会覆盖 mdat 的开头。
    unsafe {
        let sink = attributes()?;
        sink.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        let writer = MFCreateSinkWriterFromURL(PCWSTR::null(), stream, &sink)?;
        let output = media_type(size, fps, &MFVideoFormat_H264)?;
        output.SetUINT32(
            &MF_MT_AVG_BITRATE,
            (size.0 * size.1 * 6).clamp(1_000_000, 80_000_000),
        )?;
        // Baseline 无 B 帧，避免重排序改变首帧和尾帧的时间轴。
        output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
        let index = writer.AddStream(&output)?;
        let input = media_type(size, fps, &MFVideoFormat_NV12)?;
        let config = attributes()?;
        config.SetUINT32(
            &CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_Quality.0 as u32,
        )?;
        config.SetUINT32(&CODECAPI_AVEncCommonQuality, quality)?;
        config.SetUINT32(&CODECAPI_AVEncMPVDefaultBPictureCount, 0)?;
        writer.SetInputMediaType(index, &input, &config)?;
        writer.BeginWriting()?;
        Ok((writer, index))
    }
}

fn sample(data: &[u8], pts_ms: u64, ms: u64) -> WinResult<IMFSample> {
    // 每帧使用独立的 MF 缓冲；Lock 成功后只有一次等长拷贝，Unlock 前不交给编码器。
    unsafe {
        let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
        let mut ptr = std::ptr::null_mut();
        buffer.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(data.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(pts_ms as i64 * 10_000)?;
        sample.SetSampleDuration(ms as i64 * 10_000)?;
        Ok(sample)
    }
}

// 保留原先可用的标准不透明颜色名。界面的颜色选择器直接传 #RRGGBB。
const COLORS: &str = "
AliceBlue:f0f8ff AntiqueWhite:faebd7 Aqua:00ffff Aquamarine:7fffd4 Azure:f0ffff Beige:f5f5dc
Bisque:ffe4c4 Black:000000 BlanchedAlmond:ffebcd Blue:0000ff BlueViolet:8a2be2 Brown:a52a2a
BurlyWood:deb887 CadetBlue:5f9ea0 Chartreuse:7fff00 Chocolate:d2691e Coral:ff7f50
CornflowerBlue:6495ed Cornsilk:fff8dc Crimson:dc143c Cyan:00ffff DarkBlue:00008b DarkCyan:008b8b
DarkGoldenRod:b8860b DarkGray:a9a9a9 DarkGreen:006400 DarkKhaki:bdb76b DarkMagenta:8b008b
DarkOliveGreen:556b2f Darkorange:ff8c00 DarkOrchid:9932cc DarkRed:8b0000 DarkSalmon:e9967a
DarkSeaGreen:8fbc8f DarkSlateBlue:483d8b DarkSlateGray:2f4f4f DarkTurquoise:00ced1
DarkViolet:9400d3 DeepPink:ff1493 DeepSkyBlue:00bfff DimGray:696969 DodgerBlue:1e90ff
FireBrick:b22222 FloralWhite:fffaf0 ForestGreen:228b22 Fuchsia:ff00ff Gainsboro:dcdcdc
GhostWhite:f8f8ff Gold:ffd700 GoldenRod:daa520 Gray:808080 Green:008000 GreenYellow:adff2f
HoneyDew:f0fff0 HotPink:ff69b4 IndianRed:cd5c5c Indigo:4b0082 Ivory:fffff0 Khaki:f0e68c
Lavender:e6e6fa LavenderBlush:fff0f5 LawnGreen:7cfc00 LemonChiffon:fffacd LightBlue:add8e6
LightCoral:f08080 LightCyan:e0ffff LightGoldenRodYellow:fafad2 LightGreen:90ee90 LightGrey:d3d3d3
LightPink:ffb6c1 LightSalmon:ffa07a LightSeaGreen:20b2aa LightSkyBlue:87cefa LightSlateGray:778899
LightSteelBlue:b0c4de LightYellow:ffffe0 Lime:00ff00 LimeGreen:32cd32 Linen:faf0e6 Magenta:ff00ff
Maroon:800000 MediumAquaMarine:66cdaa MediumBlue:0000cd MediumOrchid:ba55d3 MediumPurple:9370d8
MediumSeaGreen:3cb371 MediumSlateBlue:7b68ee MediumSpringGreen:00fa9a MediumTurquoise:48d1cc
MediumVioletRed:c71585 MidnightBlue:191970 MintCream:f5fffa MistyRose:ffe4e1 Moccasin:ffe4b5
NavajoWhite:ffdead Navy:000080 OldLace:fdf5e6 Olive:808000 OliveDrab:6b8e23 Orange:ffa500
OrangeRed:ff4500 Orchid:da70d6 PaleGoldenRod:eee8aa PaleGreen:98fb98 PaleTurquoise:afeeee
PaleVioletRed:d87093 PapayaWhip:ffefd5 PeachPuff:ffdab9 Peru:cd853f Pink:ffc0cb Plum:dda0dd
PowderBlue:b0e0e6 Purple:800080 Red:ff0000 RosyBrown:bc8f8f RoyalBlue:4169e1 SaddleBrown:8b4513
Salmon:fa8072 SandyBrown:f4a460 SeaGreen:2e8b57 SeaShell:fff5ee Sienna:a0522d Silver:c0c0c0
SkyBlue:87ceeb SlateBlue:6a5acd SlateGray:708090 Snow:fffafa SpringGreen:00ff7f SteelBlue:4682b4
Tan:d2b48c Teal:008080 Thistle:d8bfd8 Tomato:ff6347 Turquoise:40e0d0 Violet:ee82ee Wheat:f5deb3
White:ffffff WhiteSmoke:f5f5f5 Yellow:ffff00 YellowGreen:9acd32
";

fn background(name: &str) -> Result<[u8; 3], String> {
    let name = name.trim();
    let hex = if let Some(hex) = name.strip_prefix('#') {
        hex
    } else {
        COLORS
            .split_ascii_whitespace()
            .find_map(|entry| {
                let (key, hex) = entry.split_once(':')?;
                key.eq_ignore_ascii_case(name).then_some(hex)
            })
            .ok_or("无效的背景色名称")?
    };
    if !matches!(hex.len(), 3 | 6) || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("背景色应为 #RGB、#RRGGBB 或有效的不透明颜色名".into());
    }
    let value = u32::from_str_radix(hex, 16).map_err(|_| "无效的背景色")?;
    Ok(if hex.len() == 3 {
        [
            ((value >> 8) * 17) as u8,
            (((value >> 4) & 15) * 17) as u8,
            ((value & 15) * 17) as u8,
        ]
    } else {
        let [_, r, g, b] = value.to_be_bytes();
        [r, g, b]
    })
}

// 平面顺序为 Y、UV。先在原图坐标上混合直通 alpha，再对每块 2×2 取平均色度。
// 按可见画布居中，编码器的额外补边只出现在右侧和底部。
struct Canvas {
    visible: (u32, u32),
    coded: (u32, u32),
    matte: [u8; 3],
}

impl Canvas {
    fn render(
        &self,
        frame: &[u8],
        info: &WebpInfo,
        alpha: bool,
        out: &mut [u8],
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let (w, h) = (info.width as usize, info.height as usize);
        let dx = (self.visible.0 as usize - w) / 2;
        let dy = (self.visible.1 as usize - h) / 2;
        let (stride, rows) = (self.coded.0 as usize, self.coded.1 as usize);
        let pixel = |x: usize, y: usize| {
            let x = x.wrapping_sub(dx);
            let y = y.wrapping_sub(dy);
            if x >= w || y >= h {
                return self.matte.map(i32::from);
            }
            let p = &frame[(y * w + x) * if alpha { 4 } else { 3 }..];
            if !alpha || p[3] == 255 {
                return [i32::from(p[0]), i32::from(p[1]), i32::from(p[2])];
            }
            let a = i32::from(p[3]);
            std::array::from_fn(|i| {
                (i32::from(p[i]) * a + i32::from(self.matte[i]) * (255 - a) + 127) / 255
            })
        };
        let (luma, uv) = out.split_at_mut(stride * rows);
        for y in (0..rows).step_by(2) {
            if y % 32 == 0 {
                check_cancel(Some(cancel))?;
            }
            for x in (0..stride).step_by(2) {
                let (mut red, mut green, mut blue) = (0, 0, 0);
                for (px, py) in [(x, y), (x + 1, y), (x, y + 1), (x + 1, y + 1)] {
                    let [r, g, b] = pixel(px, py);
                    // BT.601 有限范围。色度系数的分母额外乘 4，以免提前舍入。
                    luma[py * stride + px] = (16 + ((66 * r + 129 * g + 25 * b + 128) >> 8)) as u8;
                    red += r;
                    green += g;
                    blue += b;
                }
                let pos = (y / 2) * stride + x;
                uv[pos] = (128 + ((-38 * red - 74 * green + 112 * blue + 512) >> 10)) as u8;
                uv[pos + 1] = (128 + ((112 * red - 94 * green - 18 * blue + 512) >> 10)) as u8;
            }
        }
        Ok(())
    }
}

// image-webp 部分 VP8 分支会先按内层尺寸分配和解码，再核对外层 ANMF。
// 已通过容器预检，这里只核对每个子帧的真实位图头，避免异常尺寸越过画布限制。
fn check_subframes<R: Read + Seek>(input: &mut R, cancel: &AtomicBool) -> io::Result<()> {
    let end = input.seek(SeekFrom::End(0))?;
    let mut reader = BufReader::new(input);
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "WebP 动画帧内容无效");
    let u24 = |x: &[u8]| u32::from_le_bytes([x[0], x[1], x[2], 0]);
    let chunk = |r: &mut BufReader<&mut R>| -> io::Result<([u8; 4], u64)> {
        let mut b = [0; 8];
        r.read_exact(&mut b)?;
        Ok((
            b[..4].try_into().unwrap(),
            u64::from(u32::from_le_bytes(b[4..].try_into().unwrap())),
        ))
    };
    let mut pos = 12;
    while pos < end {
        check_cancel(Some(cancel)).map_err(io::Error::other)?;
        reader.seek(SeekFrom::Start(pos))?;
        let (tag, len) = chunk(&mut reader)?;
        pos += 8 + len.next_multiple_of(2);
        if &tag != b"ANMF" {
            continue;
        }
        let mut frame = [0; 16];
        reader.read_exact(&mut frame)?;
        let (mut tag, mut size) = chunk(&mut reader)?;
        let mut used = 24;
        if &tag == b"ALPH" {
            used += size.next_multiple_of(2) + 8;
            if size == 0 || used > len {
                return Err(invalid());
            }
            reader.seek_relative(size.next_multiple_of(2) as i64)?;
            (tag, size) = chunk(&mut reader)?;
            if &tag != b"VP8 " {
                return Err(invalid());
            }
        }
        if used + size.next_multiple_of(2) > len {
            return Err(invalid());
        }
        let mut b = [0; 10];
        reader.read_exact(&mut b[..size.min(10) as usize])?;
        let size = match &tag {
            b"VP8L" if size >= 5 && b[0] == 0x2f => {
                let bits = u32::from_le_bytes(b[1..5].try_into().unwrap());
                ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
            }
            b"VP8 " if size >= 10 && b[3..6] == [0x9d, 1, 42] => (
                u32::from(u16::from_le_bytes([b[6], b[7]]) & 0x3fff),
                u32::from(u16::from_le_bytes([b[8], b[9]]) & 0x3fff),
            ),
            _ => return Err(invalid()),
        };
        if size != (u24(&frame[6..]) + 1, u24(&frame[9..]) + 1) {
            return Err(invalid());
        }
    }
    reader.rewind()
}

struct PartialOutput<'a>(Option<&'a Path>);

impl Drop for PartialOutput<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn decoder(
    path: &Path,
    info: &WebpInfo,
    cancel: &AtomicBool,
) -> Result<WebPDecoder<BufReader<File>>, String> {
    let mut file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|e| e.to_string())?;
    if webp::header(&file, cancel)? != *info {
        return Err("转换期间输入文件发生变化".into());
    }
    check_subframes(&mut file, cancel).map_err(|e| e.to_string())?;
    let mut decoder =
        WebPDecoder::new(BufReader::new(file)).map_err(|e| format!("读取 WebP 失败：{e}"))?;
    decoder.set_memory_limit(256 * 1024 * 1024);
    if decoder.dimensions() != (info.width, info.height)
        || u64::from(decoder.num_frames().max(1)) != info.frames
    {
        return Err("WebP 解码尺寸或帧数与预检不一致".into());
    }
    Ok(decoder)
}

/// 仅在画布或系统 H.264 编码能力不支持时返回 false。
pub(super) fn encode(
    inputs: &[(PathBuf, WebpInfo)],
    target: &Path,
    opts: &WebpOptions,
    total: &WebpInfo,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(u64, u64, String),
) -> Result<bool, String> {
    let check = || check_cancel(Some(cancel));
    check()?;
    let (w, h) = (total.width, total.height);
    if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 || total.duration_ms == 0 || opts.crf > 51 {
        return Err("无效的 WebP 转换参数".into());
    }
    if w.max(h) > u32::from(u16::MAX) {
        return Ok(false);
    }
    // 微软软件编码器不接受任一边不足 34 的画布。小图补到 34，封装完成后只裁补边。
    let canvas = Canvas {
        visible: (w, h),
        coded: (w.max(34), h.max(34)),
        matte: background(&opts.background)?,
    };
    let mut budget = webp::disk_budget(target.parent().ok_or("输出目录无效")?)?;
    if inputs.len() > 1 {
        budget = budget.min(webp::MAX_SEGMENT_BYTES);
    }
    let _platform = match Platform::start() {
        Ok(p) => p,
        Err(e) if unsupported(&e) => return Ok(false),
        Err(e) => return Err(format!("启动系统编码器失败：{e}")),
    };
    let mut cleanup = PartialOutput(None);
    let path = HSTRING::from(target.as_os_str());
    // 仅接管排他创建成功的临时文件；先释放 writer 和 stream，再清理未完成的输出。
    let stream = unsafe {
        MFCreateFile(
            MF_ACCESSMODE_READWRITE,
            MF_OPENMODE_FAIL_IF_EXIST,
            MF_FILEFLAGS_NONE,
            &path,
        )
    }
    .map_err(|e| format!("创建临时 MP4 失败：{e}"))?;
    cleanup.0 = Some(target);
    // 用整数标称帧率让 MP4 时间基可精确表示毫秒；真正的节奏逐帧写入。
    let fps =
        ((1000 * total.frames + total.duration_ms / 2) / total.duration_ms).clamp(1, 30) as u32;
    // 系统质量模式仅有 0..100 档，按方向相反的比例近似映射，CRF 0 也不保证无损。
    let quality = ((51 - opts.crf) * 100 + 25) as u32 / 51;
    let (writer, index) = match create_writer(&stream, canvas.coded, fps, quality) {
        Ok(writer) => writer,
        Err(e) if unsupported(&e) => {
            check()?;
            return Ok(false);
        }
        Err(e) => return Err(format!("初始化 H.264 写入失败：{e}")),
    };
    let (mut done, mut pts) = (0, 0);
    let mut nv12 = vec![0; canvas.coded.0 as usize * canvas.coded.1 as usize * 3 / 2];
    for (path, info) in inputs {
        check()?;
        let mut source = decoder(path, info, cancel)?;
        if source.is_animated() && !source.has_alpha() {
            // RGB 动画的局部帧也会留下空白区域；提前设置底色，以免丢掉透明度后变黑。
            let [r, g, b] = canvas.matte;
            source
                .set_background_color([r, g, b, 255])
                .map_err(|e| e.to_string())?;
        }
        let mut frame = vec![0; source.output_buffer_size().ok_or("WebP 帧过大")?];
        let start = pts;
        for _ in 0..info.frames {
            check()?;
            // read_frame 已按混合和清除标记还原完整画布，只播放一轮。
            let delay = if source.is_animated() {
                source.read_frame(&mut frame)
            } else {
                source.read_image(&mut frame).map(|_| 100)
            }
            .map_err(|e| format!("解码 WebP 失败：{e}"))?;
            let ms = if delay == 0 { 100 } else { u64::from(delay) };
            canvas.render(&frame, info, source.has_alpha(), &mut nv12, cancel)?;
            check()?;
            let data = sample(&nv12, pts, ms).map_err(|e| format!("创建视频帧失败：{e}"))?;
            unsafe { writer.WriteSample(index, &data) }
                .map_err(|e| format!("编码 H.264 失败：{e}"))?;
            if unsafe { stream.GetLength() }.map_err(|e| e.to_string())? > budget {
                return Err("MP4 超过可用磁盘空间或合并大小限制".into());
            }
            done += 1;
            pts += ms;
            progress(
                done,
                total.frames,
                format!("正在编码 MP4 … {done}/{} 帧", total.frames),
            );
            check()?;
        }
        if pts - start != info.duration_ms {
            return Err("WebP 帧时长与预检不符".into());
        }
    }
    if (done, pts) != (total.frames, total.duration_ms) {
        return Err("WebP 输入时间轴不完整".into());
    }
    unsafe { writer.Finalize() }.map_err(|e| format!("完成 MP4 写入失败：{e}"))?;
    drop(writer);
    drop(stream);
    check()?;
    finish_mp4(target, total).map_err(|e| format!("校验 MP4 显示尺寸和时长失败：{e}"))?;
    let len = target.metadata().map_err(|e| e.to_string())?.len();
    if len == 0 || len > budget {
        return Err("MP4 为空或超过可用磁盘空间、合并大小限制".into());
    }
    check()?;
    cleanup.0 = None;
    Ok(true)
}

// 仅处理本模块生成的逐行 Baseline SPS。读写无符号 Exp-Golomb 码，
// 保留参考帧、VUI 和时序参数，4:2:0 的水平和垂直裁剪单位均为 2 像素。
fn crop_sps(nal: &[u8], (w, h): (u32, u32)) -> Option<Vec<u8>> {
    fn ue(bits: &mut &[u8]) -> Option<u32> {
        let zeros = bits.iter().position(|&b| b != 0)?;
        if zeros > 16 {
            return None;
        }
        let code = bits
            .get(zeros..2 * zeros + 1)?
            .iter()
            .fold(0u32, |n, &b| n * 2 + u32::from(b));
        *bits = &bits[2 * zeros + 1..];
        Some(code - 1)
    }
    if nal.len() > 4096 || nal.first()? & 31 != 7 || *nal.get(1)? != 66 {
        return None;
    }
    let mut bits = Vec::new();
    for (i, &byte) in nal.iter().enumerate() {
        if i >= 2 && nal[i - 2..=i] == [0, 0, 3] {
            continue;
        }
        bits.extend((0..8).rev().map(|j| byte >> j & 1));
    }
    let mut next = bits.get(32..)?;
    ue(&mut next)?; // seq_parameter_set_id
    ue(&mut next)?; // log2_max_frame_num_minus4
    match ue(&mut next)? {
        0 => {
            ue(&mut next)?;
        }
        2 => {}
        _ => return None,
    }
    ue(&mut next)?; // max_num_ref_frames
    next = next.get(1..)?;
    let width = (ue(&mut next)? + 1) * 16;
    let height = (ue(&mut next)? + 1) * 16;
    if (width, height)
        != (
            w.max(34).next_multiple_of(16),
            h.max(34).next_multiple_of(16),
        )
        || *next.first()? != 1
    {
        return None;
    }
    next = next.get(2..)?; // frame_mbs_only_flag、direct_8x8_inference_flag
    let mut patched = bits[..bits.len() - next.len()].to_vec();
    let cropped = *next.first()?;
    next = &next[1..];
    if cropped != 0 {
        for _ in 0..4 {
            ue(&mut next)?;
        }
    }
    patched.push(1);
    for offset in [0, (width - w) / 2, 0, (height - h) / 2] {
        let code = offset + 1;
        let n = code.ilog2();
        patched.extend(std::iter::repeat_n(0, n as usize));
        patched.extend((0..=n).rev().map(|shift| ((code >> shift) & 1) as u8));
    }
    patched.extend_from_slice(&next[..=next.iter().rposition(|&v| v != 0)?]);
    patched.resize(patched.len().next_multiple_of(8), 0);
    let mut result = Vec::new();
    for octet in patched.chunks_exact(8) {
        let byte = octet.iter().fold(0u8, |n, &b| (n << 1) | b);
        if byte <= 3 && result.ends_with(&[0, 0]) {
            result.push(3);
        }
        result.push(byte);
    }
    Some(result)
}

// 系统 MP4 写入器把 avcC 放在末尾的 moov 中。只调整这个有界的小块，
// 媒体数据、块偏移和所有帧时间表不变。结构与预期不符时拒绝发布。
fn finish_mp4(path: &Path, total: &WebpInfo) -> io::Result<()> {
    let (w, h) = (total.width, total.height);
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "系统 MP4 结构或 SPS 不受支持");
    let mut file = File::options()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(path)?;
    let len = file.metadata()?.len();
    let mut offset = 0;
    let mut data = loop {
        let (tag, range) = super::isomux::header(&mut file, offset, len)?;
        if &tag == b"moov" {
            let size = len - offset;
            if range.end != len || range.start != offset + 8 || size > 4 * 1024 * 1024 {
                return Err(invalid());
            }
            let mut data = vec![0; size as usize];
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut data)?;
            break data;
        }
        offset = range.end;
    };
    let child = |parent: &Range<usize>, skip: usize, wanted: &[u8; 4]| {
        let mut i = parent.start + 8 + skip;
        while i + 8 <= parent.end {
            let n = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
            if n < 8 || n > parent.end - i {
                return Err(invalid());
            }
            if &data[i + 4..i + 8] == wanted {
                return Ok(i..i + n);
            }
            i += n;
        }
        Err(invalid())
    };
    let moov = 0..data.len();
    let mvhd = child(&moov, 0, b"mvhd")?;
    let trak = child(&moov, 0, b"trak")?;
    let tkhd = child(&trak, 0, b"tkhd")?;
    let mdia = child(&trak, 0, b"mdia")?;
    let mdhd = child(&mdia, 0, b"mdhd")?;
    let minf = child(&mdia, 0, b"minf")?;
    let stbl = child(&minf, 0, b"stbl")?;
    let stsd = child(&stbl, 0, b"stsd")?;
    let avc1 = child(&stsd, 8, b"avc1")?;
    let avcc = child(&avc1, 78, b"avcC")?;
    // MF 在某些片长上会对三个头的总时长向下取整一个刻度。
    // 例如 204 ms / 20 kHz 的样本表为 4080，头部却写 4079。只修正此舍入误差。
    let mut changed = false;
    let mut movie_scale = 0;
    for (node, track) in [(mvhd, false), (tkhd.clone(), true), (mdhd, false)] {
        let b = &mut data[node];
        let bytes = match b.get(8) {
            Some(0) => 4,
            Some(1) => 8,
            _ => return Err(invalid()),
        };
        let pos = 12 + 2 * bytes;
        let (at, scale) = if track {
            (pos + 8, movie_scale)
        } else {
            let s =
                u32::from_be_bytes(b.get(pos..pos + 4).ok_or_else(invalid)?.try_into().unwrap());
            if s == 0 || s % 1000 != 0 {
                return Err(invalid());
            }
            movie_scale = s;
            (pos + 4, s)
        };
        let ticks = total
            .duration_ms
            .checked_mul(u64::from(scale / 1000))
            .ok_or_else(invalid)?;
        let field = b.get_mut(at..at + bytes).ok_or_else(invalid)?;
        let value = field.iter().fold(0u64, |n, &v| (n << 8) | u64::from(v));
        if ticks.abs_diff(value) > 1 || (bytes == 4 && ticks > u64::from(u32::MAX)) {
            return Err(invalid());
        }
        changed |= ticks != value;
        field.copy_from_slice(&ticks.to_be_bytes()[8 - bytes..]);
    }
    if w < 34 || h < 34 {
        let start = avcc.start + 16;
        if tkhd.len() < 92 || start >= avcc.end || data[start - 3] & 31 != 1 {
            return Err(invalid());
        }
        let end = start + u16::from_be_bytes(data[start - 2..start].try_into().unwrap()) as usize;
        if end >= avcc.end {
            return Err(invalid());
        }
        let sps = crop_sps(&data[start..end], (w, h)).ok_or_else(invalid)?;
        data[tkhd.end - 8..tkhd.end - 4].copy_from_slice(&(w << 16).to_be_bytes());
        data[tkhd.end - 4..tkhd.end].copy_from_slice(&(h << 16).to_be_bytes());
        data[avc1.start + 32..avc1.start + 34].copy_from_slice(&(w as u16).to_be_bytes());
        data[avc1.start + 34..avc1.start + 36].copy_from_slice(&(h as u16).to_be_bytes());
        for node in [moov, trak, mdia, minf, stbl, stsd, avc1, avcc] {
            let n = (node.len() - (end - start) + sps.len()) as u32;
            data[node.start..node.start + 4].copy_from_slice(&n.to_be_bytes());
        }
        data[start - 2..start].copy_from_slice(&(sps.len() as u16).to_be_bytes());
        data.splice(start..end, sps);
    } else if !changed {
        return Ok(());
    }
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(&data)?;
    file.set_len(offset + data.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matte_and_odd_centering_before_chroma_subsampling() {
        assert_eq!(background(" #0fF ").unwrap(), [0, 255, 255]);
        assert_eq!(background("LiGhTgReY").unwrap(), [211; 3]);
        assert!(background("#x0x").is_err());
        assert!(background("transparent").is_err());
        let canvas = Canvas {
            visible: (4, 4),
            coded: (6, 6),
            matte: [0; 3],
        };
        let mut size = WebpInfo::default();
        size.width = 2;
        size.height = 2;
        let mut yuv = [0; 54];
        let rgba = [
            255, 255, 255, 255, 255, 255, 255, 128, 255, 255, 255, 0, 0, 0, 0, 255,
        ];
        canvas
            .render(&rgba, &size, true, &mut yuv, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(&yuv[6..12], &[16, 235, 126, 16, 16, 16]);
        assert_eq!(&yuv[12..36], &[16; 24]);
        assert_eq!(&yuv[36..], &[128; 18]);
    }

    #[test]
    fn rejects_inconsistent_vp8_after_alpha_before_decoding() {
        let mut bytes = vec![0; 12];
        bytes.extend(b"ANMF");
        bytes.extend(44u32.to_le_bytes());
        bytes.extend([0; 16]); // 1×1 子帧
        bytes.extend(b"ALPH");
        bytes.extend(2u32.to_le_bytes());
        bytes.extend([0, 127]);
        bytes.extend(b"VP8 ");
        bytes.extend(10u32.to_le_bytes());
        bytes.extend([0, 0, 0, 0x9d, 1, 0x2a, 1, 0, 1, 0]);
        let check =
            |data: &[u8]| check_subframes(&mut io::Cursor::new(data), &AtomicBool::new(false));
        check(&bytes).unwrap();
        let i = bytes.len() - 4;
        bytes[i..].fill(255);
        assert!(check(&bytes).is_err());
    }

    #[test]
    fn baseline_sps_preserves_timing_and_rejects_bad_headers() {
        // 30 fps 的 34×34 系统编码样本和经两套解码器验证的 28×18 可见区域。
        let original = [
            103, 66, 192, 20, 149, 163, 126, 34, 35, 1, 16, 0, 0, 3, 0, 16, 0, 0, 3, 3, 192, 218,
            8, 132, 106,
        ];
        let expected = [
            103, 66, 192, 20, 149, 163, 126, 46, 16, 192, 68, 0, 0, 3, 0, 4, 0, 0, 3, 0, 240, 54,
            130, 33, 26, 128,
        ];
        assert_eq!(crop_sps(&original, (28, 18)).unwrap(), expected);
        assert!(crop_sps(&original, (64, 18)).is_none());
        for n in 0..8 {
            assert!(crop_sps(&original[..n], (28, 18)).is_none());
        }
    }
}
