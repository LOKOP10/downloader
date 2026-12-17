use super::AppState;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vdl_core::applog;
use vdl_core::domain::platform_of;
use vdl_core::models::{parse_preview_meta, select_preview_option, DownloadedIndex, VideoInfo};
use vdl_parsers::douyin::{fetch_public_posts, resolve_douyin_user_with_posts, UserPostsPage};
use vdl_parsers::{is_retired_input, parse_share_for_download, parse_share_for_preview, ShareError};

pub(super) async fn handle(state: &Arc<AppState>, cmd: &str, params: Value) -> Result<Value, String> {
    match cmd {
        "preview.select" => preview_select(state, params),
        "batch.resolve_user" => batch_resolve_user(state, params).await,
        "batch.fetch_posts" => batch_fetch_posts(state, params).await,
        _ => Err(format!("未知 IPC 命令: {cmd}")),
    }
}

pub(super) fn effective_cookie_for_info(state: &AppState, info: &VideoInfo) -> String {
    if info.extra.contains_key("bili_page") {
        return String::new();
    }
    let ctx = state.site_ctx();
    platform_of(&info.play_url, &info.source)
        .map(|p| ctx.effective_cookie_for(p))
        .unwrap_or_default()
}

pub(super) async fn parse_share_cmd(state: &AppState, params: Value) -> Result<Value, ShareError> {
    let text = params["text"].as_str().unwrap_or("");
    let permit = state.parse_slots.acquire().await.map_err(|e| e.to_string())?;
    let ctx = state.site_ctx();
    let t0 = Instant::now();
    let preview = params["prepare_preview"].as_bool() != Some(false);
    let result = if preview {
        parse_share_for_preview(&state.pool, text, &ctx).await
    } else {
        parse_share_for_download(&state.pool, text, &ctx).await.map_err(ShareError::from)
    };
    drop(permit);
    let info = match result {
        Ok(v) => v,
        Err(e) => {
            applog::error("parse", format!("解析失败: {}", e.message));
            return Err(e);
        }
    };
    // 单次首页请求只向前端交付一次结果，避免先展示低档、再覆盖用户选择。
    let info = if preview && info.source == "bilibili" {
        crate::bili_window::best_available(state, info).await
    } else { info };
    let elapsed_ms = t0.elapsed().as_millis() as u64;
    if info.source == "douyin" {
        if let Some(notice) = info.extra.get("quality_notice") {
            applog::info("parse", notice.clone());
        }
    } else if info.source == "bilibili" {
        let status = if info.extra.contains_key("bili_page") { "official" } else {
            info.extra.get("bili_login").map(String::as_str).unwrap_or("unknown")
        };
        let actual = info.extra.get("bili_quality").map(String::as_str).unwrap_or("?");
        let advertised = info.extra.get("bili_advertised").map(String::as_str).unwrap_or("?");
        applog::info("parse", format!("B 站登录状态 {status}，实际最高档 {actual}，声明最高档 {advertised}"));
    }
    applog::info(
        "parse",
        format!(
            "解析成功 [{}] ({} ms): {} (选项 {} 项)",
            info.source,
            elapsed_ms,
            info.safe_title(48),
            info.quality_options.len()
        ),
    );

    if !preview {
        return Ok(json!({ "info": info, "elapsed_ms": elapsed_ms }));
    }
    Ok(preview_payload(state, &info, elapsed_ms))
}

pub(crate) fn preview_payload(state: &AppState, info: &VideoInfo, elapsed_ms: u64) -> Value {
    let cookie = effective_cookie_for_info(state, info);
    let (preview_urls, recommended_preview) = build_preview_options_json(state, info, &cookie, 0, true);
    let cover_proxy = if !info.cover_url.is_empty() {
        state
            .media_proxy
            .register(vec![info.cover_url.clone()], &cookie, "image/jpeg")
    } else {
        String::new()
    };
    let image_proxies: Vec<String> = info
        .image_urls
        .iter()
        .map(|iu| {
            state
                .media_proxy
                .register(vec![iu.clone()], &cookie, "image/jpeg")
        })
        .collect();
    let (proxy_desc, _) = state.proxy.describe();

    json!({
        "info": info,
        "elapsed_ms": elapsed_ms,
        "proxy_desc": proxy_desc,
        "preview_options": preview_urls,
        "recommended_preview": recommended_preview,
        "cover_proxy": cover_proxy,
        "image_proxies": image_proxies,
    })
}

// 先校验来自界面的来源和媒体地址，避免旧任务通过备用流或图集重新入队。
pub(super) fn media_info_from_ipc(params: &Value) -> Result<VideoInfo, String> {
    let info: VideoInfo =
        serde_json::from_value(params["info"].clone()).map_err(|e| format!("参数 info 无效: {e}"))?;
    let retired = [&info.source, &info.play_url, &info.raw_play_url, &info.cover_url]
        .into_iter()
        .chain(&info.play_url_candidates)
        .chain(info.quality_options.iter().map(|(_, url)| url))
        .chain(info.audio_map.values())
        .chain(info.audio_upgrade_map.values())
        .chain(info.url_backups.values().flatten())
        .chain(info.audio_backups.values().flatten())
        .chain(&info.image_urls)
        .chain(info.image_live_url_groups.iter().flatten())
        .any(|value| is_retired_input(value));
    if retired {
        return Err("该来源已停止支持，请重新解析其他链接".into());
    }
    Ok(info)
}

