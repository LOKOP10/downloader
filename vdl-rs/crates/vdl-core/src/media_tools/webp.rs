//! WebP 动图和静图使用 Rust 解码、合成及校时，Windows 系统编码器输出 H.264。
use super::{check_cancel, same_canonical_path};
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

const MAX_FRAMES: u64 = 20_000;
const MAX_PIXELS: u64 = 16_000_000;
pub(super) const MAX_SEGMENT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const INVALID: &str = "WebP 文件头、帧或数据块无效";

#[derive(Clone)]
pub struct WebpOptions {
    pub background: String,
    pub crf: u64,
    pub overwrite: bool,
}

#[derive(Debug, Default, PartialEq, serde::Serialize)]
pub struct WebpInfo {
    pub width: u32,
    pub height: u32,
    pub frames: u64,
    pub duration_ms: u64,
    #[serde(skip)]
    last_anim_ms: Option<u32>,
}

fn u24(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], 0])
}

fn check_limits(info: &WebpInfo) -> Result<(), String> {
    if u64::from(info.width) * u64::from(info.height) > MAX_PIXELS {
        return Err("画布超过 1600 万像素限制".into());
    }
    if info.frames > MAX_FRAMES {
        return Err("总帧数超过 20000 帧限制".into());
    }
    Ok(())
}

// 只读每块的固定长度头。RIFF 的长度不含前八字节，奇数块另有一个填充字节。
pub(super) fn header(input: &File, cancel: &AtomicBool) -> Result<WebpInfo, String> {
    let meta = input.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > 256 * 1024 * 1024 {
        return Err("输入必须为不超过 256 MiB 的本地文件".into());
    }
    let mut reader = BufReader::new(input);
    let mut b = [0; 16];
    reader.read_exact(&mut b[..12]).map_err(|_| INVALID)?;
    if &b[..4] != b"RIFF" || &b[8..12] != b"WEBP" {
        return Err("输入内容不是 WebP 图片".into());
    }
    let mut left = u32::from_le_bytes(b[4..8].try_into().unwrap()) as u64;
    if left < 4 || left + 8 != meta.len() {
        return Err(INVALID.into());
    }
    left -= 4;
    let mut info = WebpInfo::default();
    let (mut animated, mut anim_header) = (false, false);
    while left > 0 {
        check_cancel(Some(cancel))?;
        let mut chunk = [0; 8];
        reader.read_exact(&mut chunk).map_err(|_| INVALID)?;
        let len = u32::from_le_bytes(chunk[4..].try_into().unwrap()) as u64;
        let padded = len + len % 2;
        left = left.checked_sub(8 + padded).ok_or(INVALID)?;
        let n = len.min(b.len() as u64) as usize;
        reader.read_exact(&mut b[..n]).map_err(|_| INVALID)?;
        match &chunk[..4] {
            b"VP8X" if len == 10 && info.width == 0 => {
                animated = b[0] & 2 != 0;
                info.width = u24(&b[4..]) + 1;
                info.height = u24(&b[7..]) + 1;
            }
            b"ANIM" if animated && !anim_header && len == 6 => anim_header = true,
            b"ANMF" if anim_header && len >= 24 => {
                if 2 * u24(&b) + u24(&b[6..]) + 1 > info.width
                    || 2 * u24(&b[3..]) + u24(&b[9..]) + 1 > info.height
                {
                    return Err(INVALID.into());
                }
                let ms = match u24(&b[12..]) {
                    0 => 100,
                    ms => ms,
                };
                info.frames += 1;
                info.duration_ms += u64::from(ms);
                info.last_anim_ms = Some(ms);
            }
            tag @ (b"VP8 " | b"VP8L") if !animated && info.frames == 0 => {
                let (w, h) = if tag == b"VP8L" && len >= 5 && b[0] == 0x2f {
                    let bits = u32::from_le_bytes(b[1..5].try_into().unwrap());
                    ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
                } else if tag == b"VP8 " && len >= 10 && b[3..6] == [0x9d, 1, 0x2a] {
                    (
                        u16::from_le_bytes([b[6], b[7]]) as u32 & 0x3fff,
                        u16::from_le_bytes([b[8], b[9]]) as u32 & 0x3fff,
                    )
                } else {
                    return Err(INVALID.into());
                };
                if w == 0 || h == 0 || (info.width != 0 && (info.width, info.height) != (w, h)) {
                    return Err(INVALID.into());
                }
                (info.width, info.height) = (w, h);
                info.frames = 1;
                info.duration_ms = 100;
            }
            b"VP8X" | b"ANIM" | b"ANMF" | b"VP8 " | b"VP8L" => return Err(INVALID.into()),
            _ => {}
        }
        check_limits(&info)?;
        reader
            .seek_relative(padded as i64 - n as i64)
            .map_err(|e| e.to_string())?;
    }
    if info.frames == 0 {
        return Err(INVALID.into());
    }
    Ok(info)
}

