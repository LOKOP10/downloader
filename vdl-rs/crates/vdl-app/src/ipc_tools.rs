use super::AppState;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use vdl_core::applog;
use vdl_core::library::scan_pages;
use vdl_core::media_tools::{
    export_raw_frames_range, export_video_frames, mp4_to_gif, mp4_to_gif_advanced, parse_time_sec,
    probe_video, webp, Mp4ToGifOptions, RawFramesOptions,
};

pub(super) async fn handle(
    state: Arc<AppState>,
    cmd: &str,
    params: Value,
) -> Result<Value, String> {
    match cmd {
        "tools.probe" => {
            let input = PathBuf::from(params["input"].as_str().unwrap_or(""));
            if !input.is_file() {
                return Err("输入文件不存在".into());
            }
            let inp_c = input.clone();
            let meta = tokio::task::spawn_blocking(move || probe_video(&inp_c))
                .await
                .map_err(|e| e.to_string())??;
            let preview_url = state.media_proxy.register_local_file(input);
            Ok(json!({ "meta": meta, "preview_url": preview_url }))
        }
        "tools.start" => {
            let tool = params["tool"].as_str().unwrap_or("").to_string();
            if !matches!(tool.as_str(), "webp_convert" | "mp4_to_gif" | "raw_frames") {
                return Err(format!("未知工具任务类型：{tool}"));
            }
            let job_id = format!("job_{}", state.next_tool_id.fetch_add(1, Ordering::Relaxed));
            let cancel = state.register_tool_cancel(&job_id);
            applog::info("tools", format!("启动工具任务 [{tool}] job_id={job_id}"));
            let st = state.clone();
            let jid = job_id.clone();
            tokio::spawn(async move {
                let res = run_async_tool_job(st.clone(), &jid, &tool, params, cancel).await;
                st.remove_tool_cancel(&jid);
                match res {
                    Ok(data) => {
                        applog::info("tools", format!("工具任务完成 [{tool}] job_id={jid}"));
                        st.push_event(
                            "tool_done",
                            json!({ "job_id": jid, "tool": tool, "ok": true, "data": data }),
                        );
                    }
                    Err(e) => {
                        applog::error("tools", format!("工具任务失败 [{tool}] job_id={jid}: {e}"));
                        st.push_event(
                            "tool_done",
                            json!({ "job_id": jid, "tool": tool, "ok": false, "error": e }),
                        );
                    }
                }
            });
            Ok(json!({ "job_id": job_id }))
        }
        "tools.cancel" => {
            let job_id = params["job_id"].as_str().unwrap_or("");
            let cancelled = state.cancel_tool(job_id);
            applog::warn(
                "tools",
                format!("取消工具任务 job_id={job_id} (hit={cancelled})"),
            );
            Ok(json!({ "cancelled": cancelled }))
        }
        "tools.exec" => exec_tools_sync(&state, params).await,
        _ => Err(format!("未知 IPC 命令: {cmd}")),
    }
}

