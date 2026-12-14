//! 桌面便携版仅包含主程序和解析内核。用法见 docs/windows-release.md。
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

fn digest(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    if args.len() != 4 {
        return Err("用法：package_vdl <编译目录> <yt-dlp.exe> <官方 SHA256> <新输出目录>".into());
    }
    let bin = PathBuf::from(&args[0]);
    let kernel = PathBuf::from(&args[1]);
    let dest = PathBuf::from(&args[3]);
    let expected = args[2].to_str().ok_or("无效的 SHA256")?;
    package(&bin, &kernel, expected, &dest)
}

fn package(
    bin: &Path,
    kernel: &Path,
    expected: &str,
    dest: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    if !digest(kernel)?.eq_ignore_ascii_case(expected) || kernel.metadata()?.len() < 1024 * 1024 {
        return Err("内核摘要或文件大小异常".into());
    }
    let files = [
        (bin.join("vdl-app.exe"), "vdl-app.exe"),
        (kernel.to_owned(), "yt-dlp.exe"),
    ];
    let parent = dest.parent().ok_or("无效的输出路径")?;
    fs::create_dir_all(parent)?;
    if dest.try_exists()? {
        return Err("目标已存在，拒绝覆盖".into());
    }
    let staging = parent.join(format!(".vdl-stage-{}", std::process::id()));
    fs::create_dir(&staging)?;
    let result = (|| -> io::Result<()> {
        for (input, name) in &files {
            let output = staging.join(name);
            let mut input_file = fs::File::open(input)?;
            let mut out = fs::File::create_new(&output)?;
            io::copy(&mut input_file, &mut out)?;
            out.sync_all()?;
            drop(out);
            let hash = digest(&output)?;
            if hash != digest(input)?
                || (*name == "yt-dlp.exe" && !hash.eq_ignore_ascii_case(expected))
            {
                return Err(io::Error::other("产物哈希不匹配"));
            }
            println!("{hash}  {name}");
        }
        fs::rename(&staging, dest)
    })();
    if result.is_err() {
        for (_, file) in files {
            let _ = fs::remove_file(staging.join(file));
        }
        let _ = fs::remove_dir(staging);
    }
    result?;
    Ok(())
}

#[test]
fn portable_contains_only_desktop_and_kernel() {
    let root = env::temp_dir().join(format!("_tmp_vdl_package_{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let kernel = root.join("yt-dlp.exe");
    fs::write(&kernel, vec![42u8; 1024 * 1024]).unwrap();
    let sha = digest(&kernel).unwrap();
    fs::write(root.join("vdl-app.exe"), b"desktop").unwrap();
    fs::write(root.join("config.json"), b"{}").unwrap();
    for case in ["without-cli", "with-cli"] {
        if case == "with-cli" {
            fs::write(root.join("vdl-cli.exe"), b"optional").unwrap();
        }
        let dest = root.join(case);
        package(&root, &kernel, &sha, &dest).unwrap();
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 2);
        assert_eq!(fs::read(dest.join("vdl-app.exe")).unwrap(), b"desktop");
        assert_eq!(digest(&dest.join("yt-dlp.exe")).unwrap(), sha);
    }
    fs::remove_dir_all(root).unwrap();
}
