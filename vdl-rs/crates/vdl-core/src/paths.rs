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

    // 1. 独立定位 Sidecar 脚本根目录（含 app/core/sites.py，优先 vdl-rs/sidecar 或 exe 同级 sidecar）
    let mut sidecar_root: Option<PathBuf> = None;
    for r in &roots {
        for cand_root in [
            r.join("sidecar"),
            r.join("vdl-rs").join("sidecar"),
            r.clone(),
        ] {
            if cand_root.join("app").join("core").join("sites.py").is_file() {
                sidecar_root = Some(cand_root);
                break;
            }
        }
        if sidecar_root.is_some() {
            break;
        }
    }

    // 2. 独立定位 Python 运行时（优先 sidecar/.venv -> vdl-rs/.venv）
    let mut sidecar_python: Option<PathBuf> = None;
    let mut py_roots = Vec::new();
    if let Some(ref sr) = sidecar_root {
        py_roots.push(sr.clone());
    }
    for r in &roots {
        py_roots.push(r.clone());
        py_roots.push(r.join("vdl-rs"));
        py_roots.push(r.join("sidecar"));
    }
    for pr in py_roots {
        let py = pr.join(".venv").join("Scripts").join("python.exe");
        if py.is_file() {
            sidecar_python = Some(py);
            break;
        }
    }

    // 3. 探测已有 Cookie / Profile 资产目录（优先 vdl-rs/profiles 与同级 edge_profile*，再收集种子 config.json）
    let mut seed_config_path = None;
    let mut profile_root_dir = exe_dir.clone();
    let mut profile_found = false;
    for r in &roots {
        for cand in [
            r.join("profiles"),
            r.join("vdl-rs").join("profiles"),
            r.join("vdl-rs"),
            r.clone(),
        ] {
            let cfg = cand.join("config.json");
            if seed_config_path.is_none() && cfg.is_file() {
                seed_config_path = Some(cfg);
            }
            if !profile_found
                && (cand.join("edge_profile").is_dir() || cand.join("edge_profile_bili").is_dir())
            {
                profile_root_dir = cand;
                profile_found = true;
            }
        }
        if profile_found && seed_config_path.is_some() {
            break;
        }
    }

    // 4. 应用自身的配置落盘目录：若从 Cargo `target/debug` 或 `target/release` 启动则统一落在 `vdl-rs/`，
    //    部署到独立目录（同级存在 config.json）则落在 exe 同级。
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
