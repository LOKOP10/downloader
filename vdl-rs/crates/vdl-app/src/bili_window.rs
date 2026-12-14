//! 登录窗口由用户在设置中打开。单条解析使用同一专属资料目录，只取当前视频的播放信息。
use crate::{AppState, UserEvent};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;
use tao::event_loop::{EventLoopProxy, EventLoopWindowTarget};
use tao::window::{Window, WindowBuilder};
use tokio::sync::oneshot;
use vdl_core::models::VideoInfo;
use vdl_parsers::bilibili::{
    from_official_page, official_origin, official_page, same_official_page,
};
use wry::{PageLoadEvent, WebContext, WebView, WebViewBuilder};

const LOGIN: &str = "https://passport.bilibili.com/login";
const PROFILE: &str = "bilibili-webview";
const MAX_PLAYBACK_BYTES: usize = 2 * 1024 * 1024;

// 每个作品只在加载完成后读取一次，不访问登录表单或浏览器凭据。
pub(super) const PAGE_VIDEO: &str = r#"(() => {
  if (location.origin !== "https://www.bilibili.com" || !location.pathname.startsWith("/video/")) return null;
  if (/验证码|安全验证|访问受限/.test(document.title)) return {blocked:true};
  const initial = window.__INITIAL_STATE__;
  const video = initial?.videoData;
  const raw = window.__playinfo__;
  const page = Number(new URL(location.href).searchParams.get("p") || 1);
  if (!Number.isSafeInteger(page) || page < 1) return null;
  const cid = initial?.cid ?? video?.pages?.[page - 1]?.cid ?? video?.cid;
  const base = {address: location.origin + location.pathname + "?p=" + page,
                bvid: video?.bvid ?? initial?.bvid, cid: String(cid ?? "")};
  if (raw?.code === -101) return {...base,loginRequired:true};
  if (raw?.code === -352 || raw?.code === -412) return {blocked:true};
  const p = raw?.data ?? raw?.result;
  if (!p || (raw.code !== undefined && raw.code !== 0)) return base;
  if (p.cid != null && String(p.cid) !== base.cid) return base;
  const stream = item => ({id:item.id, baseUrl:item.baseUrl ?? item.base_url,
    backupUrl:item.backupUrl ?? item.backup_url, url:item.url, width:item.width, height:item.height,
    bandwidth:item.bandwidth, size:item.size, codecs:item.codecs, codecid:item.codecid,
    frameRate:item.frameRate ?? item.frame_rate});
  const list = rows => Array.isArray(rows) ? rows.slice(0,128).filter(item => item && typeof item === "object").map(stream) : [];
  const formats = (Array.isArray(p.support_formats) ? p.support_formats : []).slice(0,64)
    .map(f => ({ quality:f.quality, description:f.description, display_desc:f.display_desc,
      new_description:f.new_description, superscript:f.superscript }));
  return {...base,play:{quality:p.quality,video_codecid:p.video_codecid,
    is_preview:p.is_preview, drm_tech_type:p.drm_tech_type, is_drm:p.is_drm,
    support_formats:formats,accept_quality:Array.isArray(p.accept_quality) ? p.accept_quality.slice(0,64) : [],
    accept_description:Array.isArray(p.accept_description) ? p.accept_description.slice(0,64) : [],
    dash:p.dash ? {video:list(p.dash.video), audio:list(p.dash.audio)} : null, durl:list(p.durl)}};
})()"#;

type Reply = Result<Value, String>;

pub(super) struct Lookup {
    pub id: u64,
    video: String,
    reply: oneshot::Sender<Reply>,
}

