//! 在本地生成输入并独立读回输出，覆盖六项媒体工具。
#[cfg(windows)]
mod media_samples;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use vdl_core::media_tools::probe_video;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "_tmp_vdl_native_media_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn atom(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
    [
        ((8 + data.len()) as u32).to_be_bytes().as_slice(),
        tag,
        data,
    ]
    .concat()
}

fn indexed_movie(fragmented: bool) -> Vec<u8> {
    fn words(ns: &[u32]) -> Vec<u8> {
        ns.iter().flat_map(|n| n.to_be_bytes()).collect()
    }
    let mut sample = vec![0; 78];
    sample[24..28].copy_from_slice(&[0, 160, 0, 90]);
    let entry = atom(b"avc1", &sample);
    let stsd = atom(b"stsd", &[words(&[0, 1]), entry].concat());
    let times = if fragmented {
        words(&[0, 0])
    } else {
        words(&[0, 3, 1, 47, 1, 119, 1, 64])
    };
    let stts = atom(b"stts", &times);
    let stsz = atom(b"stsz", &words(&[0, 1, if fragmented { 0 } else { 3 }]));
    let stbl = atom(b"stbl", &[stsd, stts, stsz].concat());
    let mdhd = atom(b"mdhd", &words(&[0, 0, 0, 1000, 0]));
    let hdlr = atom(b"hdlr", &words(&[0, 0, u32::from_be_bytes(*b"vide")]));
    let mdia = atom(b"mdia", &[mdhd, hdlr, atom(b"minf", &stbl)].concat());
    let tkhd = atom(b"tkhd", &words(&[0, 0, 0, 1]));
    let trak = atom(b"trak", &[tkhd, mdia].concat());
    let mut output = atom(b"ftyp", b"isom0000isom");
    output.extend(atom(b"moov", &trak));
    if fragmented {
        let tfhd = atom(b"tfhd", &words(&[8, 1, 64]));
        let first = atom(b"trun", &words(&[0x100, 2, 47, 119]));
        let last = atom(b"trun", &words(&[0, 1]));
        output.extend(atom(b"moof", &atom(b"traf", &[tfhd, first, last].concat())));
    }
    output.extend(atom(b"mdat", &[1, 2, 3]));
    output
}

#[test]
fn native_probe_skips_payload_and_counts_variable_samples() {
    let dir = Temp::new();
    let path = dir.0.join("片段.vpart");
    for fragmented in [false, true] {
        let file = indexed_movie(fragmented);
        fs::write(&path, &file).unwrap();
        let meta = probe_video(&path).unwrap();
        assert_eq!(
            (meta.width, meta.height, meta.nb_frames, meta.duration_ms),
            (160, 90, 3, 230)
        );
        assert!((meta.fps - 3000.0 / 230.0).abs() < 1e-8);
        fs::write(&path, &file[..file.len() - 1]).unwrap();
        assert!(probe_video(&path).is_err());
    }
}

#[cfg(windows)]
fn fragment(input: &Path, output: &Path, video: bool) {
    use windows::core::HSTRING;
    use windows::Win32::Media::MediaFoundation::*;
    // 此处只更换封装，将压缩样本交给系统的分片 MP4 写入器。
    media_samples::with_samples(input, video, |ty, samples| unsafe {
        let stream = MFCreateFile(
            MF_ACCESSMODE_READWRITE,
            MF_OPENMODE_FAIL_IF_EXIST,
            MF_FILEFLAGS_NONE,
            &HSTRING::from(output),
        )
        .unwrap();
        let sink =
            MFCreateFMPEG4MediaSink(&stream, video.then_some(ty), (!video).then_some(ty)).unwrap();
        let writer = MFCreateSinkWriterFromMediaSink(&sink, None).unwrap();
        writer.SetInputMediaType(0, ty, None).unwrap();
        writer.BeginWriting().unwrap();
        for sample in samples {
            writer.WriteSample(0, sample).unwrap();
        }
        writer.Finalize().unwrap();
        sink.Shutdown().unwrap();
    });
    assert!(fs::read(output).unwrap().windows(4).any(|s| s == b"moof"));
}