async fn exec_tools_sync(state: &Arc<AppState>, params: Value) -> Result<Value, String> {
    let mode = params["mode"].as_str().unwrap_or("");
    let input = PathBuf::from(params["input"].as_str().unwrap_or(""));
    if !input.is_file() {
        return Err("输入文件不存在".into());
    }
    let format = params["format"].as_str().unwrap_or("mp4");
    match mode {
        "convert" if format.eq_ignore_ascii_case("mp4") => {
            if !input
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("webp"))
            {
                return Err("原生 MP4 转换仅支持 WebP 输入".into());
            }
            let opts = webp::WebpOptions {
                background: params["background"]
                    .as_str()
                    .unwrap_or("#ffffff")
                    .to_string(),
                crf: params["crf"].as_u64().unwrap_or(18),
                overwrite: params["overwrite"].as_bool().unwrap_or(false),
            };
            let out = input.with_extension("mp4");
            let id = format!("job_{}", state.next_tool_id.fetch_add(1, Ordering::Relaxed));
            let cancel = state.register_tool_cancel(&id);
            let sources = [input.to_string_lossy().into_owned()];
            let result = run_single_webp(state, &id, &sources, out, &opts, &cancel, None).await;
            state.remove_tool_cancel(&id);
            result
        }
        "convert" if !format.eq_ignore_ascii_case("gif") => {
            Err(format!("原生工具不支持转换为 {format}"))
        }
        "convert" | "gif" => {
            let start = params["start_sec"].as_f64().unwrap_or(0.0);
            let dur = params["duration_sec"].as_f64().unwrap_or(0.0);
            let fps = params["fps"].as_u64().unwrap_or(15) as u32;
            let width = params["width"].as_u64().unwrap_or(540) as u32;
            let out = input.with_extension("gif");
            let out_ret = out.to_string_lossy().into_owned();
            let out_c = out.clone();
            tokio::task::spawn_blocking(move || mp4_to_gif(&input, &out_c, start, dur, fps, width))
                .await
                .map_err(|e| e.to_string())??;
            let preview = state.media_proxy.register_local_file(out);
            Ok(json!({ "output": out_ret, "preview_url": preview }))
        }
        "frames" => {
            let interval = params["interval_sec"].as_f64().unwrap_or(1.0);
            let ext = params["ext"].as_str().unwrap_or("png").to_string();
            let stem = input
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("frames");
            let out_dir = input
                .parent()
                .unwrap_or(Path::new("."))
                .join(format!("{stem}_frames"));
            let dir_ret = out_dir.to_string_lossy().into_owned();
            let out_dir_c = out_dir.clone();
            let count = tokio::task::spawn_blocking(move || {
                export_video_frames(&input, &out_dir_c, interval, &ext)
            })
            .await
            .map_err(|e| e.to_string())??;
            let mut frames = scan_pages(&out_dir).unwrap_or_default();
            frames.truncate(300);
            let frame_urls: Vec<String> = frames
                .into_iter()
                .map(|p| state.media_proxy.register_local_file(p))
                .collect();
            Ok(json!({ "output": dir_ret, "count": count, "frames": frame_urls }))
        }
        _ => Err(format!("未知工具模式: {mode}")),
    }
}

async fn run_async_tool_job(
    state: Arc<AppState>,
    job_id: &str,
    tool: &str,
    params: Value,
    cancel: Arc<AtomicBool>,
) -> Result<Value, String> {
    let default_out_dir = PathBuf::from(&state.config.snapshot().download_path);

    match tool {
        "webp_convert" => {
            run_webp_convert(&state, job_id, &default_out_dir, &params, &cancel).await
        }
        "mp4_to_gif" => run_mp4_to_gif(&state, job_id, &default_out_dir, &params, &cancel).await,
        "raw_frames" => run_raw_frames(&state, job_id, &params, &cancel).await,
        _ => Err(format!("未知工具任务类型: {tool}")),
    }
}

fn parse_string_sources(params: &Value, empty_err: &str) -> Result<Vec<String>, String> {
    let sources: Vec<String> = params["sources"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    if sources.is_empty() {
        return Err(empty_err.into());
    }
    Ok(sources)
}

fn resolve_tool_out_dir(params: &Value, first_source: &str, default_out_dir: &Path) -> PathBuf {
    let raw = params["out_dir"].as_str().unwrap_or("").trim();
    let dir = if raw.is_empty() {
        Path::new(first_source)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| default_out_dir.to_path_buf())
    } else {
        PathBuf::from(raw)
    };
    let _ = fs::create_dir_all(&dir);
    dir
}

async fn run_single_webp(
    state: &Arc<AppState>,
    job_id: &str,
    sources: &[String],
    dest: PathBuf,
    args: &webp::WebpOptions,
    cancel: &Arc<AtomicBool>,
    progress_prefix: Option<String>,
) -> Result<Value, String> {
    let dest_str = dest.to_string_lossy().into_owned();
    let st_p = state.clone();
    let jid_p = job_id.to_string();
    let report = move |done: u64, total: u64, msg: String| {
        let formatted = match &progress_prefix {
            Some(prefix) => format!("{prefix} {msg}"),
            None => msg,
        };
        st_p.push_event(
            "tool_progress",
            json!({ "job_id": jid_p, "done": done, "total": total, "message": formatted }),
        );
    };
    let paths: Vec<_> = sources.iter().map(PathBuf::from).collect();
    let (target, opts, flag) = (dest.clone(), args.clone(), cancel.clone());
    let data =
        tokio::task::spawn_blocking(move || webp::convert(&paths, &target, &opts, &flag, report))
            .await
            .map_err(|e| e.to_string())??;
    let preview = state.media_proxy.register_local_file(dest);
    Ok(json!({
        "output": dest_str,
        "preview_url": preview,
        "frames": data.frames,
        "duration_ms": data.duration_ms,
        "width": data.width,
        "height": data.height,
    }))
}