fn tier(info: &VideoInfo, key: &str) -> u32 {
    info.extra
        .get(key)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn needs_page(info: &VideoInfo) -> bool {
    if info.source != "bilibili" || info.extra.contains_key("bili_page") {
        return false;
    }
    let actual = tier(info, "bili_quality");
    let available = tier(info, "bili_advertised");
    actual < available || (available == 0 && actual <= 32)
}

fn select_result(mut native: VideoInfo, result: Reply) -> VideoInfo {
    let result = result.and_then(|page| from_official_page(&native.aweme_id, &native, &page));
    match result {
        Ok(site) => {
            let top = tier(&site, "bili_quality");
            let old_top = tier(&native, "bili_quality");
            if top > old_top
                || (top == old_top
                    && top > 32
                    && site.quality_options.len() >= native.quality_options.len())
            {
                vdl_core::applog::info(
                    "parse",
                    format!(
                        "B 站单次解析采用官网画质，{} 条视频流，最高档 {top}",
                        site.quality_options.len()
                    ),
                );
                return site;
            }
        }
        Err(reason) => {
            let message = match vdl_parsers::parse_block_reason(&reason) {
                Some(vdl_parsers::ParseBlockReason::LoginRequired) => {
                    "官网未登录，请在「账号与设置」登录 B 站"
                }
                Some(vdl_parsers::ParseBlockReason::VerificationRequired) => {
                    "B 站要求验证，请在「账号与设置」打开官网"
                }
                Some(_) => "官网访问受限，保留已取得的档位",
                None => "未取得官网画质，保留已取得的档位",
            };
            native
                .extra
                .insert("bili_login_label".into(), message.into());
            vdl_core::applog::info("parse", message);
        }
    }
    native
}

pub(super) async fn best_available(state: &AppState, info: VideoInfo) -> VideoInfo {
    if !needs_page(&info) || !state.rt_paths.profile_root_dir.join(PROFILE).is_dir() {
        return info;
    }
    let Some(events) = state.bili_events.get() else {
        return info;
    };
    let _guard = state.bili_page_lock.lock().await;
    if state.is_closing() {
        return info;
    }
    let id = state
        .bili_sequence
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (reply, response) = oneshot::channel();
    let request = Lookup {
        id,
        video: info.aweme_id.clone(),
        reply,
    };
    if events.send_event(UserEvent::BiliLookup(request)).is_err() {
        return info;
    }
    let result = match tokio::time::timeout(Duration::from_secs(12), response).await {
        Ok(Ok(response)) => response,
        _ => {
            let _ = events.send_event(UserEvent::BiliResult(id, None));
            Err("官网页面加载超时".into())
        }
    };
    select_result(info, result)
}

struct SiteWindow {
    view: WebView,
    window: Window,
    _context: WebContext,
}

impl SiteWindow {
    fn create(
        target: &EventLoopWindowTarget<UserEvent>,
        root: &Path,
        lookup: Option<(u64, EventLoopProxy<UserEvent>)>,
    ) -> Result<Self, String> {
        let window = WindowBuilder::new()
            .with_title("B 站官网登录 · 完成后回到 VDL 解析视频")
            .with_window_icon(crate::load_window_icon())
            .with_inner_size(tao::dpi::LogicalSize::new(1050.0, 740.0))
            .with_visible(false)
            .build(target)
            .map_err(|_| "创建 B 站窗口失败")?;
        let mut context = WebContext::new(Some(root.join(PROFILE)));
        let mut builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_devtools(false)
            .with_autoplay(false)
            .with_navigation_handler(|uri| official_origin(&uri) || uri == "about:blank")
            .with_download_started_handler(|_, _| false)
            .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny);
        let background = lookup.is_some();
        if let Some((id, events)) = lookup {
            builder = builder.with_on_page_load_handler(move |event, address| {
                if matches!(event, PageLoadEvent::Finished) && address != "about:blank" {
                    let _ = events.send_event(UserEvent::BiliLoaded(id));
                }
            });
        } else {
            builder = builder.with_url(LOGIN);
        }
        let view = builder
            .build(&window)
            .map_err(|_| "无法打开系统 WebView2")?;
        if background {
            #[cfg(windows)]
            {
                use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_8;
                use windows::core::Interface;
                use wry::WebViewExtWindows;
                unsafe {
                    view.controller()
                        .CoreWebView2()
                        .and_then(|v| v.cast::<ICoreWebView2_8>())
                        .and_then(|v| v.SetIsMuted(true))
                }
                .map_err(|_| "系统 WebView2 无法静音")?;
            }
        } else {
            window.set_visible(true);
        }
        Ok(Self {
            view,
            window,
            _context: context,
        })
    }
}

struct Pending {
    request: Lookup,
    site: SiteWindow,
    reading: bool,
}

#[derive(Default)]
pub(super) struct OfficialWindow {
    login: Option<SiteWindow>,
    pending: Option<Pending>,
}

impl OfficialWindow {
    pub(super) fn close_if_matches(&mut self, id: tao::window::WindowId) {
        if self.login.as_ref().is_some_and(|s| s.window.id() == id) {
            self.login = None;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.site.window.id() == id)
        {
            self.pending = None;
        }
    }

    pub(super) fn login(
        &mut self,
        target: &EventLoopWindowTarget<UserEvent>,
        root: &Path,
    ) -> Result<(), String> {
        if let Some(site) = &self.login {
            site.window.set_minimized(false);
            site.window.set_visible(true);
            site.window.set_focus();
        } else {
            self.login = Some(SiteWindow::create(target, root, None)?);
        }
        Ok(())
    }

