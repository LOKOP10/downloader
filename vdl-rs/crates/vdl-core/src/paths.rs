//! 统一路径与资产定位（无论从 `target/release/` 还是部署目录启动，都能自动找到配置、ffmpeg、Sidecar 与登录 profile）。
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct RuntimePaths {
    pub app_base_dir: PathBuf,
    pub config_path: PathBuf,
    pub seed_config_path: Option<PathBuf>,
    pub profile_root_dir: PathBuf,
    pub sidecar_root: Option<PathBuf>,
    pub sidecar_python: Option<PathBuf>,
    pub tools_dir: PathBuf,
}

fn collect_search_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_ancestors = |start: PathBuf| {
        for p in start.ancestors().take(6) {
            let pb = p.to_path_buf();
            if !roots.contains(&pb) {
                roots.push(pb);
            }
        }
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            push_ancestors(dir.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        push_ancestors(cwd);
    }
    roots
}

pub fn discover_runtime_paths() -> RuntimePaths {
    let roots = collect_search_roots();
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));

    // 1. Sidecar Python (douyin-downloader/.venv/Scripts/python.exe + app/core/sites.py)
    let mut sidecar_root = None;
    let mut sidecar_python = None;
    for r in &roots {
        for cand_root in [r.clone(), r.join("douyin-downloader")] {
            let py = cand_root.join(".venv").join("Scripts").join("python.exe");
            let sites = cand_root.join("app").join("core").join("sites.py");
            if py.is_file() && sites.is_file() {
                sidecar_root = Some(cand_root);
                sidecar_python = Some(py);
                break;
            }
        }
        if sidecar_python.is_some() {
            break;
        }
    }

    // 2. 探测已有 Cookie / Profile 资产目录（优先包含 edge_profile_bili / config.json 的真实用户运行时目录）
    let mut seed_config_path = None;
    let mut profile_root_dir = exe_dir.clone();
    for r in &roots {
        for cand in [
            r.join("douyin-downloader").join("dist").join("1.8.19.4"),
            r.join("dist").join("1.8.19.4"),
            r.join("douyin-downloader"),
            r.clone(),
        ] {
            let cfg = cand.join("config.json");
            if cfg.is_file() {
                if seed_config_path.is_none() {
                    seed_config_path = Some(cfg);
                }
                if cand.join("edge_profile").is_dir() || cand.join("edge_profile_bili").is_dir() {
                    profile_root_dir = cand;
                    break;
                }
            }
        }
        if profile_root_dir != exe_dir {
            break;
        }
    }

    // 3. 应用自身的配置落盘目录：若从 Cargo `target/debug` 或 `target/release` 启动则统一落在 `vdl-rs/`，
    //    部署到独立目录（同级存在 config.json）则落在 exe 同级，不污染原 `dist/1.8.19.4`。
    let in_cargo_target = exe_dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some("target");

    let vdl_rs_root = roots
        .iter()
        .find(|r| r.file_name().and_then(|n| n.to_str()) == Some("vdl-rs") && r.join("Cargo.toml").is_file())
        .cloned();

    let app_base_dir = if in_cargo_target {
        vdl_rs_root.unwrap_or_else(|| exe_dir.clone())
    } else if exe_dir.join("config.json").is_file() {
        exe_dir.clone()
    } else if let Some(ref rs) = vdl_rs_root {
        rs.clone()
    } else {
        exe_dir.clone()
    };
    let config_path = app_base_dir.join("config.json");

    let tools_dir = sidecar_root
        .as_ref()
        .map(|s| s.join("tools"))
        .filter(|t| t.join("ffmpeg.exe").is_file())
        .unwrap_or_else(|| app_base_dir.join("tools"));

    RuntimePaths {
        app_base_dir,
        config_path,
        seed_config_path,
        profile_root_dir,
        sidecar_root,
        sidecar_python,
        tools_dir,
    }
}
