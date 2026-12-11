//! Windows 编译期资源注入：将 `vdl-rs/assets/app.ico`、版本信息及可选内置 `FFmpeg` 归档编译为 `.res` 嵌入 `vdl-app.exe`。
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(vdl_embedded_ffmpeg)");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let assets_dir = manifest_dir.join("../../assets");
    let tools_dir = manifest_dir.join("../../tools");
    let rc_file = assets_dir.join("app.rc");
    let ico_file = assets_dir.join("app.ico");
    let rgba_file = assets_dir.join("app_64.rgba");
    let ffmpeg_exe = tools_dir.join("ffmpeg.exe");
    let ffprobe_exe = tools_dir.join("ffprobe.exe");

    println!("cargo:rerun-if-changed={}", rc_file.display());
    println!("cargo:rerun-if-changed={}", ico_file.display());
    println!("cargo:rerun-if-changed={}", rgba_file.display());
    println!("cargo:rerun-if-changed={}", ffmpeg_exe.display());
    println!("cargo:rerun-if-changed={}", ffprobe_exe.display());
    println!("cargo:rerun-if-env-changed=RC");
    println!("cargo:rerun-if-env-changed=VDL_EMBED_FFMPEG");

    if !rc_file.is_file() || !ico_file.is_file() {
        println!(
            "cargo:warning=缺少图标资源文件，跳过 EXE 图标注入: {}",
            rc_file.display()
        );
        return;
    }

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=未找到 Windows SDK rc.exe，跳过 EXE 图标及资源注入");
        return;
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let embed_disabled = env::var("VDL_EMBED_FFMPEG")
        .map(|v| matches!(v.trim(), "0" | "false" | "FALSE" | "no" | "NO"))
        .unwrap_or(false);

    let embedded_zip = if !embed_disabled && ffmpeg_exe.is_file() {
        prepare_embedded_ffmpeg_zip(&tools_dir, &ffmpeg_exe, &ffprobe_exe, &out_dir)
    } else {
        None
    };

    let res_file = out_dir.join("vdl_app_res.res");
    let base_rc = fs::read_to_string(&rc_file).unwrap_or_default();
    let versioned = versioned_resource(&base_rc);
    let combined = if let Some(ref zip_path) = embedded_zip {
        let escaped = zip_path.to_string_lossy().replace('\\', "\\\\");
        format!("{versioned}\r\n101 RCDATA \"{escaped}\"\r\n")
    } else {
        versioned
    };
    let combined_rc = out_dir.join("vdl_app_combined.rc");
    let rc_input = if let Err(e) = fs::write(&combined_rc, combined) {
        println!("cargo:warning=生成带版本号的 .rc 失败，将回退基础资源: {e}");
        rc_file.clone()
    } else {
        combined_rc
    };
    let has_embed_in_rc = embedded_zip.is_some() && rc_input != rc_file;

    let output = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/I")
        .arg(&assets_dir)
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_input)
        .output();

    match output {
        Ok(out) if out.status.success() && res_file.is_file() => {
            println!("cargo:rustc-link-arg={}", res_file.display());
            if has_embed_in_rc {
                println!("cargo:rustc-cfg=vdl_embedded_ffmpeg");
            }
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            println!(
                "cargo:warning=rc.exe 编译资源失败 ({}): {} {}",
                rc_exe.display(),
                stdout.trim(),
                err.trim()
            );
        }
        Err(e) => {
            println!(
                "cargo:warning=启动 rc.exe 失败 ({}): {e}",
                rc_exe.display()
            );
        }
    }
}