async fn run_webp_convert(
    state: &Arc<AppState>,
    job_id: &str,
    default_out_dir: &Path,
    params: &Value,
    cancel: &Arc<AtomicBool>,
) -> Result<Value, String> {
    let sources = parse_string_sources(params, "请先添加至少一个 WebP 文件")?;
    let out_dir = resolve_tool_out_dir(params, &sources[0], default_out_dir);
    let merge = params["merge"].as_bool().unwrap_or(false);
    let crf = params["crf"].as_u64().unwrap_or(18).clamp(0, 51);
    let background = params["background"].as_str().unwrap_or("#ffffff");
    let overwrite = params["overwrite"].as_bool().unwrap_or(false);
    let merged_name_raw = params["merged_name"].as_str().unwrap_or("merged").trim();
    let merged_name = if merged_name_raw.is_empty() {
        "merged.mp4".to_string()
    } else if merged_name_raw.to_ascii_lowercase().ends_with(".mp4") {
        merged_name_raw.to_string()
    } else {
        format!("{merged_name_raw}.mp4")
    };
    if merge && merged_name.contains(['/', '\\', ':']) {
        return Err("合并文件名不能包含目录或驱动器".into());
    }
    let job_args = webp::WebpOptions {
        background: background.to_owned(),
        crf,
        overwrite,
    };

    let mut results = Vec::new();
    let mut errors = Vec::new();
    if merge {
        let dest = out_dir.join(&merged_name);
        let mut item =
            run_single_webp(state, job_id, &sources, dest, &job_args, cancel, None).await?;
        item["input"] = json!(format!("{} 个文件合并", sources.len()));
        results.push(item);
    } else {
        let total_files = sources.len();
        for (i, src) in sources.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err("转换已取消".into());
            }
            let sp = Path::new(src);
            let stem = sp.file_stem().and_then(|s| s.to_str()).unwrap_or("output");
            let dest = out_dir.join(format!("{stem}.mp4"));
            let prefix = Some(format!("[{}/{total_files}]", i + 1));
            match run_single_webp(
                state,
                job_id,
                std::slice::from_ref(src),
                dest,
                &job_args,
                cancel,
                prefix,
            )
            .await
            {
                Ok(mut item) => {
                    item["input"] = json!(src);
                    results.push(item);
                }
                Err(e) => {
                    if e.contains("取消") {
                        return Err(e);
                    }
                    errors.push(format!(
                        "{}: {e}",
                        sp.file_name().and_then(|s| s.to_str()).unwrap_or(src)
                    ));
                }
            }
        }
    }
    Ok(json!({
        "results": results,
        "errors": errors,
        "succeeded": results.len(),
        "failed": errors.len(),
        "out_dir": out_dir.to_string_lossy(),
    }))
}

