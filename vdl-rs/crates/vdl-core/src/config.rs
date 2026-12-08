//! 应用配置持久化（100% 兼容现有 `config.json` 字段与原子写语义）。
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub download_path: String,
    pub cookie: String,
    pub x_cookie: String,
    pub ins_cookie: String,
    pub bili_cookie: String,
    pub xhs_cookie: String,
    pub jm_cookie: String,
    pub yt_cookie: String,
    pub naming_rule: String,
    pub max_concurrent: usize,
    pub theme: String,
    pub accent_color: String,
    pub create_author_folder: bool,
    pub download_cover: bool,
    pub auto_copy_file: bool,
    pub clipboard_sniff: bool,
    pub mica_effect: bool,
    pub reduce_motion: bool,
    pub timeout: u64,
    pub segment_download: bool,
    pub segment_connections: usize,
    pub proxy_mode: String,
    pub proxy_value: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            download_path: default_download_path().to_string_lossy().into_owned(),
            cookie: String::new(),
            x_cookie: String::new(),
            ins_cookie: String::new(),
            bili_cookie: String::new(),
            xhs_cookie: String::new(),
            jm_cookie: String::new(),
            yt_cookie: String::new(),
            naming_rule: "unique_id".to_string(),
            max_concurrent: 3,
            theme: "dark".to_string(),
            accent_color: "deepsea".to_string(),
            create_author_folder: true,
            download_cover: false,
            auto_copy_file: true,
            clipboard_sniff: true,
            mica_effect: false,
            reduce_motion: false,
            timeout: 15,
            segment_download: true,
            segment_connections: 8,
            proxy_mode: "system".to_string(),
            proxy_value: String::new(),
        }
    }
}

impl AppConfig {
    pub fn sanitize(&mut self) {
        self.max_concurrent = self.max_concurrent.clamp(1, 16);
        self.segment_connections = self.segment_connections.clamp(1, 32);
        self.timeout = self.timeout.max(1);
        if self.download_path.trim().is_empty() {
            self.download_path = default_download_path().to_string_lossy().into_owned();
        }
        if !matches!(self.proxy_mode.as_str(), "system" | "manual" | "off") {
            self.proxy_mode = "system".to_string();
        }
    }
}

pub fn default_download_path() -> PathBuf {
    dirs::download_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("DouyinDownloader")
}

#[derive(Clone)]
pub struct ConfigStore {
    path: PathBuf,
    inner: Arc<RwLock<AppConfig>>,
    load_error: Arc<RwLock<String>>,
}

impl ConfigStore {
    pub fn load_or_default(path: impl Into<PathBuf>) -> Self {
        Self::load_with_seed(path, None)
    }

    pub fn load_with_seed(path: impl Into<PathBuf>, seed: Option<&Path>) -> Self {
        let path = path.into();
        let mut cfg = AppConfig::default();
        let mut err = String::new();
        let source_path = if path.exists() {
            Some(path.as_path())
        } else {
            seed.filter(|p| p.is_file())
        };
        if let Some(src) = source_path {
            match fs::read_to_string(src) {
                Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
                    Ok(serde_json::Value::Object(map)) => {
                        if let Ok(parsed) =
                            serde_json::from_value::<AppConfig>(serde_json::Value::Object(map))
                        {
                            cfg = parsed;
                        } else {
                            err = "配置字段类型无效，已按默认值回退".to_string();
                        }
                    }
                    Ok(_) => {
                        if src == path.as_path() {
                            err = "配置根节点应为 JSON 对象".to_string();
                            Self::backup_corrupt(&path);
                        }
                    }
                    Err(e) => {
                        if src == path.as_path() {
                            err = format!("JSON 解析失败: {e}");
                            Self::backup_corrupt(&path);
                        }
                    }
                },
                Err(e) => {
                    if src == path.as_path() {
                        err = format!("读取失败: {e}");
                    }
                }
            }
        }
        cfg.sanitize();
        let store = Self {
            path: path.clone(),
            inner: Arc::new(RwLock::new(cfg.clone())),
            load_error: Arc::new(RwLock::new(err)),
        };
        if !path.exists() && seed.is_some_and(|p| p.is_file()) {
            let _ = store.save_snapshot(&cfg);
        }
        store
    }

    fn backup_corrupt(path: &Path) {
        let mut backup = path.as_os_str().to_os_string();
        backup.push(".corrupt");
        let _ = fs::rename(path, backup);
    }

    pub fn snapshot(&self) -> AppConfig {
        self.inner.read().expect("config lock poisoned").clone()
    }

    pub fn last_load_error(&self) -> String {
        self.load_error.read().expect("err lock poisoned").clone()
    }

    pub fn update(&self, mutate: impl FnOnce(&mut AppConfig)) -> Result<AppConfig, std::io::Error> {
        let updated = {
            let mut guard = self.inner.write().expect("config lock poisoned");
            mutate(&mut guard);
            guard.sanitize();
            guard.clone()
        };
        self.save_snapshot(&updated)?;
        Ok(updated)
    }

    pub fn save_snapshot(&self, cfg: &AppConfig) -> Result<(), std::io::Error> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let payload = serde_json::to_string_pretty(cfg)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut tmp = self.path.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp_path = PathBuf::from(tmp);
        {
            let mut f = fs::File::create(&tmp_path)?;
            f.write_all(payload.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp_path, &self.path)?;
        Ok(())
    }

    pub fn base_dir(&self) -> PathBuf {
        self.path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn profile_dir(&self, name: &str) -> PathBuf {
        self.base_dir().join(name)
    }
}

/// 查询 Windows 注册表判断系统当前是否使用深色应用主题（`AppsUseLightTheme == 0`）。
pub fn system_prefers_dark() -> bool {
    #[cfg(windows)]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        if let Ok(hkcu) = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        {
            if let Ok(val) = hkcu.get_value::<u32, _>("AppsUseLightTheme") {
                return val == 0;
            }
        }
    }
    true
}

pub fn resolve_theme_dark(theme: &str) -> bool {
    match theme.trim().to_ascii_lowercase().as_str() {
        "light" => false,
        "dark" => true,
        _ => system_prefers_dark(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_config_is_backed_up_and_sanitized() {
        let dir = std::env::temp_dir().join(format!("vdl_cfg_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        fs::write(&path, "[]").unwrap();

        let store = ConfigStore::load_or_default(&path);
        assert!(!store.last_load_error().is_empty());
        assert!(dir.join("config.json.corrupt").exists());
        let snap = store.snapshot();
        assert_eq!(snap.segment_connections, 8);
        assert!(snap.clipboard_sniff);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_config_defaults_clipboard_sniff_true_and_respects_false() {
        let legacy: AppConfig = serde_json::from_str(r#"{"theme":"light"}"#).unwrap();
        assert!(legacy.clipboard_sniff);
        assert_eq!(legacy.theme, "light");

        let disabled: AppConfig = serde_json::from_str(r#"{"clipboard_sniff":false}"#).unwrap();
        assert!(!disabled.clipboard_sniff);
    }
}
