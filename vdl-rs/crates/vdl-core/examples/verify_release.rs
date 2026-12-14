//! 对已构建的 CLI 做纯本地回归。所有样本均由本项目在临时目录生成。
#[path = "../tests/media_samples/mod.rs"]
mod media_samples;
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

struct Work(PathBuf);
impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn main() {
    let cli = PathBuf::from(env::args_os().nth(1).expect("传入待验收的 vdl-cli.exe"))
        .canonicalize()
        .unwrap();
    let dir = env::temp_dir().join(format!("_tmp_vdl_rust_cli_{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let _cleanup = Work(dir.clone());
    let source = dir.join("input.mp4");
    let audio = dir.join("audio.m4a");
    media_samples::video(&source, &[40; 30]);
    media_samples::audio(&audio, 440.0, 16000);
    let run = |args: &[&str], ok: bool| {
        let out = Command::new(&cli)
            .current_dir(&dir)
            .env_remove("PATH")
            .arg("media")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            ok,
            "{args:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if !ok {
            return Value::Null;
        }
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let probe = run(&["probe", "input.mp4"], true);
    assert_eq!(probe["duration_ms"], 1200);
    assert_eq!(probe["nb_frames"], 30);
    let mix = ["mux", "input.mp4", "audio.m4a", "joined.mp4"];
    run(&mix, true);
    let output = dir.join("joined.mp4");
    for (original, video) in [(&source, true), (&audio, false)] {
        let packets = media_samples::packets(original, video);
        assert!(!packets.is_empty());
        assert_eq!(packets, media_samples::packets(&output, video));
        println!("video={video} packets={}", packets.len());
    }
    let cover = ["cover", "joined.mp4", "cover.jpg"];
    run(&cover, true);
    assert_eq!(
        image::image_dimensions(dir.join("cover.jpg")).unwrap(),
        (160, 90)
    );
    let frames = ["frames", "joined.mp4", "frames", "0.12", "0.32"];
    assert_eq!(run(&frames, true)["frames"], 5);
    assert_eq!(fs::read_dir(dir.join("frames")).unwrap().count(), 5);
    let gif = ["gif", "joined.mp4", "out.gif", "0.12", "0.64"];
    let encoded = run(&gif, true);
    let mut d = gif::DecodeOptions::new()
        .read_info(fs::File::open(dir.join("out.gif")).unwrap())
        .unwrap();
    let mut sum = 0;
    while let Some(frame) = d.read_next_frame().unwrap() {
        sum += u64::from(frame.delay) * 10;
    }
    assert_eq!(sum, 640);
    assert_eq!(encoded["duration_ms"], sum);
    let webp = ["webp", "two.mp4", "input.webp", "input.webp"];
    let result = run(&webp, true);
    assert_eq!(result["frames"], 60);
    assert_eq!(result["duration_ms"], 2400);
    let merged = run(&["probe", "two.mp4"], true);
    assert_eq!(merged["duration_ms"], 2400);
    println!("source=1200 ms, GIF selection=640 ms, delay sum={sum} ms, MP4 merged=2400 ms");
    for (args, path) in [
        (&mix[..], "joined.mp4"),
        (&cover[..], "cover.jpg"),
        (&frames[..], "frames/000001.png"),
        (&gif[..], "out.gif"),
        (&webp[..], "two.mp4"),
    ] {
        let path = dir.join(Path::new(path));
        let old = fs::read(&path).unwrap();
        run(args, false);
        assert_eq!(old, fs::read(&path).unwrap());
    }
    println!("6 media commands OK, 5 existing outputs unchanged");
}