#[cfg(windows)]
fn file_id(file: &File) -> Result<(u32, u32, u32), String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;
    let mut info = std::mem::MaybeUninit::uninit();
    // 句柄由 file 持有。仅在系统成功写入完整结构后读取卷号与文件索引。
    unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let info = info.assume_init();
        Ok((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    }
}

#[cfg(windows)]
pub(super) fn disk_budget(path: &Path) -> Result<u64, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0;
    // 目录字符串以 NUL 结尾，另两个可选输出不需要。
    if unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().to_string());
    }
    free.checked_sub(16 * 1024 * 1024)
        .filter(|n| *n > 0)
        .ok_or("输出磁盘空间不足".into())
}

struct WorkDir(PathBuf);

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 顺序合成一条 H.264 视频，核对画布、帧数与时长后发布。
pub fn convert(
    sources: &[PathBuf],
    output: &Path,
    opts: &WebpOptions,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64, u64, String),
) -> Result<WebpInfo, String> {
    let check = || check_cancel(Some(cancel));
    check()?;
    if sources.is_empty() {
        return Err("请至少选择一个 WebP 文件".into());
    }
    if sources.len() as u64 > MAX_FRAMES {
        return Err("总帧数超过 20000 帧限制".into());
    }
    if opts.crf > 51 {
        return Err("CRF 必须为 0 到 51 之间的整数".into());
    }
    if !output
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
    {
        return Err("输出文件扩展名必须为 .mp4".into());
    }
    if !opts.overwrite && output.symlink_metadata().is_ok() {
        return Err(format!("输出已存在：{}", output.display()));
    }
    #[cfg(windows)]
    let output_id = if output.exists() {
        Some(file_id(&File::open(output).map_err(|e| e.to_string())?)?)
    } else {
        None
    };
    let mut total = WebpInfo::default();
    let mut inputs = Vec::new();
    for source in sources {
        check()?;
        let file = File::open(source).map_err(|e| format!("无法打开 {}：{e}", source.display()))?;
        if same_canonical_path(source, output) {
            return Err("输入和输出不能是同一个文件".into());
        }
        #[cfg(windows)]
        if output_id.is_some() && output_id == Some(file_id(&file)?) {
            return Err("输入和输出不能是同一个文件".into());
        }
        let info = header(&file, cancel)?;
        total.width = total.width.max(info.width.next_multiple_of(2));
        total.height = total.height.max(info.height.next_multiple_of(2));
        total.frames += info.frames;
        total.duration_ms += info.duration_ms;
        check_limits(&total)?;
        inputs.push((
            std::path::absolute(source).map_err(|e| e.to_string())?,
            info,
        ));
    }
    progress(0, total.frames, "正在准备 WebP 转换 …".into());
    check()?;
    let dest = std::path::absolute(output).map_err(|e| e.to_string())?;
    let dir = dest.parent().ok_or("输出目录无效")?;
    fs::create_dir_all(dir).map_err(|e| format!("创建输出目录失败：{e}"))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let work = dir.join(format!(
        ".vdl-webp-{}-{}",
        std::process::id(),
        stamp.as_nanos()
    ));
    fs::create_dir(&work).map_err(|e| format!("创建临时目录失败：{e}"))?;
    let _cleanup = WorkDir(work.clone());

    let encoded = work.join("encoded.mp4");
    #[cfg(windows)]
    let native = super::winencode::encode(&inputs, &encoded, opts, &total, cancel, &mut progress)?;
    #[cfg(not(windows))]
    let native = false;
    if !native {
        check()?;
        return Err("系统不支持此 WebP 转换，请检查画布尺寸及 Windows H.264 编码器".into());
    }
    check()?;
    let result = super::isoprobe::probe(&encoded).ok_or("无法验证 MP4 输出的帧数与时长，未保存")?;
    if (
        result.width,
        result.height,
        result.nb_frames,
        result.duration_ms,
    ) != (total.width, total.height, total.frames, total.duration_ms)
    {
        return Err("MP4 画布、帧数或时长与输入不匹配，未保存".into());
    }
    progress(total.frames, total.frames, "编码完成，正在保存 …".into());
    check()?;
    if opts.overwrite {
        fs::rename(&encoded, &dest).map_err(|e| format!("替换 MP4 失败：{e}"))?;
    } else {
        fs::hard_link(&encoded, &dest).map_err(|e| format!("无法排他创建 MP4 硬链接：{e}"))?;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn temp(case: &str) -> WorkDir {
        let dir = std::env::temp_dir().join(format!("_tmp_webp_{case}_{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        WorkDir(dir)
    }

    fn chunk(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut bytes = [tag.as_slice(), &(data.len() as u32).to_le_bytes(), data].concat();
        if data.len() % 2 == 1 {
            bytes.push(0);
        }
        bytes
    }

    fn animation(frames: &[(u32, &[u8])]) -> Vec<u8> {
        let mut data = b"WEBP".to_vec();
        data.extend(chunk(b"VP8X", &[18, 0, 0, 0, 27, 0, 0, 17, 0, 0]));
        data.extend(chunk(b"ANIM", &[255, 0, 0, 255, 0, 0]));
        for (ms, pixels) in frames {
            let mut frame = vec![0, 0, 0, 0, 0, 0, 27, 0, 0, 17, 0, 0];
            frame.extend(&ms.to_le_bytes()[..3]);
            frame.push(2);
            frame.extend_from_slice(pixels);
            data.extend(chunk(b"ANMF", &frame));
        }
        chunk(b"RIFF", &data)
    }

    #[test]
    fn rejects_invalid_lengths_and_limits_before_encoding() {
        let dir = temp("limits");
        let src = dir.0.join("bad.webp");
        let dst = dir.0.join("old.mp4");
        fs::write(&dst, b"old").unwrap();
        let opts = WebpOptions {
            background: "#fff".into(),
            crf: 18,
            overwrite: true,
        };
        let cancel = AtomicBool::new(false);
        let attempt = || {
            convert(
                std::slice::from_ref(&src),
                &dst,
                &opts,
                &cancel,
                |_, _, _| {},
            )
            .unwrap_err()
        };
        let mut data = animation(&[(1, &[0; 8])]);
        data[48..52].copy_from_slice(&u32::MAX.to_le_bytes());
        fs::write(&src, &data).unwrap();
        assert_eq!(attempt(), INVALID);
        data[24..27].fill(255);
        fs::write(&src, data).unwrap();
        assert!(attempt().contains("1600 万"));
        fs::write(&src, animation(&vec![(1, &[0; 8][..]); 20_001])).unwrap();
        assert!(attempt().contains("20000"));
        let tall = dir.0.join("tall.webp");
        for (path, bits) in [(&src, 4000_u32), (&tall, 3999_u32 << 14)] {
            let pixels = chunk(b"VP8L", &[&[0x2f][..], &bits.to_le_bytes()].concat());
            fs::write(
                path,
                chunk(b"RIFF", &[b"WEBP".as_slice(), &pixels].concat()),
            )
            .unwrap();
        }
        let merged = convert(&[src.clone(), tall], &dst, &opts, &cancel, |_, _, _| {});
        assert!(merged.unwrap_err().contains("1600 万"));
        File::create(&src)
            .unwrap()
            .set_len(256 * 1024 * 1024 + 1)
            .unwrap();
        assert!(attempt().contains("256 MiB"));
        cancel.store(true, Ordering::Relaxed);
        assert!(attempt().contains("取消"));
        assert_eq!(fs::read(&dst).unwrap(), b"old");
    }

    #[cfg(windows)]
    #[test]
    fn native_webp_timing_alpha_and_atomic_publish() {
        let dir = temp("native");
        let mut opts = WebpOptions {
            background: "#00ffff".into(),
            crf: 18,
            overwrite: false,
        };
        let cancel = AtomicBool::new(false);
        let solid = |name: &str, color: [u8; 4], w: u32, h: u32| {
            let path = dir.0.join(name);
            image_webp::WebPEncoder::new(File::create(&path).unwrap())
                .encode(
                    &color.repeat((w * h) as usize),
                    w,
                    h,
                    image_webp::ColorType::Rgba8,
                )
                .unwrap();
            path
        };
        let still = solid("still ' odd.webp", [255, 165, 0, 128], 41, 15);
        let opaque = solid("opaque.webp", [0, 255, 0, 255], 37, 23);
        let red = fs::read(solid("red.webp", [255, 0, 0, 128], 28, 18)).unwrap();
        let blue = fs::read(solid("blue.webp", [0, 0, 255, 255], 28, 18)).unwrap();
        let clear = fs::read(solid("clear.webp", [128, 0, 128, 0], 28, 18)).unwrap();
        let anim = dir.0.join("loop.webp");
        fs::write(
            &anim,
            animation(&[
                (47, &red[12..]),
                (119, &blue[12..]),
                (213, &clear[12..]),
                (64, &red[12..]),
            ]),
        )
        .unwrap();
        let short = dir.0.join("short.webp");
        fs::write(
            &short,
            animation(&[
                (0, &red[12..]),
                (3, &blue[12..]),
                (0, &clear[12..]),
                (1, &red[12..]),
            ]),
        )
        .unwrap();
        let last = dir.0.join("last.webp");
        fs::write(
            &last,
            animation(&[(100, &red[12..]), (65, &blue[12..]), (0, &clear[12..])]),
        )
        .unwrap();
        let verify = |name: &str, src: &[PathBuf], size, ms: &[u64]| {
            let out = dir.0.join(name);
            let info = convert(src, &out, &opts, &cancel, |_, _, _| {}).unwrap();
            assert_eq!((info.width, info.height), size);
            // 直接检查输出轨的逐帧时长。此处用基线 H.264，无 B 帧重排。
            let file = fs::read(&out).unwrap();
            let child = |data, tag| {
                super::super::isomux::atoms(data)
                    .unwrap()
                    .into_iter()
                    .find(|a| a.tag == tag)
                    .unwrap()
                    .data
            };
            let mdia = child(child(child(&file, b"moov"), b"trak"), b"mdia");
            let mdhd = child(mdia, b"mdhd");
            let word = |s: &[u8]| u64::from(u32::from_be_bytes(s[..4].try_into().unwrap()));
            let scale = word(&mdhd[if mdhd[0] == 1 { 20 } else { 12 }..]);
            let stbl = child(child(mdia, b"minf"), b"stbl");
            let stts = child(stbl, b"stts");
            let mut expected = ms.iter();
            let mut end = 0;
            for row in stts[8..].chunks_exact(8) {
                for _ in 0..word(row) {
                    let duration = *expected.next().unwrap();
                    assert_eq!(word(&row[4..]) * 1000, duration * scale);
                    end += duration;
                }
            }
            assert!(expected.next().is_none());
            println!(
                "{name} {:?} 源时长={} 毫秒，各帧={ms:?}，末帧结束={end} 毫秒",
                size, info.duration_ms
            );
            assert_eq!(info.duration_ms, end);
            out
        };
        verify("opaque.mp4", &[opaque], (38, 24), &[100]);
        verify("still.mp4", std::slice::from_ref(&still), (42, 16), &[100]);
        verify(
            "loop.mp4",
            std::slice::from_ref(&anim),
            (28, 18),
            &[47, 119, 213, 64],
        );
        verify("last.mp4", &[last], (28, 18), &[100, 65, 100]);
        let merged = verify(
            "join.mp4",
            &[still.clone(), anim, short],
            (42, 18),
            &[100, 47, 119, 213, 64, 100, 3, 100, 1],
        );
        let mut count = 0;
        let decoded = super::super::winframes::decode(&merged, 0.0, 0.0, None, |pts, w, h, rgb| {
            assert_eq!((w, h), (42, 18));
            assert_eq!(
                pts,
                [0, 100, 147, 266, 479, 543, 643, 646, 746][count] * 1000
            );
            let pixel = |x: usize| {
                let pos = (8 * 42 + x) * 3;
                &rgb[pos..pos + 3]
            };
            for (frame, x, expected) in [
                (1, 0, [0, 255, 255]),
                (1, 20, [127, 128, 128]),
                (2, 20, [0, 0, 255]),
                (3, 20, [0, 255, 255]),
            ] {
                if frame == count {
                    assert!(pixel(x)
                        .iter()
                        .zip(expected)
                        .all(|(a, b)| a.abs_diff(b) < 12));
                }
            }
            count += 1;
            Ok(true)
        })
        .unwrap();
        assert!(decoded);
        assert_eq!(count, 9);
        let dest = dir.0.join("race.mp4");
        let src = std::slice::from_ref(&still);
        assert!(convert(src, &dest, &opts, &cancel, |_, _, msg| {
            if msg.contains("正在保存") {
                fs::write(&dest, b"old").unwrap();
            }
        })
        .is_err());
        opts.overwrite = true;
        for stage in ["正在编码", "正在保存"] {
            let err = convert(src, &dest, &opts, &cancel, |_, _, msg| {
                if msg.contains(stage) {
                    cancel.store(true, Ordering::Relaxed);
                }
            })
            .unwrap_err();
            assert!(err.contains("取消"));
            cancel.store(false, Ordering::Relaxed);
            assert_eq!(fs::read(&dest).unwrap(), b"old");
        }
        let bad = dir.0.join("corrupt.webp");
        fs::write(&bad, animation(&[(3, &[0; 8])])).unwrap();
        assert!(convert(&[bad], &dest, &opts, &cancel, |_, _, _| {}).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        let alias = dir.0.join("alias.mp4");
        fs::hard_link(&still, &alias).unwrap();
        assert!(convert(src, &alias, &opts, &cancel, |_, _, _| {})
            .unwrap_err()
            .contains("同一个"));
        convert(src, &dest, &opts, &cancel, |_, _, _| {}).unwrap();
        assert!(!fs::read_dir(&dir.0)
            .unwrap()
            .flatten()
            .any(|p| p.path().is_dir()));
    }
}
