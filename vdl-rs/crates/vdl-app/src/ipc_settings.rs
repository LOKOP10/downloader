use super::AppState;
use serde_json::{json, Map, Value};
use vdl_core::applog;
use vdl_core::clipboard::read_clipboard_text;
use vdl_core::config::{resolve_theme_dark, system_prefers_dark, AppConfig};
use vdl_core::http_pool::read_profile_cookie_cache;
use vdl_core::proxy::ProxyMode;
use vdl_parsers::{extract_sniffable_link, kernel_update, SiteContext};

pub(super) struct SiteAccountSpec {
    pub key: &'static str,
    pub profile_dir: &'static str,
    pub domain: &'static str,
}

pub(super) const SITE_PLATFORMS: &[SiteAccountSpec] = &[
    SiteAccountSpec {
        key: "douyin",
        profile_dir: "edge_profile",
        domain: "douyin.com",
    },
    SiteAccountSpec {
        key: "x",
        profile_dir: "edge_profile_x",
        domain: "x.com",
    },
    SiteAccountSpec {
        key: "instagram",
        profile_dir: "edge_profile_ins",
        domain: "instagram.com",
    },
    SiteAccountSpec {
        key: "bilibili",
        profile_dir: "edge_profile_bili",
        domain: "bilibili.com",
    },
    SiteAccountSpec {
        key: "xiaohongshu",
        profile_dir: "edge_profile_xhs",
        domain: "xiaohongshu.com",
    },
    SiteAccountSpec {
        key: "jmcomic",
        profile_dir: "edge_profile_jm",
        domain: "18comic.vip",
    },
    SiteAccountSpec {
        key: "youtube",
        profile_dir: "edge_profile_yt",
        domain: "youtube.com",
    },
];

fn cookie_for_key<'a>(cfg: &'a AppConfig, key: &str) -> &'a str {
    match key {
        "douyin" => &cfg.cookie,
        "x" => &cfg.x_cookie,
        "instagram" => &cfg.ins_cookie,
        "bilibili" => &cfg.bili_cookie,
        "xiaohongshu" => &cfg.xhs_cookie,
        "jmcomic" => &cfg.jm_cookie,
        "youtube" => &cfg.yt_cookie,
        _ => "",
    }
}

pub(super) fn build_account_statuses(state: &AppState) -> Value {
    let cfg = state.config.snapshot();
    let pr = SiteContext::effective_profile_root(&cfg, &state.rt_paths);
    let mut accounts = Map::with_capacity(SITE_PLATFORMS.len());
    for spec in SITE_PLATFORMS {
        let profile_path = pr.join(spec.profile_dir);
        let cached_cookie = !read_profile_cookie_cache(&profile_path, spec.domain).is_empty();
        let has_prof = profile_path.join("Default").is_dir() || cached_cookie;
        let has_ck = !cookie_for_key(&cfg, spec.key).trim().is_empty() || cached_cookie;
        accounts.insert(
            spec.key.to_string(),
            json!({ "cookie": has_ck, "profile": has_prof }),
        );
    }
    Value::Object(accounts)
}

pub(super) async fn handle(state: &AppState, cmd: &str, params: Value) -> Result<Value, String> {
    match cmd {
        "settings.accounts" => Ok(json!({ "accounts": state.cached_account_statuses() })),

        "settings.update" => {
            let patch: AppConfig = serde_json::from_value(params["config"].clone())
                .map_err(|e| format!("配置无效: {e}"))?;
            let saved = state
                .config
                .update(|c| *c = patch)
                .map_err(|e| format!("保存失败: {e}"))?;
            state
                .proxy
                .configure(ProxyMode::parse(&saved.proxy_mode), &saved.proxy_value);
            state
                .downloader
                .update_settings(saved.segment_download, saved.segment_connections);
            state.downloader.set_max_concurrent(saved.max_concurrent);
            let (proxy_desc, _) = state.proxy.describe();
            applog::info(
                "settings",
                format!(
                    "保存配置: theme={}, proxy={}, segment={}, dl_dir={}",
                    saved.theme, saved.proxy_mode, saved.segment_download, saved.download_path
                ),
            );
            let sys_theme = if system_prefers_dark() {
                "dark"
            } else {
                "light"
            };
            let res_theme = if resolve_theme_dark(&saved.theme) {
                "dark"
            } else {
                "light"
            };
            Ok(json!({
                "config": saved,
                "proxy_desc": proxy_desc,
                "system_theme": sys_theme,
                "resolved_theme": res_theme,
                "accounts": state.refresh_account_statuses(),
            }))
        }

        "settings.probe_proxy" => {
            state.proxy.invalidate_cache();
            let (desc, active) = state.proxy.describe();
            applog::info(
                "proxy",
                format!(
                    "代理探活: {desc} (active={})",
                    active.as_deref().unwrap_or("")
                ),
            );
            Ok(json!({ "proxy_desc": desc, "active": active }))
        }

        "logs.since" => {
            let seq = params["seq"].as_u64().unwrap_or(0);
            let (cur, lines) = applog::logs_since(seq);
            Ok(json!({ "seq": cur, "lines": lines }))
        }

        "logs.clear" => {
            applog::clear_memory_logs();
            Ok(json!({ "ok": true }))
        }

        "clipboard.read_text" => {
            let text = tokio::task::spawn_blocking(read_clipboard_text)
                .await
                .map_err(|e| e.to_string())??
                .unwrap_or_default();
            let sniffed = extract_sniffable_link(&text);
            Ok(json!({
                "text": text,
                "sniffed": sniffed,
            }))
        }

        "clipboard.suppress" => {
            if let Some(t) = params["text"].as_str() {
                state.suppress_clipboard_text(t);
            }
            if let Some(k) = params["dedup_key"].as_str() {
                state.suppress_clipboard_text(k);
            }
            Ok(json!({ "ok": true }))
        }

        command if command.starts_with("core.") => kernel_update::run(&command[5..]).await,
        _ => Err(format!("未知 IPC 命令: {cmd}")),
    }
}
