#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! vdl-app: 超轻量 Win32 + WebView2 原生桌面端入口（零 Python/PySide6 运行时）。

mod ipc;

use ipc::{dispatch_ipc, AppState, IpcRequest};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Icon, WindowBuilder};
use wry::http::{header::CONTENT_TYPE, Request, Response};
use wry::WebViewBuilder;

use vdl_core::applog;
use vdl_core::config::{resolve_theme_dark, ConfigStore};
use vdl_core::downloader::DownloadManager;
use vdl_core::http_pool::HttpPool;
use vdl_core::media_proxy::MediaProxyServer;
use vdl_core::paths::discover_runtime_paths;
use vdl_core::proxy::{ProxyManager, ProxyMode};
use vdl_parsers::extract_sniffable_link;

const HTML_INDEX: &str = include_str!("../ui/index.html");
const CSS_STYLES: &str = include_str!("../ui/styles.css");
const JS_APP: &str = include_str!("../ui/app.js");
const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/app.png");
const APP_ICON_SVG: &str = include_str!("../../../assets/app.svg");
const APP_ICON_RGBA_64: &[u8] = include_bytes!("../../../assets/app_64.rgba");

fn load_window_icon() -> Option<Icon> {
    Icon::from_rgba(APP_ICON_RGBA_64.to_vec(), 64, 64).ok()
}

/// 读取编译器经 Win32 `RCDATA`（ID = `101`）内嵌进 `vdl-app.exe` 的 FFmpeg 归档切片。
#[cfg(windows)]
fn embedded_ffmpeg_zip_bytes() -> Option<&'static [u8]> {
    use windows_sys::Win32::System::LibraryLoader::{
        FindResourceW, GetModuleHandleW, LoadResource, LockResource, SizeofResource,
    };

    const RT_RCDATA_ID: *const u16 = 10usize as *const u16;
    const EMBEDDED_FFMPEG_RES_ID: *const u16 = 101usize as *const u16;

    unsafe {
        let hmod = GetModuleHandleW(std::ptr::null());
        if hmod.is_null() {
            return None;
        }
        let hrsrc = FindResourceW(hmod, EMBEDDED_FFMPEG_RES_ID, RT_RCDATA_ID);
        if hrsrc.is_null() {
            return None;
        }
        let len = SizeofResource(hmod, hrsrc);
        if len == 0 {
            return None;
        }
        let hres = LoadResource(hmod, hrsrc);
        if hres.is_null() {
            return None;
        }
        let ptr = LockResource(hres);
        if ptr.is_null() {
            return None;
        }
        Some(std::slice::from_raw_parts(ptr as *const u8, len as usize))
    }
}

#[cfg(not(windows))]
fn embedded_ffmpeg_zip_bytes() -> Option<&'static [u8]> {
    None
}

fn spawn_clipboard_watcher(state: Arc<AppState>, rt_handle: &tokio::runtime::Handle) {
    rt_handle.spawn(async move {
        let mut last_seq = vdl_core::clipboard::clipboard_sequence_number();
        let mut busy_retries = 0u8;
        let mut last_pushed_key = String::new();
        let mut last_pushed_at = Instant::now() - Duration::from_secs(10);
        let mut ticker = tokio::time::interval(Duration::from_millis(350));

        loop {
            ticker.tick().await;
            let seq = vdl_core::clipboard::clipboard_sequence_number();
            if seq == last_seq {
                continue;
            }
            if !state.config.snapshot().clipboard_sniff {
                last_seq = seq;
                busy_retries = 0;
                continue;
            }
            match tokio::task::spawn_blocking(vdl_core::clipboard::read_clipboard_text).await {
                Ok(Ok(Some(text))) => {
                    last_seq = seq;
                    busy_retries = 0;
                    if let Some(link) = extract_sniffable_link(&text) {
                        if state.consume_clipboard_suppressed(&text, &link.dedup_key) {
                            continue;
                        }
                        if link.dedup_key == last_pushed_key
                            && last_pushed_at.elapsed() < Duration::from_secs(3)
                        {
                            continue;
                        }
                        last_pushed_key = link.dedup_key.clone();
                        last_pushed_at = Instant::now();
                        applog::info(
                            "clipboard",
                            format!("嗅探到 {} 链接: {}", link.label, link.target),
                        );
                        if let Ok(payload) = serde_json::to_value(&link) {
                            state.push_event("clipboard_link", payload);
                        }
                    }
                }
                Ok(Ok(None)) => {
                    last_seq = seq;
                    busy_retries = 0;
                }
                Ok(Err(_)) | Err(_) => {
                    busy_retries = busy_retries.saturating_add(1);
                    if busy_retries >= 3 {
                        last_seq = seq;
                        busy_retries = 0;
                    }
                }
            }
        }
    });
}

