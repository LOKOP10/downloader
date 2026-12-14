//! 本地媒体命令直接调用桌面端共用的原生媒体工具。
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use vdl_core::media_tools::{
    export_raw_frames_range, extract_cover_frame, mp4_to_gif_advanced, mux_video_audio,
    probe_video, webp, Mp4ToGifOptions, RawFramesOptions,
};

pub const HELP: &str = "vdl-cli media probe <视频>
vdl-cli media mux <视频> <音频> <输出.mp4>
vdl-cli media cover <视频> <封面.jpg>
vdl-cli media frames <视频> <新目录> <起始秒> <结束秒>
vdl-cli media gif <视频.mp4> <输出.gif> [起始秒 [时长秒]]
vdl-cli media webp <输出.mp4> <输入.webp> [更多输入.webp ...]";

fn seconds(s: &str) -> Result<f64, String> {
    s.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .ok_or_else(|| format!("秒数无效：{s}"))
}

// 封面和合流接口支持替换，命令行用同目录的排他硬链接发布，避免覆盖已有文件。
fn publish(
    output: &Path,
    write: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<Value, String> {
    let name = output.file_name().ok_or("输出路径无效")?;
    if output.try_exists().map_err(|e| e.to_string())? {
        return Err(format!("输出已存在：{}", output.display()));
    }
    let dir = output.with_file_name(format!(".vdl-media-{}", std::process::id()));
    fs::create_dir(&dir).map_err(|e| format!("无法创建临时目录：{e}"))?;
    let tmp = dir.join(name);
    let result = write(&tmp)
        .and_then(|_| fs::hard_link(&tmp, output).map_err(|e| format!("无法发布输出：{e}")));
    let _ = fs::remove_file(&tmp);
    let _ = fs::remove_dir(dir);
    result.map(|_| json!({"output": output}))
}

pub fn run(args: &[String]) -> Result<Value, String> {
    let Some((cmd, args)) = args.split_first() else {
        return Err(HELP.into());
    };
    match (cmd.as_str(), args) {
        ("probe", [input]) => Ok(json!(probe_video(Path::new(input))?)),
        ("mux", [video, audio, output]) => {
            let out = Path::new(output);
            if !out
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
            {
                return Err("合流输出应为 .mp4".into());
            }
            publish(out, |p| {
                mux_video_audio(Path::new(video), Path::new(audio), p)
            })
        }
        ("cover", [input, output]) => publish(Path::new(output), |p| {
            extract_cover_frame(Path::new(input), p)
        }),
        ("frames", [input, dir, start, end]) => {
            let opts = RawFramesOptions {
                start_sec: seconds(start)?,
                end_sec: seconds(end)?,
                ..Default::default()
            };
            fs::create_dir(dir).map_err(|e| format!("输出必须是新目录：{e}"))?;
            let result = export_raw_frames_range(
                Path::new(input),
                Path::new(dir),
                &opts,
                None,
                |_, _, _| {},
            );
            if result.is_err() {
                let _ = fs::remove_dir(dir);
            }
            Ok(json!(result?))
        }
        ("gif", [input, output, options @ ..]) if options.len() <= 2 => {
            let opts = Mp4ToGifOptions {
                start_sec: options
                    .first()
                    .map(|v| seconds(v))
                    .transpose()?
                    .unwrap_or(0.0),
                duration_sec: options.get(1).map(|v| seconds(v)).transpose()?,
                ..Default::default()
            };
            Ok(json!(mp4_to_gif_advanced(
                Path::new(input),
                Path::new(output),
                &opts,
                None,
                |_, _, _| {}
            )?))
        }
        ("webp", [output, sources @ ..]) if !sources.is_empty() => {
            let inputs: Vec<_> = sources.iter().map(PathBuf::from).collect();
            let opts = webp::WebpOptions {
                background: "#ffffff".into(),
                crf: 18,
                overwrite: false,
            };
            let meta = webp::convert(
                &inputs,
                Path::new(output),
                &opts,
                &AtomicBool::new(false),
                |_, _, _| {},
            )?;
            Ok(json!(meta))
        }
        _ => Err(HELP.into()),
    }
}