async fn run_mp4_to_gif(
    state: &Arc<AppState>,
    job_id: &str,
    default_out_dir: &Path,
    params: &Value,
    cancel: &Arc<AtomicBool>,
) -> Result<Value, String> {
    let sources = parse_string_sources(params, "请先添加至少一个 MP4 文件")?;
    let out_dir = resolve_tool_out_dir(params, &sources[0], default_out_dir);
    let fps = params["fps"].as_u64().unwrap_or(15) as u32;
    let width = params["width"]
        .as_u64()
        .filter(|&w| w > 0)
        .map(|w| w as u32);
    let start_text = params["start_text"].as_str().unwrap_or("").trim();
    let start_sec = if start_text.is_empty() {
        0.0
    } else {
        parse_time_sec(start_text)?
    };
    let dur_text = params["duration_text"].as_str().unwrap_or("").trim();
    let duration_sec = (!dur_text.is_empty())
        .then(|| parse_time_sec(dur_text))
        .transpose()?;
    let opts = Mp4ToGifOptions {
        start_sec,
        duration_sec,
        fps,
        width,
        colors: params["colors"].as_u64().unwrap_or(256) as u32,
        dither: params["dither"].as_str().unwrap_or("bayer").to_string(),
        loop_count: if params["infinite_loop"].as_bool().unwrap_or(true) {
            0
        } else {
            -1
        },
        overwrite: params["overwrite"].as_bool().unwrap_or(false),
    };

    let total_files = sources.len();
    let mut results = Vec::new();
    let mut errors = Vec::new();
    for (i, src) in sources.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("转换已取消".into());
        }
        let src_path = PathBuf::from(&src);
        let stem = src_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("clip");
        let dest = out_dir.join(format!("{stem}.gif"));
        let opts_c = opts.clone();
        let cancel_c = cancel.clone();
        let st_p = state.clone();
        let jid_p = job_id.to_string();
        let src_c = src_path.clone();

        let res = tokio::task::spawn_blocking(move || {
            mp4_to_gif_advanced(&src_c, &dest, &opts_c, Some(&cancel_c), |done, tot, msg| {
                st_p.push_event(
                    "tool_progress",
                    json!({
                        "job_id": jid_p,
                        "done": done,
                        "total": tot,
                        "message": format!("[{}/{total_files}] {msg}", i + 1),
                    }),
                );
            })
        })
        .await
        .map_err(|e| e.to_string())?;

        match res {
            Ok(gr) => {
                let preview = state
                    .media_proxy
                    .register_local_file(PathBuf::from(&gr.output));
                results.push(json!({
                    "input": src,
                    "output": gr.output,
                    "preview_url": preview,
                    "frames": gr.frames,
                    "duration_ms": gr.duration_ms,
                    "width": gr.width,
                    "height": gr.height,
                    "size_bytes": gr.size_bytes,
                }));
            }
            Err(e) => {
                if e.contains("取消") {
                    return Err(e);
                }
                errors.push(format!(
                    "{}: {e}",
                    src_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&src)
                ));
            }
        }
    }
    Ok(json!({
        "results": results,
        "errors": errors,
        "succeeded": results.len(),
        "failed": errors.len(),
        "out_dir": out_dir.to_string_lossy(),
    }))
}

async fn run_raw_frames(
    state: &Arc<AppState>,
    job_id: &str,
    params: &Value,
    cancel: &Arc<AtomicBool>,
) -> Result<Value, String> {
    let input = PathBuf::from(params["input"].as_str().unwrap_or(""));
    if !input.is_file() {
        return Err("请先选择输入视频文件".into());
    }
    let out_dir_raw = params["out_dir"].as_str().unwrap_or("").trim();
    let out_dir = if out_dir_raw.is_empty() {
        let stem = input
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("frames");
        input
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{stem}_frames"))
    } else {
        PathBuf::from(out_dir_raw)
    };
    let opts = RawFramesOptions {
        start_sec: params["start_sec"].as_f64().unwrap_or(0.0),
        end_sec: params["end_sec"].as_f64().unwrap_or(0.0),
        format: params["format"].as_str().unwrap_or("png").to_string(),
        compression_level: params["compression_level"].as_u64().unwrap_or(1) as u8,
    };
    let st_p = state.clone();
    let jid_p = job_id.to_string();
    let cancel_c = cancel.clone();
    let res = tokio::task::spawn_blocking(move || {
        export_raw_frames_range(
            &input,
            &out_dir,
            &opts,
            Some(&cancel_c),
            |done, tot, msg| {
                st_p.push_event(
                    "tool_progress",
                    json!({ "job_id": jid_p, "done": done, "total": tot, "message": msg }),
                );
            },
        )
    })
    .await
    .map_err(|e| e.to_string())??;

    let frame_urls: Vec<String> = res
        .files
        .iter()
        .map(|p| state.media_proxy.register_local_file(PathBuf::from(p)))
        .collect();
    Ok(json!({
        "out_dir": res.out_dir,
        "frames": res.frames,
        "expected": res.expected,
        "fps": res.fps,
        "elapsed_secs": res.elapsed_secs,
        "frame_urls": frame_urls,
    }))
}
