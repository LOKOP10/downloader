//! 发现桌面数据目录。开发构建沿用工作区，独立版本只使用程序同级目录。
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct RuntimePaths {
    pub app_base_dir: PathBuf,
    pub config_path: PathBuf,
    pub seed_config_path: Option<PathBuf>,
    pub profile_root_dir: PathBuf,
}

pub fn discover_runtime_paths() -> RuntimePaths {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    runtime_paths(&exe_dir)
}

fn runtime_paths(exe_dir: &Path) -> RuntimePaths {
    let mut base = exe_dir.to_path_buf();
    if let Some(target) = exe_dir
        .ancestors()
        .take(4)
        .find(|p| p.file_name().is_some_and(|s| s == "target"))
    {
        if let Some(root) = target.parent().filter(|p| p.join("Cargo.toml").is_file()) {
            base = root.to_owned();
        }
    }
    let config_path = base.join("config.json");
    let profiles = base.join("profiles");
    let profile_root_dir = if profiles.is_dir() {
        profiles
    } else {
        base.clone()
    };
    RuntimePaths {
        app_base_dir: base,
        config_path,
        seed_config_path: None,
        profile_root_dir,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn portable_never_imports_a_parent_config() {
        let dir = Path::new("release/app");
        let paths = runtime_paths(dir);
        assert_eq!(paths.app_base_dir, dir);
        assert_eq!(paths.config_path, dir.join("config.json"));
        assert!(paths.seed_config_path.is_none());
    }
}