    pub(super) fn lookup(
        &mut self,
        request: Lookup,
        target: &EventLoopWindowTarget<UserEvent>,
        events: &EventLoopProxy<UserEvent>,
        root: &Path,
    ) {
        if request.reply.is_closed() {
            return;
        }
        let res = (|| -> Result<SiteWindow, String> {
            let url = official_page(&request.video)?;
            let site = SiteWindow::create(target, root, Some((request.id, events.clone())))?;
            site.view.load_url(&url).map_err(|_| "无法打开视频页")?;
            Ok(site)
        })();
        match res {
            Ok(site) => {
                self.pending = Some(Pending {
                    request,
                    site,
                    reading: false,
                })
            }
            Err(e) => {
                let _ = request.reply.send(Err(e));
            }
        }
    }

    pub(super) fn loaded(&mut self, id: u64, events: &EventLoopProxy<UserEvent>) {
        let Some(p) = self
            .pending
            .as_mut()
            .filter(|p| p.request.id == id && !p.reading)
        else {
            return;
        };
        p.reading = true;
        let address = p.site.view.url().unwrap_or_default();
        if !same_official_page(&p.request.video, &address) {
            let login = address.starts_with("https://passport.bilibili.com/");
            let reason = if login {
                "[login_required] B 站要求登录"
            } else {
                "官网页面未打开当前视频"
            };
            self.complete(id, Err(reason.into()));
            return;
        }
        let tx = events.clone();
        if p.site
            .view
            .evaluate_script_with_callback(PAGE_VIDEO, move |raw| {
                let value = if raw.len() <= MAX_PLAYBACK_BYTES {
                    serde_json::from_str(&raw).ok()
                } else {
                    None
                };
                let _ = tx.send_event(UserEvent::BiliResult(id, value));
            })
            .is_err()
        {
            self.complete(id, Err("无法读取官网返回的画质".into()));
        }
    }

    pub(super) fn finish(&mut self, id: u64, value: Option<Value>) {
        let Some(p) = self.pending.as_ref().filter(|p| p.request.id == id) else {
            return;
        };
        let result = if same_official_page(&p.request.video, &p.site.view.url().unwrap_or_default())
        {
            value.ok_or_else(|| "未能取得当前视频画质".into())
        } else {
            Err("视频页面发生变化".into())
        };
        self.complete(id, result);
    }

    fn complete(&mut self, id: u64, result: Reply) {
        if self.pending.as_ref().is_some_and(|p| p.request.id == id) {
            let p = self.pending.take().unwrap();
            drop(p.site);
            let _ = p.request.reply.send(result);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample(tier: &str, advertised: &str) -> VideoInfo {
        let mut info = VideoInfo {
            source: "bilibili".into(),
            aweme_id: "BV1y7411Q7Eq".into(),
            play_url: "https://sample.bilivideo.com/native".into(),
            ..Default::default()
        };
        info.extra.insert("bili_cid".into(), "77".into());
        info.extra.insert("bili_quality".into(), tier.to_owned());
        info.extra
            .insert("bili_advertised".into(), advertised.to_owned());
        info
    }

    #[test]
    fn skip_non_bili_and_complete_results() {
        let mut info = sample("32", "127");
        assert!(needs_page(&info));
        assert!(!needs_page(&sample("80", "80")));
        assert!(!needs_page(&sample("32", "32")));
        info.source = "douyin".into();
        assert!(!needs_page(&info));
    }

    #[test]
    fn exactly_one_result_keeps_the_best_available_video() {
        let id = "BV1y7411Q7Eq";
        let page = json!({"address":official_page(id).unwrap(),"cid":"77","bvid":id,
            "play":{"accept_quality":[127,80,32],"dash":{"video":[
                {"id":32,"baseUrl":"https://sample.bilivideo.com/low"},
                {"id":80,"width":1920,"height":886,"baseUrl":"https://sample.bilivideo.com/hd"}],
                "audio":[{"baseUrl":"https://sample.bilivideo.com/sound"}]}}});
        let best = select_result(sample("32", "127"), Ok(page.clone()));
        assert_eq!(best.quality_options[0].1, "https://sample.bilivideo.com/hd");
        assert_eq!(
            best.audio_map[&best.play_url],
            "https://sample.bilivideo.com/sound"
        );
        assert_eq!(tier(&best, "bili_quality"), 80);
        assert!(!needs_page(&best));
        let better = select_result(sample("120", "127"), Ok(page));
        assert_eq!(tier(&better, "bili_quality"), 120);
        for result in [
            Ok(json!({"blocked":true})),
            Ok(json!({})),
            Err("timeout".into()),
        ] {
            let fallback = select_result(sample("32", "127"), result);
            assert_eq!(fallback.play_url, "https://sample.bilivideo.com/native");
            assert!(!fallback.extra.contains_key("bili_page"));
            assert!(fallback.extra.contains_key("bili_login_label"));
        }
    }
}