#[cfg(windows)]
fn fixtures(dir: &Path) {
    media_samples::video(&dir.join("clip.mp4"), &[40; 30]);
    fragment(&dir.join("clip.mp4"), &dir.join("frag.mp4"), true);
    let delays = [[40; 10].as_slice(), &[80; 9], &[40]].concat();
    media_samples::video(&dir.join("vfr.mp4"), &delays);
}

#[cfg(windows)]
#[test]
fn actual_video_metadata() {
    let tmp = Temp::new();
    let dir = &tmp.0;
    fixtures(dir);
    for (name, count, duration) in [
        ("clip.mp4", 30, 1200),
        ("vfr.mp4", 20, 1160),
        ("frag.mp4", 30, 1200),
    ] {
        let meta = probe_video(&dir.join(name)).unwrap();
        println!("{name} {meta:?}");
        assert_eq!(
            (meta.width, meta.height, meta.nb_frames, meta.duration_ms),
            (160, 90, count, duration)
        );
    }
}

#[cfg(windows)]
#[test]
fn actual_lossless_mux() {
    use vdl_core::media_tools::mux_video_audio;
    let tmp = Temp::new();
    let dir = &tmp.0;
    fixtures(dir);
    let audio = dir.join("audio.m4a");
    media_samples::audio(&audio, 440.0, 16000);
    let packets = media_samples::packets(&audio, false);
    let fragmented_audio = dir.join("frag.m4a");
    fragment(&audio, &fragmented_audio, false);
    // 系统从分片读取 H.264 时会在片段边界插入 SPS/PPS，逐包对照使用分片前的同源视频。
    for (video, reference, audio) in [
        ("clip.mp4", "clip.mp4", &audio),
        ("vfr.mp4", "vfr.mp4", &audio),
        ("frag.mp4", "clip.mp4", &fragmented_audio),
    ] {
        let output = dir.join(format!("mux-{video}"));
        let input = dir.join(video);
        let before = probe_video(&input).unwrap();
        mux_video_audio(&input, audio, &output).unwrap();
        let meta = probe_video(&output).unwrap();
        assert!(media_samples::packets(&output, false) == packets);
        let expected = media_samples::packets(&dir.join(reference), true);
        assert!(media_samples::packets(&output, true) == expected);
        assert_eq!(
            (meta.duration_ms, meta.nb_frames),
            (before.duration_ms, before.nb_frames)
        );
        println!(
            "{video} + AAC {} 帧 / {} 毫秒",
            meta.nb_frames, meta.duration_ms
        );
    }
}

#[cfg(windows)]
#[test]
fn actual_cut_gif() {
    use vdl_core::media_tools::{mp4_to_gif_advanced, Mp4ToGifOptions};
    let tmp = Temp::new();
    let dir = &tmp.0;
    media_samples::video(&dir.join("clip.mp4"), &[40; 30]);
    let opts = Mp4ToGifOptions {
        start_sec: 0.12,
        duration_sec: Some(0.64),
        fps: 10,
        width: Some(96),
        colors: 64,
        overwrite: true,
        ..Default::default()
    };
    let output = dir.join("clip.gif");
    let result =
        mp4_to_gif_advanced(&dir.join("clip.mp4"), &output, &opts, None, |_, _, _| {}).unwrap();
    let mut decoder = gif::DecodeOptions::new()
        .read_info(fs::File::open(&output).unwrap())
        .unwrap();
    let mut times = Vec::new();
    while let Some(frame) = decoder.read_next_frame().unwrap() {
        times.push(u64::from(frame.delay) * 10);
    }
    println!("GIF {times:?}, {}x{}", result.width, result.height);
    assert_eq!(result.width, 96);
    assert_eq!(result.height, 54);
    assert_eq!(times.len(), result.frames);
    assert_eq!(times.iter().sum::<u64>(), 640);
    assert_eq!(result.duration_ms, 640);
    let old = fs::read(&output).unwrap();
    let cancelled = AtomicBool::new(false);
    let result = mp4_to_gif_advanced(
        &dir.join("clip.mp4"),
        &output,
        &opts,
        Some(&cancelled),
        |_, _, _| cancelled.store(true, Ordering::Relaxed),
    );
    assert!(result.unwrap_err().contains("取消"));
    assert_eq!(fs::read(output).unwrap(), old);
}