/// 把 app.rc 的 VERSIONINFO 版本改成 Cargo 包版本，避免每次发版手改资源文件。
fn versioned_resource(source: &str) -> String {
    let parts: Vec<u32> = env::var("CARGO_PKG_VERSION")
        .unwrap_or_else(|_| "0.0.0".into())
        .split('.')
        .map(|p| p.parse().unwrap_or(0))
        .collect();
    let major = parts.first().copied().unwrap_or(0);
    let minor = parts.get(1).copied().unwrap_or(0);
    let patch = parts.get(2).copied().unwrap_or(0);
    let dotted = format!("{major}.{minor}.{patch}.0");
    let comma = format!("{major},{minor},{patch},0");
    source
        .lines()
        .map(|line| {
            let trimmed = line.trim_start();
            let indent = &line[..line.len() - trimmed.len()];
            if trimmed.starts_with("FILEVERSION ") {
                format!("{indent}FILEVERSION {comma}")
            } else if trimmed.starts_with("PRODUCTVERSION ") {
                format!("{indent}PRODUCTVERSION {comma}")
            } else if trimmed.starts_with("VALUE \"FileVersion\"") {
                format!("{indent}VALUE \"FileVersion\", \"{dotted}\"")
            } else if trimmed.starts_with("VALUE \"ProductVersion\"") {
                format!("{indent}VALUE \"ProductVersion\", \"{dotted}\"")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn modified_time(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

fn is_valid_zip_file(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && &magic == b"PK\x03\x04"
}

fn prepare_embedded_ffmpeg_zip(
    tools_dir: &Path,
    ffmpeg_exe: &Path,
    ffprobe_exe: &Path,
    out_dir: &Path,
) -> Option<PathBuf> {
    let bundle_zip = out_dir.join("ffmpeg_bundle.zip");
    let up_to_date = is_valid_zip_file(&bundle_zip)
        && fs::metadata(&bundle_zip).map(|m| m.len() > 0).unwrap_or(false)
        && match (modified_time(&bundle_zip), modified_time(ffmpeg_exe)) {
            (Some(zb), Some(ff)) => {
                zb >= ff
                    && (!ffprobe_exe.is_file()
                        || modified_time(ffprobe_exe).is_none_or(|fp| zb >= fp))
            }
            _ => false,
        };
    if up_to_date {
        return Some(bundle_zip);
    }

    // 临时文件名必须以 `.zip` 结尾，确保 `tar.exe -a` 识别并启用 ZIP Deflate 压缩（而非回退为未压缩 `.tar`）
    let tmp_zip = out_dir.join("ffmpeg_bundle.tmp.zip");
    let _ = fs::remove_file(&tmp_zip);
    let _ = fs::remove_file(out_dir.join("ffmpeg_bundle.zip.tmp"));

    let mut args: Vec<String> = vec![
        "-a".into(),
        "-cf".into(),
        tmp_zip.to_string_lossy().into_owned(),
        "-C".into(),
        tools_dir.to_string_lossy().into_owned(),
        "ffmpeg.exe".into(),
    ];
    if ffprobe_exe.is_file() {
        args.push("ffprobe.exe".into());
    }

    let out = match Command::new("tar.exe").args(&args).output() {
        Ok(o) => o,
        Err(e) => {
            println!("cargo:warning=未找到系统 tar.exe，跳过内置 FFmpeg 打包: {e}");
            return None;
        }
    };
    if !out.status.success() || !is_valid_zip_file(&tmp_zip) {
        let _ = fs::remove_file(&tmp_zip);
        println!(
            "cargo:warning=打包内置 FFmpeg ZIP 失败，将回退无内置模式: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return None;
    }

    if fs::rename(&tmp_zip, &bundle_zip).is_err() {
        if fs::copy(&tmp_zip, &bundle_zip).is_err() {
            let _ = fs::remove_file(&tmp_zip);
            return None;
        }
        let _ = fs::remove_file(&tmp_zip);
    }
    Some(bundle_zip)
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("RC") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }

    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86") => "x86",
        Ok("aarch64") => "arm64",
        _ => "x64",
    };

    // 1. 先检查 PATH
    if let Ok(path_env) = env::var("PATH") {
        for dir in env::split_paths(&path_env) {
            let cand = dir.join("rc.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    // 2. 检查 WindowsSdkDir + WindowsSDKVersion
    if let (Ok(sdk_dir), Ok(sdk_ver)) = (env::var("WindowsSdkDir"), env::var("WindowsSDKVersion"))
    {
        let ver = sdk_ver.trim_end_matches(['\\', '/']);
        let cand = Path::new(&sdk_dir)
            .join("bin")
            .join(ver)
            .join(arch)
            .join("rc.exe");
        if cand.is_file() {
            return Some(cand);
        }
    }

    // 3. 扫描默认 Windows Kits 安装目录并按版本号降序选择最新可用 rc.exe
    let mut roots = vec![
        PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin"),
        PathBuf::from(r"C:\Program Files\Windows Kits\10\bin"),
    ];
    if let Ok(pf86) = env::var("ProgramFiles(x86)") {
        roots.push(Path::new(&pf86).join(r"Windows Kits\10\bin"));
    }

    let mut found: Vec<(Vec<u32>, PathBuf)> = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let ver_str = entry.file_name().to_string_lossy().into_owned();
            let parts: Vec<u32> = ver_str
                .split('.')
                .filter_map(|s| s.parse::<u32>().ok())
                .collect();
            if parts.is_empty() {
                continue;
            }
            let cand = entry.path().join(arch).join("rc.exe");
            if cand.is_file() {
                found.push((parts, cand));
            }
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().next().map(|(_, p)| p)
}
