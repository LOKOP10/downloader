//! 桌面原生资源，包含应用图标与版本信息。
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let assets_dir = manifest_dir.join("../../assets");
    let rc_file = assets_dir.join("app.rc");
    let ico_file = assets_dir.join("app.ico");
    let rgba_file = assets_dir.join("app_64.rgba");

    println!("cargo:rerun-if-changed={}", rc_file.display());
    println!("cargo:rerun-if-changed={}", ico_file.display());
    println!("cargo:rerun-if-changed={}", rgba_file.display());
    println!("cargo:rerun-if-env-changed=RC");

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
    let res_file = out_dir.join("vdl_app_res.res");
    let base_rc = fs::read_to_string(&rc_file).unwrap_or_default();
    let versioned = versioned_resource(&base_rc);
    let combined_rc = out_dir.join("vdl_app_combined.rc");
    let rc_input = if let Err(e) = fs::write(&combined_rc, versioned) {
        println!("cargo:warning=生成带版本号的 .rc 失败，将回退基础资源: {e}");
        rc_file.clone()
    } else {
        combined_rc
    };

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
            println!("cargo:warning=启动 rc.exe 失败 ({}): {e}", rc_exe.display());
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
    if let (Ok(sdk_dir), Ok(sdk_ver)) = (env::var("WindowsSdkDir"), env::var("WindowsSDKVersion")) {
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