#[cfg(windows)]
#[test]
fn actual_frames_and_cover() {
    use vdl_core::media_tools::{
        export_raw_frames_range, export_video_frames, extract_cover_frame, RawFramesOptions,
    };
    let tmp = Temp::new();
    let dir = &tmp.0;
    let input = dir.join("clip.mp4");
    media_samples::video(&input, &[40; 30]);
    let export = Temp::new();
    let output = export.0.join("封面.jpg");
    fs::File::create(&output).unwrap();
    extract_cover_frame(&input, &output).unwrap();
    assert_eq!(image::image_dimensions(&output).unwrap(), (160, 90));
    for ext in ["png", "jpg", "bmp", "tif"] {
        let dest = export.0.join(ext);
        let opts = RawFramesOptions {
            start_sec: 0.12,
            end_sec: 0.32,
            format: ext.to_owned(),
            compression_level: 1,
        };
        let result = export_raw_frames_range(&input, &dest, &opts, None, |_, _, _| {}).unwrap();
        assert_eq!(result.frames, 5);
        assert_eq!(result.frames, fs::read_dir(&dest).unwrap().count());
        for frame in &result.files {
            assert!(Path::new(frame).is_file());
            assert_eq!(image::image_dimensions(frame).unwrap(), (160, 90));
        }
        let old = fs::read(&result.files[0]).unwrap();
        let flag = AtomicBool::new(false);
        let err = export_raw_frames_range(&input, &dest, &opts, Some(&flag), |n, _, _| {
            if n > 0 {
                flag.store(true, Ordering::Relaxed)
            }
        })
        .unwrap_err();
        assert!(err.contains("取消"));
        assert_eq!(fs::read(&result.files[0]).unwrap(), old);
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 5);
    }
    let step = export_video_frames(&input, &export.0.join("step"), 0.4, "png").unwrap();
    let key = export_video_frames(&input, &export.0.join("key"), 0.0, "jpg").unwrap();
    assert_eq!((step, key), (3, 1));
    println!("4 种格式各导出 5 帧，间隔抽取 {step} 帧，关键帧 {key} 张，封面尺寸正确");
}

#[cfg(windows)]
#[test]
fn native_only_webp_to_mp4_to_frames() {
    use vdl_core::media_tools::{
        export_raw_frames_range,
        webp::{convert, WebpOptions},
        RawFramesOptions,
    };
    let dir = Temp::new();
    let target = dir.0.join("合成.mp4");
    let mut images = Vec::new();
    for (i, rgb) in [[240u8, 0, 0], [0, 240, 0], [0, 0, 240]]
        .into_iter()
        .enumerate()
    {
        let path = dir.0.join(format!("{i}.webp"));
        image_webp::WebPEncoder::new(fs::File::create(&path).unwrap())
            .encode(&rgb.repeat(95 * 63), 95, 63, image_webp::ColorType::Rgb8)
            .unwrap();
        images.push(path);
    }
    let opts = WebpOptions {
        background: "#fff".into(),
        crf: 18,
        overwrite: false,
    };
    let meta = convert(
        &images,
        &target,
        &opts,
        &AtomicBool::new(false),
        |_, _, _| {},
    )
    .unwrap();
    assert_eq!(
        (meta.width, meta.height, meta.frames, meta.duration_ms),
        (96, 64, 3, 300)
    );
    let frames = export_raw_frames_range(
        &target,
        &dir.0.join("frames"),
        &RawFramesOptions {
            end_sec: 0.3,
            ..Default::default()
        },
        None,
        |_, _, _| {},
    )
    .unwrap();
    assert_eq!(frames.frames, 3);
    for (i, path) in frames.files.iter().enumerate() {
        let pixels = image::open(path).unwrap().into_rgb8();
        assert_eq!(pixels.dimensions(), (96, 64));
        assert!(pixels.get_pixel(50, 30)[i] > 210);
    }
}