enum UserEvent {
    EvalScript(String),
    DragWindow,
    MinimizeWindow,
    MaximizeToggle,
    CloseWindow,
    SetThemeStyle { dark: bool, mica: bool },
    SetFullscreen(bool),
}

/// 查询 Windows 系统当前偏好或复用 config 模块解析函数。
fn resolve_win_dark(theme: &str) -> bool {
    resolve_theme_dark(theme)
}

#[cfg(windows)]
fn apply_win11_dark_style(window: &tao::window::Window, dark: bool, mica: bool) {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWCP_DONOTROUND, DWMWCP_ROUND, DWMWA_BORDER_COLOR,
        DWMWA_COLOR_DEFAULT, DWMWA_COLOR_NONE, DWMWA_USE_IMMERSIVE_DARK_MODE,
        DWMWA_WINDOW_CORNER_PREFERENCE,
    };
    const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
    const DWMSBT_NONE: i32 = 1;
    const DWMSBT_MAINWINDOW: i32 = 2;

    let hwnd = window.hwnd() as _;
    let dark_val: i32 = if dark { 1 } else { 0 };
    let is_fs = window.fullscreen().is_some();
    let corner_pref: i32 = if is_fs { DWMWCP_DONOTROUND } else { DWMWCP_ROUND };
    let border_color: u32 = if is_fs { DWMWA_COLOR_NONE } else { DWMWA_COLOR_DEFAULT };
    let backdrop: i32 = if is_fs || !mica {
        DWMSBT_NONE
    } else {
        DWMSBT_MAINWINDOW
    };
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &dark_val as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &corner_pref as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            &border_color as *const _ as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &backdrop as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

/// 切换操作系统真全屏，并在全屏态关闭 Windows 11 DWM 圆角与 1px 系统描边及同步贴齐显示器物理矩形。
fn apply_window_fullscreen(window: &tao::window::Window, fullscreen: bool, dark: bool, mica: bool) {
    #[cfg(windows)]
    {
        use tao::platform::windows::WindowExtWindows;
        use windows_sys::Win32::Graphics::Dwm::{
            DwmSetWindowAttribute, DWMWCP_DONOTROUND, DWMWCP_ROUND, DWMWA_BORDER_COLOR,
            DWMWA_COLOR_DEFAULT, DWMWA_COLOR_NONE, DWMWA_WINDOW_CORNER_PREFERENCE,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowLongW, SetWindowLongW, SetWindowPos, GWL_EXSTYLE, HWND_TOP,
            SWP_FRAMECHANGED, SWP_NOOWNERZORDER, SWP_SHOWWINDOW, WS_EX_WINDOWEDGE,
        };

        let hwnd = window.hwnd() as _;
        if fullscreen {
            unsafe {
                let corner = DWMWCP_DONOTROUND;
                let border = DWMWA_COLOR_NONE;
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                    &corner as *const _ as *const _,
                    std::mem::size_of::<i32>() as u32,
                );
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_BORDER_COLOR as u32,
                    &border as *const _ as *const _,
                    std::mem::size_of::<u32>() as u32,
                );
            }
            window.set_fullscreen(Some(tao::window::Fullscreen::Borderless(None)));
            if let Some(mon) = window.current_monitor() {
                let pos = mon.position();
                let sz = mon.size();
                let show_flag = if window.is_visible() { SWP_SHOWWINDOW } else { 0 };
                unsafe {
                    let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                    SetWindowLongW(hwnd, GWL_EXSTYLE, (ex & !WS_EX_WINDOWEDGE) as i32);
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_TOP,
                        pos.x,
                        pos.y,
                        sz.width as i32,
                        sz.height as i32,
                        SWP_FRAMECHANGED | SWP_NOOWNERZORDER | show_flag,
                    );
                }
            }
        } else {
            window.set_fullscreen(None);
            unsafe {
                let corner = DWMWCP_ROUND;
                let border = DWMWA_COLOR_DEFAULT;
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                    &corner as *const _ as *const _,
                    std::mem::size_of::<i32>() as u32,
                );
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_BORDER_COLOR as u32,
                    &border as *const _ as *const _,
                    std::mem::size_of::<u32>() as u32,
                );
            }
            apply_win11_dark_style(window, dark, mica);
        }
        return;
    }
    #[cfg(not(windows))]
    {
        let _ = (dark, mica);
        window.set_fullscreen(if fullscreen {
            Some(tao::window::Fullscreen::Borderless(None))
        } else {
            None
        });
    }
}