fn preview_select(state: &AppState, params: Value) -> Result<Value, String> {
    let info = media_info_from_ipc(&params)?;
    let idx = params["quality_index"].as_u64().unwrap_or(0) as usize;
    let cookie = effective_cookie_for_info(state, &info);
    let (_, rec) = build_preview_options_json(state, &info, &cookie, idx, false);
    Ok(rec)
}

async fn batch_resolve_user(state: &Arc<AppState>, params: Value) -> Result<Value, String> {
    let text = params["text"].as_str().unwrap_or("");
    match resolve_douyin_user_with_posts(&state.pool, text, "").await {
        Ok((resolved, page)) => {
            let first_page = match page {
                Some(data) => Some(batch_page(state, data, 0).await?),
                None => None,
            };
            applog::info("batch", "作者主页解析完成");
            Ok(json!({
                "first_page": first_page,
                "sec_uid": resolved.sec_uid,
                "resolved_url": resolved.resolved_url,
            }))
        }
        Err(e) => {
            applog::error("batch", format!("解析作者主页失败: {e}"));
            Err(e)
        }
    }
}

async fn batch_fetch_posts(state: &Arc<AppState>, params: Value) -> Result<Value, String> {
    let sec_uid = params["sec_uid"].as_str().unwrap_or("");
    let max_cursor = params["max_cursor"].as_i64().unwrap_or(0);
    let data = match fetch_public_posts(&state.pool, sec_uid, max_cursor).await {
        Ok(page) => page,
        Err(e) => {
            applog::error("batch", format!("抓取主页作品失败: {e}"));
            return Err(e);
        }
    };
    batch_page(state, data, max_cursor).await
}

async fn batch_page(state: &Arc<AppState>, data: UserPostsPage, max_cursor: i64) -> Result<Value, String> {
    let UserPostsPage {
        items,
        next_cursor,
        has_more,
        nickname,
        limited,
    } = data;
    let dl_path = PathBuf::from(state.config.snapshot().download_path);
    let state_bg = state.clone();
    let items_out = tokio::task::spawn_blocking(move || {
        let mut slot = state_bg.downloaded_index.lock().unwrap();
        if max_cursor == 0
            || slot.as_ref().is_none_or(|(path, scanned_at, _)| {
                *path != dl_path || scanned_at.elapsed() >= Duration::from_secs(30)
            })
        {
            let index = DownloadedIndex::from_download_dir(&dl_path, "douyin");
            *slot = Some((dl_path, Instant::now(), index));
        }
        let (_, _, index) = slot.as_ref().unwrap();
        items
            .into_iter()
            .map(|info| {
                let done = index.contains(&info);
                json!({ "info": info, "downloaded": done })
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| e.to_string())?;
    applog::info(
        "batch",
        format!(
            "抓取主页作品列表: {} 条 (cursor={max_cursor}, has_more={})",
            items_out.len(),
            has_more
        ),
    );
    Ok(json!({
        "items": items_out,
        "next_cursor": next_cursor,
        "has_more": has_more,
        "nickname": nickname,
        "limited": limited,
    }))
}

fn build_preview_options_json(
    state: &AppState,
    info: &VideoInfo,
    cookie: &str,
    selected_idx: usize,
    include_all: bool,
) -> (Vec<Value>, Value) {
    let (rec_label, rec_url, downgraded_from) = select_preview_option(info, selected_idx);
    let rec_idx = info
        .quality_options
        .iter()
        .position(|(_, u)| u == &rec_url)
        .unwrap_or(selected_idx);
    let mut list = Vec::new();
    let mut selected = None;
    for (i, (lbl, u)) in info.quality_options.iter().enumerate() {
        if !include_all && i != rec_idx {
            continue;
        }
        let mut cands = vec![u.clone()];
        cands.extend(info.backups_of(u));
        let proxied = state.media_proxy.register(cands, cookie, "video/mp4");
        let audio_proxy = if let Some(au) = info.audio_map.get(u) {
            let mut a_cands = vec![au.clone()];
            a_cands.extend(info.audio_backups_of(au));
            for bu in info.backups_of(au) {
                if !a_cands.contains(&bu) {
                    a_cands.push(bu);
                }
            }
            state.media_proxy.register(a_cands, cookie, "audio/mp4")
        } else {
            String::new()
        };
        let (height, fps, is_av1) = parse_preview_meta(lbl);
        let option = json!({
            "label": lbl,
            "url": u,
            "preview_url": proxied,
            "audio_preview_url": audio_proxy,
            "height": height,
            "fps": fps,
            "is_av1": is_av1,
        });
        if i == rec_idx {
            selected = Some(option.clone());
        }
        if include_all {
            list.push(option);
        }
    }
    let rec_entry = selected.unwrap_or_else(|| {
        let proxied = if !rec_url.is_empty() && rec_url.starts_with("http") {
            state
                .media_proxy
                .register(vec![rec_url.clone()], cookie, "video/mp4")
        } else {
            String::new()
        };
        json!({
            "label": rec_label,
            "url": rec_url,
            "preview_url": proxied,
            "audio_preview_url": "",
        })
    });
    let recommended = json!({
        "index": rec_idx,
        "label": rec_label,
        "preview_url": rec_entry["preview_url"],
        "audio_preview_url": rec_entry["audio_preview_url"],
        "downgraded_from": downgraded_from.unwrap_or_default(),
    });
    (list, recommended)
}
