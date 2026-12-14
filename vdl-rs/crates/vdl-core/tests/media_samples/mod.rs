//! 从本地构造的像素和 PCM 生成 H.264、AAC 样本，无需预置媒体文件。
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use vdl_core::media_tools::webp::{convert, WebpOptions};
use windows::core::HSTRING;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

fn chunk(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = [tag.as_slice(), &(data.len() as u32).to_le_bytes(), data].concat();
    if data.len() % 2 == 1 {
        out.push(0);
    }
    out
}

pub fn video(output: &Path, delays: &[u32]) {
    let src = output.with_extension("webp");
    let mut webp = b"WEBP".to_vec();
    webp.extend(chunk(b"VP8X", &[2, 0, 0, 0, 159, 0, 0, 89, 0, 0]));
    webp.extend(chunk(b"ANIM", &[0; 6]));
    for (i, ms) in delays.iter().enumerate() {
        let mut frame = vec![0, 0, 0, 0, 0, 0, 159, 0, 0, 89, 0, 0];
        frame.extend(&ms.to_le_bytes()[..3]);
        frame.push(2);
        let mut pixels = Vec::new();
        for y in 0..90 {
            for x in 0..160 {
                pixels.extend_from_slice(&[x, y, (i * 6) as u8]);
            }
        }
        let mut still = Vec::new();
        image_webp::WebPEncoder::new(&mut still)
            .encode(&pixels, 160, 90, image_webp::ColorType::Rgb8)
            .unwrap();
        frame.extend_from_slice(&still[12..]);
        webp.extend(chunk(b"ANMF", &frame));
    }
    fs::write(&src, chunk(b"RIFF", &webp)).unwrap();
    let opts = WebpOptions {
        background: "#fff".into(),
        crf: 18,
        overwrite: false,
    };
    let info = convert(&[src], output, &opts, &AtomicBool::new(false), |_, _, _| {}).unwrap();
    assert_eq!(info.frames, delays.len() as u64);
    assert_eq!(
        info.duration_ms,
        delays.iter().copied().map(u64::from).sum::<u64>()
    );
}

struct Runtime;

impl Runtime {
    fn start() -> Self {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
        }
        Self
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

/// 48 kHz 双声道，60 段各 20 ms。
pub fn audio(output: &Path, hz: f64, bytes_per_sec: u32) {
    let _runtime = Runtime::start();
    unsafe {
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(output), None, None).unwrap();
        let ty = |subtype, rate| {
            let t = MFCreateMediaType().unwrap();
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).unwrap();
            t.SetGUID(&MF_MT_SUBTYPE, subtype).unwrap();
            t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2).unwrap();
            t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48000).unwrap();
            t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).unwrap();
            t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate)
                .unwrap();
            t
        };
        let index = writer
            .AddStream(&ty(&MFAudioFormat_AAC, bytes_per_sec))
            .unwrap();
        let input = ty(&MFAudioFormat_PCM, 48000 * 4);
        input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4).unwrap();
        writer.SetInputMediaType(index, &input, None).unwrap();
        writer.BeginWriting().unwrap();
        for i in 0..60 {
            let mut pcm = [0i16; 960 * 2];
            for (n, pair) in pcm.chunks_exact_mut(2).enumerate() {
                let phase = (i * 960 + n) as f64 * std::f64::consts::TAU * hz / 48000.;
                pair.fill((phase.sin() * 8000.) as i16);
            }
            let len = std::mem::size_of_val(&pcm) as u32;
            let buffer = MFCreateMemoryBuffer(len).unwrap();
            let mut dst = std::ptr::null_mut();
            buffer.Lock(&mut dst, None, None).unwrap();
            // 两块缓冲区独立且长度均为 len，在提交样本前释放锁。
            std::ptr::copy_nonoverlapping(pcm.as_ptr().cast::<u8>(), dst, len as usize);
            buffer.Unlock().unwrap();
            buffer.SetCurrentLength(len).unwrap();
            let sample = MFCreateSample().unwrap();
            sample.AddBuffer(&buffer).unwrap();
            sample.SetSampleTime(i as i64 * 200_000).unwrap();
            sample.SetSampleDuration(200_000).unwrap();
            writer.WriteSample(index, &sample).unwrap();
        }
        writer.Finalize().unwrap();
    }
}

/// 顺序读取本地压缩样本。只在此函数内访问系统媒体对象。
pub fn with_samples<T>(
    input: &Path,
    video: bool,
    inspect: impl FnOnce(&IMFMediaType, &[IMFSample]) -> T,
) -> T {
    let _runtime = Runtime::start();
    let track = if video {
        MF_SOURCE_READER_FIRST_VIDEO_STREAM
    } else {
        MF_SOURCE_READER_FIRST_AUDIO_STREAM
    }
    .0 as u32;
    let mut packets = Vec::new();
    unsafe {
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(input), None).unwrap();
        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .unwrap();
        reader.SetStreamSelection(track, true).unwrap();
        let ty = reader.GetCurrentMediaType(track).unwrap();
        assert_eq!(
            ty.GetGUID(&MF_MT_SUBTYPE).unwrap(),
            if video {
                MFVideoFormat_H264
            } else {
                MFAudioFormat_AAC
            }
        );
        for _ in 0..256 {
            let (mut flags, mut sample) = (0, None);
            reader
                .ReadSample(track, 0, None, Some(&mut flags), None, Some(&mut sample))
                .unwrap();
            assert_eq!(flags & MF_SOURCE_READERF_ERROR.0 as u32, 0);
            if let Some(sample) = sample {
                packets.push(sample);
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                assert!(!packets.is_empty());
                return inspect(&ty, &packets);
            }
        }
    }
    panic!("音视频样本未正常结束");
}

/// 读回原始压缩样本，独立核对合流后的轨道内容。
pub fn packets(input: &Path, video: bool) -> Vec<Vec<u8>> {
    with_samples(input, video, |_, samples| {
        samples
            .iter()
            .map(|sample| unsafe {
                let buf = sample.ConvertToContiguousBuffer().unwrap();
                let (mut p, mut len) = (std::ptr::null_mut(), 0);
                buf.Lock(&mut p, None, Some(&mut len)).unwrap();
                // 只在锁住的有效区间内读取和拷贝。
                assert!(!p.is_null() && len > 0);
                let bytes = std::slice::from_raw_parts(p, len as usize).to_vec();
                buf.Unlock().unwrap();
                bytes
            })
            .collect()
    })
}