fn serve_embedded_asset(request: Request<Vec<u8>>) -> Response<std::borrow::Cow<'static, [u8]>> {
    let path = request.uri().path().trim_start_matches('/');
    let (mime, body): (&str, &'static [u8]) = match path {
        "index.html" | "" => ("text/html; charset=utf-8", HTML_INDEX.as_bytes()),
        "styles.css" => ("text/css; charset=utf-8", CSS_STYLES.as_bytes()),
        "app.js" => ("application/javascript; charset=utf-8", JS_APP.as_bytes()),
        "app-icon.png" => ("image/png", APP_ICON_PNG),
        "favicon.svg" => ("image/svg+xml; charset=utf-8", APP_ICON_SVG.as_bytes()),
        _ => ("text/plain; charset=utf-8", b"Not Found"),
    };
    let status = if mime.starts_with("text/plain") { 404 } else { 200 };
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, mime)
        .body(std::borrow::Cow::Borrowed(body))
        .unwrap()
}

fn main() -> wry::Result<()> {
    let t0 = Instant::now();
    let smoke_test = std::env::args().any(|a| a == "--smoke-test");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime init");

    let rt_paths = discover_runtime_paths();
    applog::init_logging(&rt_paths.app_base_dir);
    let cfg_store = ConfigStore::load_with_seed(
        &rt_paths.config_path,
        rt_paths.seed_config_path.as_deref(),
    );
    let snap = cfg_store.snapshot();
    let proxy = ProxyManager::new(ProxyMode::parse(&snap.proxy_mode), &snap.proxy_value);
    let pool = HttpPool::new(proxy.clone());
    let downloader = DownloadManager::new(
        pool.clone(),
        rt_paths.app_base_dir.clone(),
        snap.max_concurrent,
        snap.segment_download,
        snap.segment_connections,
    );
    let media_proxy = rt
        .block_on(MediaProxyServer::start(pool.isolated_fork()))
        .expect("media proxy bind");

    let boot_ms = t0.elapsed().as_secs_f64() * 1000.0;
    applog::info(
        "main",
        format!(
            "启动 v{} | 目录={} | 代理={} | 初始化={:.2}ms",
            env!("CARGO_PKG_VERSION"),
            rt_paths.app_base_dir.display(),
            proxy.describe().0,
            boot_ms
        ),
    );

    let (event_tx, mut event_rx) = tokio::sync::broadcast::channel::<serde_json::Value>(256);

    if smoke_test {
        if let Some(zip_bytes) = embedded_ffmpeg_zip_bytes() {
            if let Err(e) = vdl_core::media_tools::ensure_ffmpeg_from_zip_bytes(
                &rt_paths.tools_dir,
                zip_bytes,
            ) {
                applog::warn("ffmpeg", format!("启动自动释出内置 FFmpeg 失败: {e}"));
            }
        }
        let state = Arc::new(AppState {
            config: cfg_store,
            rt_paths,
            proxy,
            pool,
            downloader,
            media_proxy,
            boot_ms,
            event_tx,
            tool_cancels: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            suppressed_clipboard: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let init_res = rt.block_on(dispatch_ipc(
            state,
            IpcRequest {
                id: 1,
                cmd: "app.init".into(),
                params: serde_json::Value::Null,
            },
        ));
        println!("{}", serde_json::to_string_pretty(&init_res).unwrap());
        return Ok(());
    }

    let state = Arc::new(AppState {
        config: cfg_store,
        rt_paths,
        proxy,
        pool,
        downloader: downloader.clone(),
        media_proxy,
        boot_ms,
        event_tx,
        tool_cancels: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        suppressed_clipboard: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    spawn_clipboard_watcher(state.clone(), rt.handle());
    let warmup_dir = state.rt_paths.app_base_dir.clone();
    let warmup_pmode = snap.proxy_mode.clone();
    let warmup_pval = snap.proxy_value.clone();
    rt.spawn(async move {
        let _ = vdl_parsers::sidecar::warmup_worker(&warmup_dir, &warmup_pmode, &warmup_pval).await;
    });

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy_loop = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title("视频下载器 v2.1.1")
        .with_window_icon(load_window_icon())
        .with_inner_size(LogicalSize::new(1180.0, 780.0))
        .with_min_inner_size(LogicalSize::new(880.0, 580.0))
        .with_decorations(false)
        .build(&event_loop)
        .expect("create window");

    let initial_dark = resolve_win_dark(&snap.theme);
    #[cfg(windows)]
    apply_win11_dark_style(&window, initial_dark, snap.mica_effect);

    // 订阅任务状态变更并主动推送至前端（含下载完成自动入库视频库 + 复制到剪贴板）
    let mut rx = downloader.subscribe();
    let proxy_push = proxy_loop.clone();
    let state_on_task = state.clone();
    rt.spawn(async move {
        let mut recorded_done = std::collections::HashSet::<String>::new();
        loop {
            let task = match rx.recv().await {
                Ok(t) => t,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            if matches!(task.status, vdl_core::models::TaskStatus::Completed)
                && recorded_done.insert(task.task_id.clone())
            {
                state_on_task.on_task_completed(&task);
            }
            let payload = json!({ "type": "task_update", "task": task });
            let script = format!("window.__vdlDispatch && window.__vdlDispatch({payload});");
            let _ = proxy_push.send_event(UserEvent::EvalScript(script));
        }
    });

    // 订阅自定义后台事件推送（如工具异步进度/完成、禁漫实时进度等）
    let proxy_ev_push = proxy_loop.clone();
    rt.spawn(async move {
        while let Ok(payload) = event_rx.recv().await {
            let script = format!("window.__vdlDispatch && window.__vdlDispatch({payload});");
            let _ = proxy_ev_push.send_event(UserEvent::EvalScript(script));
        }
    });

    // 首次启动时在后台线程自动释出内嵌 FFmpeg/FFprobe（已有文件不覆盖），不阻塞主窗显现
    if let Some(zip_bytes) = embedded_ffmpeg_zip_bytes() {
        let tools_dir = state.rt_paths.tools_dir.clone();
        let base_dir = state.rt_paths.app_base_dir.clone();
        let state_ff = state.clone();
        rt.handle().spawn_blocking(move || {
            match vdl_core::media_tools::ensure_ffmpeg_from_zip_bytes(&tools_dir, zip_bytes) {
                Ok(Some(installed_ff)) => {
                    let ff = vdl_core::media_tools::find_ffmpeg(&base_dir).unwrap_or(installed_ff);
                    state_ff.push_event(
                        "ffmpeg_ready",
                        json!({ "ffmpeg_path": ff.to_string_lossy() }),
                    );
                }
                Ok(None) => {}
                Err(e) => {
                    applog::warn("ffmpeg", format!("启动自动释出内置 FFmpeg 失败: {e}"));
                }
            }
        });
    }

    let rt_handle = rt.handle().clone();
    let ipc_proxy = proxy_loop.clone();
    let dl_proxy = proxy_loop.clone();
    let drop_proxy = proxy_loop.clone();
    let ipc_state = state.clone();

    let webview = WebViewBuilder::new()
        .with_background_color((8, 9, 11, 255))
        .with_custom_protocol("app".into(), move |_, req| serve_embedded_asset(req))
        .with_url("app://localhost/index.html")
        .with_download_started_handler(move |uri, _path| {
            let uri_json = serde_json::to_string(&uri).unwrap_or_else(|_| "\"\"".into());
            let script = format!(
                "window.__vdlOnPlayerDownload && window.__vdlOnPlayerDownload({uri_json});"
            );
            let _ = dl_proxy.send_event(UserEvent::EvalScript(script));
            false
        })
        .with_drag_drop_handler(move |ev| {
            match ev {
                wry::DragDropEvent::Enter { .. } => {
                    let _ = drop_proxy.send_event(UserEvent::EvalScript(
                        "window.__vdlDragState && window.__vdlDragState(true);".into(),
                    ));
                }
                wry::DragDropEvent::Leave => {
                    let _ = drop_proxy.send_event(UserEvent::EvalScript(
                        "window.__vdlDragState && window.__vdlDragState(false);".into(),
                    ));
                }
                wry::DragDropEvent::Drop { paths, .. } => {
                    let list: Vec<String> = paths
                        .into_iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect();
                    let list_json = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
                    let script = format!(
                        "window.__vdlDragState && window.__vdlDragState(false); window.__vdlOnFileDrop && window.__vdlOnFileDrop({list_json});"
                    );
                    let _ = drop_proxy.send_event(UserEvent::EvalScript(script));
                }
                _ => {}
            }
            true
        })
        .with_ipc_handler(move |req| {
            let Ok(parsed) = serde_json::from_str::<IpcRequest>(req.body()) else {
                return;
            };
            match parsed.cmd.as_str() {
                "win.drag" => {
                    let _ = ipc_proxy.send_event(UserEvent::DragWindow);
                    return;
                }
                "win.minimize" => {
                    let _ = ipc_proxy.send_event(UserEvent::MinimizeWindow);
                    return;
                }
                "win.maximize" => {
                    let _ = ipc_proxy.send_event(UserEvent::MaximizeToggle);
                    return;
                }
                "win.close" => {
                    let _ = ipc_proxy.send_event(UserEvent::CloseWindow);
                    return;
                }
                "win.fullscreen" => {
                    let fs = parsed.params["fullscreen"].as_bool().unwrap_or(false);
                    let _ = ipc_proxy.send_event(UserEvent::SetFullscreen(fs));
                    return;
                }
                _ => {}
            }
            let is_settings = parsed.cmd == "settings.update";
            let st = ipc_state.clone();
            let ev_tx = ipc_proxy.clone();
            rt_handle.spawn(async move {
                let resp = dispatch_ipc(st.clone(), parsed).await;
                if is_settings && resp.ok {
                    let s = st.config.snapshot();
                    let _ = ev_tx.send_event(UserEvent::SetThemeStyle {
                        dark: resolve_win_dark(&s.theme),
                        mica: s.mica_effect,
                    });
                }
                let msg = json!({
                    "type": "ipc_reply",
                    "id": resp.id,
                    "ok": resp.ok,
                    "data": resp.data,
                    "error": resp.error
                });
                let script = format!("window.__vdlDispatch && window.__vdlDispatch({msg});");
                let _ = ev_tx.send_event(UserEvent::EvalScript(script));
            });
        })
        .build(&window)?;

    fn initiate_clean_exit(window: &tao::window::Window, control_flow: &mut ControlFlow) {
        static EXIT_GUARD: std::sync::Once = std::sync::Once::new();
        window.set_visible(false);
        EXIT_GUARD.call_once(|| {
            vdl_parsers::sidecar::shutdown_worker_best_effort();
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(1200));
                std::process::exit(0);
            });
        });
        *control_flow = ControlFlow::Exit;
    }

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => initiate_clean_exit(&window, control_flow),
            Event::LoopDestroyed => {
                vdl_parsers::sidecar::shutdown_worker_best_effort();
            }
            Event::UserEvent(ue) => match ue {
                UserEvent::EvalScript(js) => {
                    let _ = webview.evaluate_script(&js);
                }
                UserEvent::DragWindow => {
                    let _ = window.drag_window();
                }
                UserEvent::MinimizeWindow => {
                    window.set_minimized(true);
                }
                UserEvent::MaximizeToggle => {
                    window.set_maximized(!window.is_maximized());
                }
                UserEvent::CloseWindow => initiate_clean_exit(&window, control_flow),
                UserEvent::SetThemeStyle { dark: _dark, mica: _mica } => {
                    #[cfg(windows)]
                    apply_win11_dark_style(&window, _dark, _mica);
                }
                UserEvent::SetFullscreen(fs) => {
                    let s = state.config.snapshot();
                    apply_window_fullscreen(&window, fs, resolve_win_dark(&s.theme), s.mica_effect);
                }
            },
            _ => {}
        }
    });
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use tao::platform::windows::{EventLoopBuilderExtWindows, WindowExtWindows};
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Dwm::{
        DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWCP_DONOTROUND, DWMWCP_ROUND,
        DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_WINDOW_CORNER_PREFERENCE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetWindowLongW, GetWindowRect, GWL_EXSTYLE, GWL_STYLE, WS_BORDER,
        WS_EX_WINDOWEDGE, WS_THICKFRAME,
    };

    #[test]
    fn win32_fullscreen_clears_dwm_border_and_matches_monitor_bounds() {
        let mut builder = EventLoopBuilder::<UserEvent>::with_user_event();
        builder.with_any_thread(true);
        let event_loop = builder.build();
        let window = WindowBuilder::new()
            .with_visible(false)
            .with_decorations(false)
            .with_inner_size(LogicalSize::new(800.0, 600.0))
            .build(&event_loop)
            .unwrap();
        apply_win11_dark_style(&window, true, false);
        apply_window_fullscreen(&window, true, true, false);

        let hwnd = window.hwnd() as _;
        let mon = window.current_monitor().unwrap();
        let mpos = mon.position();
        let msz = mon.size();

        let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let mut cr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let mut corner: i32 = -1;
        let ex_after: u32;
        let style_after: u32;
        let hr_border_none: i32;
        unsafe {
            assert_ne!(GetWindowRect(hwnd, &mut wr), 0);
            assert_ne!(GetClientRect(hwnd, &mut cr), 0);
            assert_eq!(
                DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                    &mut corner as *mut _ as *mut _,
                    std::mem::size_of::<i32>() as u32,
                ),
                0
            );
            // DWMWA_BORDER_COLOR 在 Win11 上仅支持 DwmSetWindowAttribute 写入（返回 S_OK == 0）
            let none_val = DWMWA_COLOR_NONE;
            hr_border_none = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR as u32,
                &none_val as *const _ as *const _,
                std::mem::size_of::<u32>() as u32,
            );
            ex_after = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            style_after = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        }
        assert_eq!(hr_border_none, 0);
        assert_eq!(wr.left, mpos.x);
        assert_eq!(wr.top, mpos.y);
        assert_eq!(wr.right - wr.left, msz.width as i32);
        assert_eq!(wr.bottom - wr.top, msz.height as i32);
        // 客户区必须与外框完全等宽等高（0px 非客户区边框）
        assert_eq!(cr.right - cr.left, wr.right - wr.left);
        assert_eq!(cr.bottom - cr.top, wr.bottom - wr.top);
        assert_eq!(ex_after & WS_EX_WINDOWEDGE, 0);
        assert_eq!(style_after & (WS_BORDER | WS_THICKFRAME), 0);
        assert_eq!(corner, DWMWCP_DONOTROUND);

        // 退出全屏后恢复圆角
        apply_window_fullscreen(&window, false, true, false);
        let mut corner_restored: i32 = -1;
        unsafe {
            assert_eq!(
                DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                    &mut corner_restored as *mut _ as *mut _,
                    std::mem::size_of::<i32>() as u32,
                ),
                0
            );
        }
        assert_eq!(corner_restored, DWMWCP_ROUND);
    }

    #[test]
    fn embedded_window_icon_rgba_loads_cleanly() {
        assert_eq!(APP_ICON_RGBA_64.len(), 64 * 64 * 4);
        assert!(load_window_icon().is_some());
    }

    #[cfg(vdl_embedded_ffmpeg)]
    #[test]
    fn embedded_ffmpeg_rcdata_resource_is_valid_zip() {
        let bytes = embedded_ffmpeg_zip_bytes().expect("启用 vdl_embedded_ffmpeg 时应可读取 RCDATA 101");
        assert!(bytes.len() > 10_000_000, "内置 FFmpeg 压缩包体积过小: {}", bytes.len());
        assert_eq!(&bytes[..4], b"PK\x03\x04", "内嵌 RCDATA 应以 ZIP PK 魔数开头");
    }
}
