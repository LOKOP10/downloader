//! 用独立 WebView2 目录打开实际资源；不访问用户的剪贴板、配置和站点。
use super::*;
use std::{fs, path::Path, sync::mpsc};
use tao::platform::windows::EventLoopBuilderExtWindows;
use webview2_com::{
    CapturePreviewCompletedHandler,
    Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
};
use windows::{
    core::HSTRING,
    Win32::{
        System::Com::{STGM_CREATE, STGM_SHARE_EXCLUSIVE, STGM_WRITE},
        UI::Shell::SHCreateStreamOnFileEx,
    },
};
use wry::WebViewExtWindows;

// 尺寸单位与主窗口一致。VDL_UI_STRICT=1 汇总并断言越界，VDL_UI_EXTENDED=1 追加交互截图。
fn test_viewport() -> LogicalSize<f64> {
    fn dimension(name: &str, default: u32, minimum: u32) -> f64 {
        let Some(raw) = std::env::var_os(name) else {
            return f64::from(default);
        };
        let value = raw.to_string_lossy();
        let pixels = value
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&n| n >= minimum)
            .unwrap_or_else(|| {
                panic!("{name} 应为至少 {minimum} 个逻辑像素的整数，收到 {value:?}")
            });
        f64::from(pixels)
    }
    LogicalSize::new(
        dimension("VDL_UI_TEST_WIDTH", 1180, 880),
        dimension("VDL_UI_TEST_HEIGHT", 780, 580),
    )
}

fn capture(view: &wry::WebView, path: &Path) {
    let native = unsafe { view.controller().CoreWebView2() }.unwrap();
    let mode = STGM_CREATE | STGM_SHARE_EXCLUSIVE | STGM_WRITE;
    let stream =
        unsafe { SHCreateStreamOnFileEx(&HSTRING::from(path), mode.0, 0, true, None) }.unwrap();
    CapturePreviewCompletedHandler::wait_for_async_operation(
        Box::new(move |done| unsafe {
            native
                .CapturePreview(
                    COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                    &stream,
                    &done,
                )
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(|result| result),
    )
    .unwrap();
}

const INSPECT_PAGE: &str = r#"
window.addEventListener("error", e => window.ipc.postMessage(JSON.stringify({id:0,cmd:"test.error",params:e.message})));
window.addEventListener("unhandledrejection", e => window.ipc.postMessage(JSON.stringify({id:0,cmd:"test.error",params:String(e.reason)})));
window.addEventListener("load", () => {
  const pages = ["home","batch","tasks","videos","manga","tools","settings"];
  const ask = (cmd,params) => window.ipc.postMessage(JSON.stringify({id:0,cmd,params}));
  const el = id => document.getElementById(id);
  const check = (value,label) => { if (!value) throw new Error(label); };
  const wait = ms => new Promise(resolve => setTimeout(resolve,ms));
  const until = async (condition, label = "画质交互超时") => {
    for (let i = 0; i < 100 && !condition(); i++) await wait(30);
    check(condition(), label);
  };
  const stage = document.querySelector(".content-stage");
  const snapshot = (cmd, value) => {
    const page = document.querySelector(".page.active");
    check(stage?.clientWidth && page?.clientWidth, "未找到可见的主内容区或当前页");
    const theme = document.body.classList.contains("theme-light") ? "浅色" : "深色";
    const sizes = [`${theme} ${page.id} 视口 ${innerWidth}×${innerHeight} DPR ${devicePixelRatio}`,
      `内容区 ${stage.clientWidth}×${stage.clientHeight} 纵向位置 ${Math.round(stage.scrollTop)}`,
      "可见宽/滚动宽"];
    const errors = [];
    const rail = el("navRail");
    if (rail.scrollHeight > rail.clientHeight + 1) errors.push("侧栏出现纵向滚动");
    if (page.id === "page-home" && el("homeStandby").offsetHeight && stage.scrollHeight > stage.clientHeight + 1) {
      errors.push(`待机界面溢出 ${stage.scrollHeight-stage.clientHeight}px`);
    }
    // 只量主布局和预览外框。表格、缩略图等内部滚动不应撑宽外层，允许 1px 取整差。
    const frames = "html, body, .app-shell, .workspace, .content-stage, .page.active, #resultPanel, .stage-bay, #previewVolumeControls";
    for (const box of document.querySelectorAll(frames)) {
      if (!box.clientWidth || !box.clientHeight) continue;
      const name = box.id || (box === document.body ? "body" : box.classList[0]) || box.localName;
      const {clientWidth, scrollWidth} = box;
      const {left, right} = box.getBoundingClientRect();
      sizes.push(`${name} ${clientWidth}/${scrollWidth}`);
      if (scrollWidth > clientWidth + 1) errors.push(`${name} 横向溢出 ${scrollWidth - clientWidth}px`);
      if (left < -1 || right > innerWidth + 1) errors.push(`${name} 横向边界 ${left}…${right} 超出视口`);
    }
    const menu = page.querySelector(".dropdown-menu.open");
    if (menu) {
      const rect = menu.getBoundingClientRect();
      const area = stage.getBoundingClientRect();
      const left = area.left + stage.clientLeft, top = area.top + stage.clientTop;
      const right = left + stage.clientWidth, bottom = top + stage.clientHeight;
      sizes.push(`${menu.id} [${rect.left},${rect.top},${rect.right},${rect.bottom}]`);
      if (rect.left < Math.max(left, 0) - 1 || rect.right > Math.min(right, innerWidth) + 1 ||
          rect.top < Math.max(top, 0) - 1 || rect.bottom > Math.min(bottom, innerHeight) + 1) {
        errors.push(`${menu.id} 菜单超出可见内容区 [${left},${top},${right},${bottom}]`);
      }
    }
    ask(cmd, {value, layout:sizes.join(" "), errors:errors.join("，")});
  };
  const extraShot = async name => {
    await wait(160);
    window.extraCaptured = false;
    snapshot("test.extra", name);
    await until(() => window.extraCaptured, "等待扩展截图超时 " + name);
  };
  const qualityCases = async () => {
    document.querySelector('.nav-item[data-page="home"]').click();
    const sel = el("qualitySelect");
    const load = async (key,count) => {
      el("btnClearInput").click();
      el("shareInput").value = key;
      el("btnParse").click();
      await until(() => el("parseStatus").textContent.includes("解析成功") && sel.options.length === count);
      check(sel.selectedIndex === 0, "未默认选中首档");
    };
    // 等待后端收到第一条请求后再重复操作。由夹具决定回包时机，避免靠延时碰运气。
    const input = el("shareInput"), status = el("parseStatus");
    const enter = options => input.dispatchEvent(new KeyboardEvent("keydown", {key:"Enter", ...options}));
    const press = () => el("btnParse").click();
    const held = async () => {
      window.heldRequest = false;
      input.value = "sample-delayed";
      press();
      await until(() => window.heldRequest, "没有收到延迟样本");
    };
    const release = async (success = false) => {
      window.releasedCount = null;
      ask("test.release", {success});
      await until(() => window.releasedCount !== null, "未释放本地样本");
      return window.releasedCount;
    };
    const labels = Array.from(document.querySelectorAll(".source-list li span"), item => item.textContent);
    check(labels.join("|") === "抖音|Bilibili|X|Instagram|小红书|YouTube|Pornhub|Hanime1", "首页站点列表异常");
    check(document.querySelector(".source-count").textContent === "08", "首页站点计数不符");
    const badges = [...document.querySelectorAll(".source-list i")];
    check(badges.length === 2 && badges.every(badge => getComputedStyle(badge).fontStyle === "normal" &&
      getComputedStyle(badge).backgroundColor !== "rgba(0, 0, 0, 0)"), "站点图标样式丢失");
    input.value = "1443509";
    input.dispatchEvent(new Event("input"));
    check(!status.querySelector("button") && el("btnParse").textContent.trim() === "解析信号", "数字输入不应出现其他操作");
    window.requestedWork = null;
    window.__vdlDispatch({type:"clipboard_link", platform:"youtube", target:"https://youtu.be/Abc_def-123"});
    check(el("btnClipSniffParse").textContent === "立即解析" && !window.requestedWork, "剪贴板提示应等待用户确认");
    el("btnClipSniffClose").click();
    input.value = "sample-delayed";
    enter({repeat:true});
    enter({isComposing:true});
    await wait(0);
    check(await release() === 0, "输入法确认或长按回车时误发解析");
    await held();
    press();
    await wait(0);
    enter({});
    await wait(0);
    const count = await release();
    await until(() => status.dataset.mode === "error", "延迟错误没有回显");
    await held();
    input.value = "sample-edited";
    input.dispatchEvent(new Event("input"));
    await release();
    const stale = status.dataset.mode !== "idle" || !!status.querySelector("button");
    check(count === 1 && !stale, `单次输入提交 ${count} 次，编辑后显示过期结果 ${stale}`);
    await held();
    el("btnClearInput").click();
    await release();
    check(status.dataset.mode === "idle" && !input.value, "清除后回写过期内容");
    await held();
    check(await release() === 1, "完成后无法重新解析");
    await until(() => status.dataset.mode === "error", "重新提交没有回显");
    el("btnClearInput").click();
    // 切换输入后，旧请求成功也不能覆盖新作品。
    await held();
    input.value = "sample-other";
    input.dispatchEvent(new Event("input"));
    await release(true);
    check(status.dataset.mode === "idle" && !el("resultPanel").offsetHeight, "编辑后仍显示上一个成功结果");
    await held();
    input.value = "xiaohongshu";
    input.dispatchEvent(new Event("input"));
    enter({});
    await until(() => status.dataset.mode === "ready" && sel.options.length === 3, "换作品后无法立即提交");
    const currentStatus = status.textContent;
    await release();
    check(status.dataset.mode === "ready" && status.textContent === currentStatus &&
      !status.querySelector("button") && el("resultPanel").offsetHeight, "旧错误覆盖了新作品");
    await held();
    check(!el("resultPanel").offsetHeight, "新解析开始后仍显示上一个下载入口");
    await release();
    await load("youtube-split", 3);
    const splitVideo = el("previewStage").querySelector("video");
    const splitAudio = el("previewAudio");
    await until(() => splitVideo?.readyState >= 1 && splitAudio.readyState >= 1, "模拟分轨未加载");
    check(sel.title.includes("2160p") && el("previewHintBar").textContent.includes("720p"), "4K 下载与 720p 预览选档混淆");
    await Promise.race([splitVideo.play(), wait(4000).then(() => { throw new Error("本地视频未开始播放"); })]);
    await until(() => splitVideo.currentTime > 0.1 && splitAudio.currentTime > 0.1, "分轨预览没有推进");
    const before = [splitVideo.currentTime, splitAudio.currentTime];
    await wait(250);
    check(!splitVideo.paused && !splitAudio.paused && splitVideo.currentTime > before[0] && splitAudio.currentTime > before[1], "模拟分轨中途停播");
    check(Math.abs(splitVideo.currentTime - splitAudio.currentTime) < 0.5, "模拟分轨位置不一致");
    splitVideo.pause();
    await until(() => splitAudio.paused, "暂停视频后仍有伴音");
    for (const [share, canonical] of [
      ["https://youtu.be/Abc_def-123?t=25", "https://www.youtube.com/watch?v=Abc_def-123"],
      ["https://www.youtube.com/watch?v=Abc_def-123&list=RD", "https://www.youtube.com/watch?v=Abc_def-123"],
    ]) {
      el("shareInput").value = share;
      el("btnParse").click();
      await until(() => el("parseStatus").querySelector("button"), "未出现官网查看入口");
      const action = el("parseStatus").querySelector("button");
      check(action.offsetWidth > 0 && !el("parseStatus").textContent.includes("[access_denied]"), "受限提示显示异常");
      check(el("shareInput").closest(".command-bar").querySelectorAll("button").length === 3, "受限时输入区按钮数异常");
      check(!el("resultPanel").offsetHeight && !splitAudio.hasAttribute("src"), "受限时仍能下载上一条作品或伴音未释放");
      check(status.textContent.includes("安全验证"), "受限原因丢失");
      window.requestedWork = null;
      action.click();
      await until(() => window.requestedWork === canonical, "官网查看地址或触发方式不符");
      check(window.workCommand === "system.open_work", "官网查看命令错误");
      el("shareInput").value = "";
      el("shareInput").dispatchEvent(new Event("input"));
      check(!el("parseStatus").querySelector("button"), "编辑后没有清除旧作品入口");
    }
    await load("single",1);
    check(el("parseStatus").textContent.includes("一个"), "缺少单流说明");
    check(!sel.value.includes("最高画质") && !sel.options[0].textContent.includes("最高画质"), "单条流误标最高");
    await until(() => sel.title.includes("160×90"));
    await load("bili-audio", 3);
    const video = el("previewStage").querySelector("video");
    const audio = el("previewAudio");
    await until(() => video.readyState >= 1 && audio.readyState >= 1);
    check(audio.duration > 0 && video.currentSrc !== audio.currentSrc, "未挂接独立伴音");
    const slider = el("previewVolume");
    const mute = el("btnPreviewMute");
    check(slider?.offsetWidth > 0 && mute?.offsetWidth > 0, "分轨预览没有可用的音量控件");
    const setLevel = n => {
      slider.value = String(n);
      slider.dispatchEvent(new Event("input", {bubbles:true}));
    };
    setLevel(27);
    check(Math.abs(audio.volume - 0.27) < 0.001 && !audio.muted, "滑块没有控制实际伴音");
    mute.click();
    check(audio.muted && video.muted && mute.getAttribute("aria-pressed") === "true", "静音没有同步");
    mute.click();
    check(!audio.muted && Math.abs(audio.volume - 0.27) < 0.001, "解除静音未还原音量");
    setLevel(0);
    check(audio.volume === 0 && mute.getAttribute("aria-pressed") === "true", "零音量状态不一致");
    mute.click();
    check(!audio.muted && Math.abs(audio.volume - 0.27) < 0.001, "零音量解除静音未恢复上次音量");
    setLevel(38);
    await wait(120);
    snapshot("test.volume");
    await until(() => window.volumeCaptured);
    const firstSrc = video.src;
    mute.click();
    sel.value = "1"; sel.dispatchEvent(new Event("change"));
    await until(() => video.src !== firstSrc && audio.readyState >= 1);
    check(audio.muted && Math.abs(audio.volume - 0.38) < 0.001, "切档丢失静音或音量");
    setLevel(61);
    check(!audio.muted && Math.abs(audio.volume - 0.61) < 0.001, "拖动音量后仍静音");
    const key = (target, name) => target.dispatchEvent(new KeyboardEvent("keydown", { key: name, bubbles: true, cancelable: true }));
    key(video, "m");
    check(audio.muted, "M 未静音");
    key(video, "M");
    key(video, "ArrowDown");
    check(!audio.muted && Math.round(audio.volume * 100) === 56, "方向键未降低音量");
    key(el("shareInput"), "ArrowUp");
    check(Math.round(audio.volume * 100) === 56, "编辑分享文本时误调音量");
    slider.dispatchEvent(new WheelEvent("wheel", {deltaY: -100, bubbles:true, cancelable:true}));
    check(Math.round(audio.volume * 100) === 61, "滚轮未调节伴音");
    video.volume = 0.45;
    await until(() => slider.value === "45" && audio.volume === 0.45);
    const audioSrc = audio.src;
    document.querySelector('.nav-item[data-page="tasks"]').click();
    check(video.paused && audio.paused, "离开首页仍在播放");
    document.querySelector('.nav-item[data-page="home"]').click();
    check(audio.src === audioSrc && audio.hasAttribute("src"), "切页丢失伴音");
    sel.value = "2"; sel.dispatchEvent(new Event("change"));
    await until(() => !audio.hasAttribute("src"));
    check(!slider.offsetWidth && !mute.offsetWidth, "普通视频重复显示音量栏");
    await load("bili-audio", 3);
    await until(() => audio.readyState >= 1 && slider.offsetWidth > 0);
    check(audio.volume === 0.45 && slider.value === "45", "下一条分轨视频重置了音量");
    video.volume = 0.9;
    await wait(50);
    check(audio.volume === 0.45, "旧视频事件覆盖了新视频的音量");
    mute.click();
    await load("bili-audio", 3);
    await until(() => audio.readyState >= 1);
    check(audio.muted && audio.volume === 0.45, "重新解析丢失静音状态");
    mute.click();
    check(!audio.muted && audio.volume === 0.45, "重新解析后无法解除静音");
    el("btnClearInput").click();
    check(audio.paused && !audio.hasAttribute("src"), "清空时没有释放伴音");
    check(!slider.offsetWidth && !mute.offsetWidth, "清空后仍显示音量控件");
    await load("douyin",3);
    check(sel.title.includes("1080×1920") && sel.title.includes("60fps"), "抖音默认档错误");
    sel.value = "1"; sel.dispatchEvent(new Event("change"));
    await until(() => el("qualityFpsBadge").textContent === "30fps");
    el("btnDownloadNow").click();
    for (const site of ["x", "instagram", "xiaohongshu", "youtube", "pornhub", "hanime1"]) {
      await load(site, 3);
      sel.value = "2"; sel.dispatchEvent(new Event("change"));
      check(sel.title.includes("480P"), "选档不对应 " + site);
      if (site === "x") check(sel.title.includes("视频 2"), "第二段视频不可用");
      el("btnDownloadNow").click();
    }
    await load("bili-guest", 2);
    check(el("parseStatus").textContent.includes("未登录") && sel.title.includes("480P"), "未登录和 480P 提示不一致");
    check(el("biliAccount").textContent.includes("站点返回未登录"), "设置误报登录成功");
    const buttons = [...el("shareInput").closest(".command-bar").querySelectorAll("button")];
    check(buttons.map(b => b.id).join(",") === "btnPasteParse,btnClearInput,btnParse", "首页输入区应只保留三个按钮");
    check(!el("toast").textContent.includes("Cannot read"), "入队时切换作品导致空对象");
    await wait(250);
    snapshot("test.guest");
    await until(() => window.guestCaptured, "等待未登录预览截图超时");
    await load("bili-site", 2);
    check(sel.title.includes("1080P") && el("parseStatus").textContent.includes("官网"), "单次解析未选官网高清档");
    check(!el("parseStatus").textContent.includes("480P"), "升级后仍有旧提示");
    check(sel.options.length === 2 && sel.selectedIndex === 0, "官网最高可用档未选中");
    await wait(250);
    snapshot("test.webquality");
    await until(() => window.gotWebScreenshot);
    el("btnDownloadNow").click();
    el("btnClearInput").click();
    check(!el("parseStatus").textContent.includes("官网"), "状态未清除");
    await load("bilibili",3);
    check(sel.title.includes("4K") && sel.title.includes("约 "), "B站高档或估算大小未显示");
    check(el("parseStatus").textContent.includes("8K"), "声明但无地址的更高档提示未显示");
    check(el("previewHintBar").textContent.includes("720P"), "预览流标识错误");
    check(sel.value === "0", "预览降级改变了下载选项");
    el("btnDownloadNow").click();
    await wait(160);
    snapshot("test.quality", Array.from(sel.options, option => option.textContent));
  };
  window.testNext = async function(index) {
    if (index === 0) {
      check(typeof window.__vdlDispatch === "function", "脚本未启动");
      check(el("statusRight").textContent.includes("VDL-Test"), "启动数据未注入");
      el("batchUserInput").value = "https://www.douyin.com/user/example";
      const art = new Image();
      art.src = "ridgeline.webp";
      await art.decode();
      check(art.naturalWidth === 2240 && art.naturalHeight === 800, "首页插画未加载");
    }
    if (index === pages.length) {
      el("btnThemeQuick").click();
      await wait(180);
      check(document.body.classList.contains("theme-light"), "切换浅色主题失败");
    }
    if (index === 2 * pages.length) {
      if (!window.qualitiesTested) { window.qualitiesTested = true; await qualityCases(); return; }
      document.querySelector('.nav-item[data-page="batch"]').click();
      document.querySelector('#batchModeTabs [data-mode="links"]').click();
      el("batchInput").value = "https://one.example/file\nhttps://one.example/file\nhttps://two.example/file";
      el("btnBatchRunLinks").click();
      for (let i=0; i<30 && !el("batchLinksLog").textContent.includes("已停止"); i++) await wait(60);
      check(el("batchLinksLog").textContent.includes("未提交 1 项"), "批量未停止");
      check(el("batchLinksLog").textContent.includes("去重 1 条"), "去重结果错误");
      el("btnBatchLogin").click();
      check(el("page-settings").classList.contains("active"), "站点设置入口无效");
      document.querySelector('#page-settings .btn-open-tool').click();
      check(el("page-tools").classList.contains("active"), "媒体工具入口无效");
      ask("test.done",index); return;
    }
    const page = pages[index % pages.length];
    const button = document.querySelector(`.nav-item[data-page="${page}"]`);
    button.click();
    await wait(160);
    const panel = el("page-" + page);
    check(panel.classList.contains("active") && panel.offsetHeight > 0, "页面未激活 " + page);
    check(document.querySelectorAll(".nav-item.active").length === 1, "导航状态错误");
    check(button.getAttribute("aria-current") === "page", "当前导航标记缺失");
    if (window.testExtended && page === "tasks") {
      const samples = [
        {task_id:"a", status:"下载中", name:"雪线以北 · 天线站的夜晚", quality:"1080P · 60 fps", total:34000000, downloaded:19000000, speed:3100000},
        {task_id:"b", status:"已完成", name:"旅途手记 03　穿越山谷", quality:"4K · AVC", total:81520000, downloaded:81520000, save_path:"test.mp4"},
        {task_id:"c", status:"失败", name:"高山气象观测记录 · 穿过积雪覆盖的无人山谷，寻找第一缕晨光与仍在运转的六号中继站".repeat(4), total:10, downloaded:2, error:"连接已中断"},
      ];
      window.__vdlDispatch({type:"task_snapshot", tasks:samples});
      await until(() => document.querySelectorAll(".task-row").length === 3, "任务列表未刷新");
      check(el("taskCountSummary").textContent === "3 项" && el("taskBadge").textContent === "1", "队列数量错误");
      check(document.querySelector(".task-row.is-run button").textContent === "取消", "下载中缺少取消入口");
      await extraShot("queue");
      for (const key of ["failed","active","done"]) {
        document.querySelector(`#taskFilterTabs [data-filter="${key}"]`).click();
        check(document.querySelectorAll(".task-row").length === 1, "筛选结果不符 "+key);
      }
      document.querySelector('#taskFilterTabs [data-filter="all"]').click();
      window.__vdlDispatch({type:"task_snapshot", tasks:[]});
      await until(() => el("taskList").querySelector(".empty-state"), "清空任务后未恢复空状态");
    }
    if (window.testExtended && page === "batch") {
      document.querySelector('#batchModeTabs [data-mode="links"]').click();
      check(el("batchLinksPane").offsetHeight > 0, "多行链接面板未显示");
      await extraShot("links");
      document.querySelector('#batchModeTabs [data-mode="user"]').click();
      check(el("batchUserPane").offsetHeight > 0, "作者作品面板未恢复");
      if (index < pages.length) check(el("btnBatchDownloadSel").disabled, "未选作品时不应允许提交");
      el("btnBatchFetch").click();
      check(!el("batchTableBody").childElementCount, "重查作者时残留上次作品");
      await until(() => !el("btnBatchFetch").disabled && el("batchTableBody").children.length === 2, "未加载作品");
      check(!el("btnBatchDownloadSel").disabled, "已勾选作品时应允许提交");
      el("btnBatchNone").click();
      check(el("btnBatchDownloadSel").disabled, "全不选后仍允许提交");
      el("btnBatchAll").click();
      check(document.querySelectorAll(".bchk:checked").length === 1, "增量更新未跳过已下载项");
    }
    if (window.testExtended && (page === "videos" || page === "manga")) {
      const more = el(page === "videos" ? "btnVideosMore" : "btnMangaMore");
      const menu = el(page + "MoreMenu");
      more.click();
      check(menu.offsetHeight > 0 && menu.classList.contains("open"), "更多菜单未展开 " + page);
      await extraShot("menu");
      more.click();
      check(!menu.offsetHeight, "更多菜单未关闭 " + page);
      const prefix = page === "videos" ? "video" : "manga";
      const grid = el(prefix+"Grid"), query = el(prefix+"SearchInput");
      await until(() => grid.querySelectorAll(".media-card").length === 2, "本地库没有载入测试文件 " + page);
      check(grid.querySelector("button.media-thumb-wrap")?.getAttribute("aria-label"), "媒体封面缺少键盘入口");
      query.value = "no-matches"; query.dispatchEvent(new Event("input"));
      check(grid.querySelector(".empty-state"), "搜索无结果没有空状态");
      query.value = ""; query.dispatchEvent(new Event("input"));
      check(grid.querySelectorAll(".media-card").length === 2, "清除搜索没有恢复文件");
    }
    if (page === "settings") {
      check(el("accountRows").children.length === 6, "站点设置未载入");
      check(el("biliAccount").querySelector(".btn-login").textContent === "官网登录", "设置登录入口缺失");
      // 离线测试中内核探测会占用消息处理线程，完成后再发送截图请求。
      for (let i=0; i<150 && el("coreVerDesc").textContent.includes("检测中"); i++) await wait(80);
      check(el("coreVerDesc").textContent.includes("yt-dlp"), "内核状态未刷新");
      if (window.testExtended) {
        el("accountRows").scrollIntoView({block:"center", behavior:"instant"});
        check(el("biliAccount").querySelector(".btn-login").offsetWidth > 0, "官网登录按钮不可用");
        await extraShot("accounts");
        stage.scrollTo({top:stage.scrollHeight, behavior:"instant"});
        check(stage.scrollTop + stage.clientHeight >= stage.scrollHeight - 1, "设置页未滚动到底部");
        await extraShot("bottom");
        stage.scrollTo({top:0, behavior:"instant"});
      }
    }
    if (page === "tools") {
      for (const tool of ["gif","frames","webp"]) {
        document.querySelector(`#toolTabs [data-tool="${tool}"]`).click();
        check(el("toolPane-"+tool).offsetHeight > 0, "媒体工具切换失败 " + tool);
        if (window.testExtended) {
          const hit = tool === "frames" ? el("frmEmptyVeil") : el(tool+"Queue").querySelector("button.empty-state");
          hit.click();
          if (tool !== "frames") {
            const queue = el(tool+"Queue");
            await until(() => queue.querySelectorAll(".queue-item").length === 2, "工具空态点击后没有添加文件");
            queue.querySelector(".btn-danger").click();
            check(queue.querySelectorAll(".queue-item").length === 1, "移除文件无效");
            el(tool === "webp" ? "btnWebpClear" : "btnGifClear").click();
            check(queue.querySelector("button.empty-state"), "清空后无法再次选文件");
          }
        }
        if (window.testExtended && tool !== "webp") await extraShot(tool);
      }
    }
    await wait(100);
    snapshot("test.capture", index);
  };
  setTimeout(() => window.testNext(0),250);
});
"#;

// 本地模拟真实分档的返回结构。让网页走正常预览选择、队列入队和本地 HTTP 下载。
fn quality_sample(state: &AppState, key: &str, dir: &Path) -> serde_json::Value {
    use vdl_core::models::VideoInfo;
    let labels: &[&str] = match key {
        "single" => &["默认画质"],
        "douyin" => &[
            "1080×1920 · 4800kbps · 60fps",
            "720×1280 · 2300kbps · 30fps",
            "540×960 · 30fps",
        ],
        "bili-guest" => &["480P 标清 · AVC", "360P 流畅 · AVC"],
        "bili-audio" => &["1080P · AVC", "720P · AVC", "480P · AVC"],
        "youtube-split" => &["2160p · 30fps · AV1", "720p · 30fps", "480p"],
        "bilibili" => &[
            "4K 超清 · 3840×2160 · 60fps · AV1",
            "1080P 高码率 · 1920×1080 · AVC",
            "720P · 1280×720 · AVC",
        ],
        "x" => &["视频 1 · 2160P", "视频 1 · 720P", "视频 2 · 480P"],
        "instagram" | "xiaohongshu" | "youtube" | "pornhub" | "hanime1" => {
            &["1080P", "720P", "480P"]
        }
        _ => panic!("未知样本"),
    };
    let mut info = VideoInfo {
        source: match key {
            "single" => "douyin",
            "bili-guest" | "bili-audio" => "bilibili",
            "youtube-split" => "youtube",
            _ => key,
        }
        .into(),
        title: format!("画质选择回归 · 本地模拟样本 {key}"),
        aweme_id: key.to_owned(),
        ..Default::default()
    };
    if key == "single" {
        info.extra.insert(
            "quality_notice".into(),
            "只解析到一个视频流，未读到分档表。".into(),
        );
    } else if key == "bili-guest" {
        info.aweme_id = "BV1y7411Q7Eq".into();
        info.extra.insert("bili_cid".into(), "77".into());
        info.extra.insert("bili_login".into(), "signed_out".into());
        info.extra.insert(
            "bili_login_label".into(),
            "B 站返回未登录，已保存的设置未生效".into(),
        );
        info.extra.insert(
            "quality_notice".into(),
            "1080P 高清 本次未提供可用流，当前最高为 480P 标清。".into(),
        );
    } else if key == "bilibili" {
        info.extra.insert(
            "quality_notice".into(),
            "8K 超高清 本次未提供可用流，当前最高为 4K 超清。".into(),
        );
        info.extra
            .insert("quality_size_estimated".into(), "1".into());
    }
    for (idx, label) in labels.iter().enumerate() {
        let address = state
            .media_proxy
            .register_local_file(dir.join(format!("stream-{idx}.mp4")));
        info.quality_sizes
            .insert(address.clone(), (3 - idx as u64) * 1024 * 1024);
        if (key == "bili-audio" && idx < 2) || (key == "youtube-split" && idx == 1) {
            let audio = state.media_proxy.register_local_file(dir.join("test.wav"));
            info.audio_map.insert(address.clone(), audio);
        }
        if key == "x" {
            info.clip_groups
                .insert(address.clone(), if idx < 2 { 1 } else { 2 });
        }
        info.quality_options.push(((*label).into(), address));
    }
    (info.quality, info.play_url) = info.quality_options[0].clone();
    ipc::preview_payload(state, &info, 1)
}

// 以本地合成的播放器对象运行和正式版完全相同的读取表达式。
fn read_official_sample(
    view: &wry::WebView,
    state: &AppState,
    old: &serde_json::Value,
    dir: &Path,
) -> serde_json::Value {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };
    let fixture = r#"((location, document, window) => __READER__)(
        new URL("https://www.bilibili.com/video/BV1y7411Q7Eq/?p=1"), {title:"测试视频"}, {
        __INITIAL_STATE__:{videoData:{bvid:"BV1y7411Q7Eq",pages:[{cid:77}]}},
        __playinfo__:{code:0,data:{quality:80,accept_quality:[80,32],accept_description:["1080P 高清","480P 标清"],
          dash:{video:[{id:32,codecid:7,base_url:"https://sample.bilivideo.com/low"},
                       {id:80,width:1920,height:1080,codecid:7,baseUrl:"https://sample.bilivideo.com/high"}],
          audio:[{baseUrl:"https://sample.bilivideo.com/audio"}]}}}})"#;
    let script = fixture.replace("__READER__", crate::bili_window::PAGE_VIDEO);
    let (tx, rx) = mpsc::channel();
    view.evaluate_script_with_callback(&script, move |s| {
        let _ = tx.send(s);
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let raw = loop {
        if let Ok(data) = rx.try_recv() {
            break data;
        }
        assert!(Instant::now() < deadline, "读取模拟播放信息超时");
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        unsafe {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(3));
    };
    let page: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let old: vdl_core::models::VideoInfo = serde_json::from_value(old.clone()).unwrap();
    let mut info = vdl_parsers::bilibili::from_official_page(&old.aweme_id, &old, &page).unwrap();
    assert_eq!(info.extra["bili_quality"], "80");
    assert_eq!(
        info.audio_map[&info.play_url],
        "https://sample.bilivideo.com/audio"
    );
    assert_eq!(info.play_url, "https://sample.bilivideo.com/high");
    // 媒体替换为本地已含音轨的测试文件；这里只验证实际选择的下载内容。
    info.audio_map.clear();
    info.title = "画质选择回归 · 本地模拟样本 bili-site".into();
    for (i, (_, url)) in info.quality_options.iter_mut().enumerate() {
        *url = state
            .media_proxy
            .register_local_file(dir.join(format!("stream-{i}.mp4")));
    }
    info.play_url = info.quality_options[0].1.clone();
    info.raw_play_url = info.play_url.clone();
    info.play_url_candidates = info
        .quality_options
        .iter()
        .map(|(_, u)| u.clone())
        .collect();
    ipc::preview_payload(state, &info, 1)
}

fn parse_failure_class(reply: &ipc::IpcResponse) -> Option<&'static str> {
    if reply.ok {
        return None;
    }
    // 诊断只输出稳定分类，不记录分享链接、参数或原始错误上下文。
    Some(
        reply
            .error
            .as_deref()
            .and_then(vdl_parsers::parse_block_reason)
            .map(|reason| reason.as_str())
            .unwrap_or("parse_failed"),
    )
}

#[test]
fn parse_failures_are_distinct_from_playback_errors() {
    let mut reply = ipc::IpcResponse {
        id: 3,
        ok: false,
        data: None,
        error: None,
    };
    for (message, kind) in [
        ("[access_denied] HTTP 403", "access_denied"),
        ("[verification_required] 需要验证", "verification_required"),
        ("[login_required] 需要登录", "login_required"),
        ("[rate_limited] 请稍后", "rate_limited"),
        ("网络问题 https://example.invalid/hidden", "parse_failed"),
    ] {
        reply.error = Some(message.into());
        assert_eq!(parse_failure_class(&reply), Some(kind));
    }
    reply.ok = true;
    reply.error = None;
    assert_eq!(parse_failure_class(&reply), None);
}

fn create_test_videos(dir: &Path) {
    use vdl_core::media_tools::webp::{self, WebpOptions};
    // 两秒单声道静音，供本地合成视频做实际双轨播放测试。
    let rate = 8_000u32;
    let samples = 2 * rate;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + samples).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(rate.to_le_bytes());
    wav.extend(rate.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(8u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(samples.to_le_bytes());
    wav.resize(44 + samples as usize, 128);
    fs::write(dir.join("test.wav"), wav).unwrap();
    for i in 0..3 {
        let source = dir.join(format!("frame-{i}.webp"));
        let image =
            image::RgbImage::from_fn(160, 90, |x, y| image::Rgb([x as u8, y as u8, 50 + 70 * i]));
        image.save(&source).unwrap();
        // 静态 WebP 每帧 100 ms，独立音轨的预览使用 20 帧合成的两秒视频。
        let sources = vec![source; if i == 1 { 20 } else { 1 }];
        webp::convert(
            &sources,
            &dir.join(format!("stream-{i}.mp4")),
            &WebpOptions {
                background: "#fff".into(),
                crf: 18,
                overwrite: false,
            },
            &std::sync::atomic::AtomicBool::new(false),
            |_, _, _| {},
        )
        .unwrap();
    }
}

#[test]
#[ignore = "需要本机 WebView2，VDL_UI_TEST_DIR 指定新的隔离测试目录"]
fn webview_renders_original_pages() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };
    let viewport = test_viewport();
    let strict = matches!(std::env::var("VDL_UI_STRICT").as_deref(), Ok("1"));
    let extended = matches!(std::env::var("VDL_UI_EXTENDED").as_deref(), Ok("1"));
    let dir =
        std::path::PathBuf::from(std::env::var_os("VDL_UI_TEST_DIR").expect("VDL_UI_TEST_DIR"));
    fs::create_dir(&dir).unwrap();
    let mut builder = EventLoopBuilder::<()>::with_user_event();
    builder.with_any_thread(true);
    let event_loop = builder.build();
    let window = WindowBuilder::new()
        .with_visible(false)
        .with_decorations(false)
        .with_inner_size(viewport)
        .build(&event_loop)
        .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let paths = vdl_core::paths::RuntimePaths {
        app_base_dir: dir.clone(),
        config_path: dir.join("sample.json"),
        seed_config_path: None,
        profile_root_dir: dir.clone(),
    };
    let cfg = ConfigStore::load_or_default(&paths.config_path);
    cfg.update(|c| {
        c.download_path = dir.join("VDL-Test").to_string_lossy().into_owned();
        c.auto_copy_file = false;
        c.download_cover = false;
        c.segment_download = false;
        c.proxy_mode = "off".into();
        c.clipboard_sniff = false;
        c.accent_color = "pclblue".into();
        c.mica_effect = true;
    })
    .unwrap();
    let (ev, _) = tokio::sync::mpsc::unbounded_channel();
    let (tx, _) = tokio::sync::broadcast::channel(32);
    let state = Arc::new(
        rt.block_on(AppState::start(cfg, paths, Instant::now(), ev, tx))
            .unwrap(),
    );
    create_test_videos(&dir);
    let (send, recv) = mpsc::channel();
    let mut context = wry::WebContext::new(Some(dir.join("webview")));
    let inspect_page = format!("window.testExtended={extended};\n{INSPECT_PAGE}");
    let view = desktop_view(
        WebViewBuilder::new_with_web_context(&mut context),
        &state.build_boot_init_payload(false),
    )
    .with_initialization_script(&inspect_page)
    .with_ipc_handler(move |req| {
        let _ = send.send(serde_json::from_str::<IpcRequest>(req.body()).unwrap());
    })
    .build(&window)
    .unwrap();
    mute_test_window(&view);
    let mut layout_errors = Vec::new();
    let mut snapshot = |name: &str, params: &serde_json::Value| {
        let layout = params["layout"].as_str().expect("缺少截图尺寸");
        let errors = params["errors"].as_str().expect("缺少布局检查结果");
        let details = format!(
            "{name} 逻辑窗口 {}×{} {layout}",
            viewport.width, viewport.height
        );
        if errors.is_empty() {
            println!("{details}");
        } else {
            let message = format!("{details}，{errors}");
            eprintln!("布局警告 {message}");
            layout_errors.push(message);
        }
        let path = dir.join(name);
        capture(&view, &path);
        assert!(fs::metadata(&path).unwrap().len() > 5000, "截图异常 {name}");
    };
    let mut shots = 0;
    let mut extra_shots = 0;
    let mut downloads = 0;
    let mut parses = 0;
    let mut held_requests = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(if extended { 85 } else { 55 });
    loop {
        assert!(Instant::now() < deadline, "等待界面超时，已渲染 {shots} 页");
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        unsafe {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let Ok(req) = recv.try_recv() else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        match req.cmd.as_str() {
            "test.error" => panic!("页面异常 {}", req.params),
            "test.done" => {
                assert_eq!(shots, 14);
                assert_eq!(extra_shots, if extended { 16 } else { 0 }, "扩展截图数量");
                assert_eq!(parses, 1, "明确限制后不应再发请求");
                assert!(held_requests.is_empty(), "仍有未确认的解析结果");
                break;
            }
            "test.capture" => {
                assert_eq!(req.params["value"].as_u64(), Some(shots));
                snapshot(&format!("page-{shots:02}.png"), &req.params);
                shots += 1;
                view.evaluate_script(&format!("window.testNext({shots})"))
                    .unwrap();
            }
            "test.extra" if extended => {
                let suffix = req.params["value"].as_str().unwrap();
                assert!(matches!(
                    suffix,
                    "links" | "menu" | "gif" | "frames" | "bottom" | "queue" | "accounts"
                ));
                snapshot(&format!("page-{shots:02}-{suffix}.png"), &req.params);
                extra_shots += 1;
                view.evaluate_script("window.extraCaptured=true").unwrap();
            }
            "test.quality" => {
                assert_eq!(req.params["value"].as_array().unwrap().len(), 3);
                assert_eq!(downloads, 9);
                rt.block_on(async {
                    tokio::time::timeout(Duration::from_secs(8), state.downloader.wait_idle())
                        .await
                        .unwrap();
                });
                let jobs = state.downloader.all_tasks();
                assert_eq!(jobs.len(), 9);
                for task in jobs {
                    let expected =
                        if task.name.contains("bilibili") || task.name.contains("bili-site") {
                            0
                        } else if task.name.contains("douyin") {
                            1
                        } else {
                            2
                        };
                    assert_eq!(
                        task.status,
                        vdl_core::models::TaskStatus::Completed,
                        "{}",
                        task.error
                    );
                    assert_eq!(
                        fs::read(&task.save_path).unwrap(),
                        fs::read(dir.join(format!("stream-{expected}.mp4"))).unwrap()
                    );
                }
                snapshot("quality.png", &req.params);
                view.evaluate_script("window.testNext(14)").unwrap();
            }
            "test.volume" => {
                snapshot("volume.png", &req.params);
                view.evaluate_script("window.volumeCaptured=true").unwrap();
            }
            "test.guest" => {
                snapshot("bili-guest.png", &req.params);
                view.evaluate_script("window.guestCaptured=true").unwrap();
            }
            "test.webquality" => {
                snapshot("bili-official.png", &req.params);
                view.evaluate_script("window.gotWebScreenshot=true")
                    .unwrap();
            }
            "system.open_work" => {
                let text = req.params["text"].as_str().unwrap();
                let url = vdl_parsers::official_work_page(text).unwrap();
                assert_eq!(text, url);
                assert!(url.starts_with("https://www.youtube.com/"));
                let reply = ipc::IpcResponse {
                    id: req.id,
                    ok: true,
                    data: Some(json!({"ok": true})),
                    error: None,
                };
                let name = serde_json::to_string(&url).unwrap();
                view.evaluate_script(&format!(
                    "{}window.workCommand={};window.requestedWork={name};",
                    reply_script(reply),
                    serde_json::to_string(&req.cmd).unwrap()
                ))
                .unwrap();
            }
            "parse.share" if req.params["text"] == "sample-delayed" => {
                held_requests.push(req.id);
                view.evaluate_script("window.heldRequest=true").unwrap();
            }
            "test.release" => {
                let count = held_requests.len();
                let mut script = String::new();
                for id in held_requests.drain(..) {
                    let reply = if req.params["success"] == true {
                        ipc::ipc_result(id, Ok(quality_sample(&state, "xiaohongshu", &dir)))
                    } else {
                        let error = vdl_parsers::ShareError {
                            message: "[verification_required] 离线样本（HTTP 403）".into(),
                            work_page: Some("https://www.youtube.com/watch?v=Abc_def-123".into()),
                        };
                        ipc::ipc_result(id, Err(error))
                    };
                    script.push_str(&reply_script(reply));
                }
                script.push_str(&format!("window.releasedCount={count};"));
                view.evaluate_script(&script).unwrap();
            }
            "parse.share"
                if req.params["prepare_preview"] != false
                    && vdl_parsers::official_work_page(req.params["text"].as_str().unwrap())
                        .is_some() =>
            {
                let text = req.params["text"].as_str().unwrap();
                let url = vdl_parsers::official_work_page(text).unwrap();
                let error = vdl_parsers::ShareError {
                    message: "[verification_required] YouTube 需要安全验证".into(),
                    work_page: Some(url),
                };
                let reply = ipc::ipc_result(req.id, Err(error));
                view.evaluate_script(&reply_script(reply)).unwrap();
            }
            "parse.share" if req.params["prepare_preview"] != false => {
                let key = req.params["text"].as_str().unwrap();
                let data = if key == "bili-site" {
                    let native = quality_sample(&state, "bili-guest", &dir);
                    read_official_sample(&view, &state, &native["info"], &dir)
                } else {
                    quality_sample(&state, key, &dir)
                };
                let reply = ipc::IpcResponse {
                    id: req.id,
                    ok: true,
                    data: Some(data),
                    error: None,
                };
                view.evaluate_script(&reply_script(reply)).unwrap();
            }
            "download.enqueue" => {
                let idx = match req.params["info"]["source"].as_str() {
                    Some("douyin") => 1,
                    Some("bilibili") => 0,
                    _ => 2,
                };
                assert_eq!(req.params["quality_index"], idx);
                let expected = req.params["info"]["quality_options"][idx as usize][1].clone();
                let reply = rt.block_on(dispatch_ipc(state.clone(), req));
                assert!(reply.ok, "{:?}", reply.error);
                assert_eq!(reply.data.as_ref().unwrap()["tasks"][0]["url"], expected);
                downloads += 1;
                view.evaluate_script(&reply_script(reply)).unwrap();
            }
            "parse.share" => {
                parses += 1;
                assert_eq!(req.params["prepare_preview"], false);
                let error = vdl_parsers::ShareError::from("[rate_limited] 测试限流".to_owned());
                let reply = ipc::ipc_result(req.id, Err(error));
                assert!(reply.data.is_none());
                view.evaluate_script(&reply_script(reply)).unwrap();
            }
            "batch.resolve_user"
            | "library.videos.load"
            | "library.manga.load"
            | "system.pick_files"
            | "system.pick_file"
                if extended =>
            {
                // 仅拦截临时测试窗口内的选择与列表请求，不打开系统对话框。
                let data = match req.cmd.as_str() {
                    "batch.resolve_user" => json!({"sec_uid":"sample","first_page":{
                        "nickname":"远山","items":[
                            {"info":{"aweme_id":"1","title":"雪线以北","duration":45000,"quality":"1080P · 60fps"},"downloaded":false},
                            {"info":{"aweme_id":"2","title":"风向","quality":"1080P"},"downloaded":true}
                        ]
                    }}),
                    "library.videos.load" => json!({"items":[
                        {"entry":{"title":"山地观测站 · 日落","path":"station.mp4","duration_ms":321000,"position_ms":62000,"favorite":true},"cover_url":"ridgeline.webp","exists":true,"file_size":32700000},
                        {"entry":{"title":"冬日影像笔记","path":"winter.mp4"},"exists":false}
                    ]}),
                    "library.manga.load" => json!({"books":[
                        {"book":{"title":"山脊手记","folder":"ridge","page_index":3,"page_count":25,"favorite":true},"cover_url":"ridgeline.webp"},
                        {"book":{"title":"第七号站台","folder":"station","page_index":0,"page_count":120}}
                    ]}),
                    "system.pick_files" => json!({"paths":["first","second"]}),
                    _ => json!({"path":null}),
                };
                let reply = ipc::IpcResponse {
                    id: req.id,
                    ok: true,
                    data: Some(data),
                    error: None,
                };
                view.evaluate_script(&reply_script(reply)).unwrap();
            }
            "preview.select"
            | "clipboard.suppress"
            | "settings.accounts"
            | "settings.update"
            | "library.videos.load"
            | "library.manga.load"
            | "download.list"
            | "core.status"
            | "app.ready"
            | "logs.since" => {
                let reply = rt.block_on(dispatch_ipc(state.clone(), req));
                assert!(reply.ok, "{:?}", reply.error);
                view.evaluate_script(&reply_script(reply)).unwrap();
            }
            other => panic!("离线测试出现意外调用：{other}"),
        }
    }
    assert_eq!(state.config.snapshot().theme, "light");
    state.begin_shutdown();
    assert!(
        !strict || layout_errors.is_empty(),
        "共 {} 张截图出现布局越界\n{}",
        layout_errors.len(),
        layout_errors.join("\n")
    );
}

fn mute_test_window(web: &wry::WebView) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_8;
    use windows::core::Interface;
    unsafe {
        web.controller()
            .CoreWebView2()
            .unwrap()
            .cast::<ICoreWebView2_8>()
            .unwrap()
            .SetIsMuted(true)
            .unwrap();
    }
}

/// 手动联网验收。仅在显式指定样本和专用 VDL 站点目录时执行。
#[test]
#[ignore = "需要 B 站公开链接和 VDL 的专属官网登录目录"]
fn bilibili_single_parse_from_home() {
    let url = std::env::var("VDL_BILI_TEST_URL").unwrap();
    let root = std::path::PathBuf::from(std::env::var_os("VDL_BILI_TEST_ROOT").unwrap());
    assert!(root.join("bilibili-webview").is_dir());
    assert!(url.starts_with("https://www.bilibili.com/video/BV"));
    preview_public_video(&url, Some(root));
}

/// 手动验收公开单视频。只用新建的临时配置，复现空白手动代理的旧设置。
#[test]
#[ignore = "需要 VDL_PUBLIC_TEST_URL 指定公开的小红书或 YouTube 视频链接"]
fn public_video_from_home() {
    let url = std::env::var("VDL_PUBLIC_TEST_URL").unwrap();
    assert!(matches!(
        vdl_parsers::detect_platform(&url),
        Ok(vdl_core::domain::Platform::Xiaohongshu | vdl_core::domain::Platform::Youtube)
    ));
    preview_public_video(&url, None);
}

fn preview_public_video(url: &str, official_root: Option<std::path::PathBuf>) {
    use tao::platform::run_return::EventLoopExtRunReturn;
    let viewport = test_viewport();
    let dir = std::path::PathBuf::from(std::env::var_os("VDL_UI_TEST_DIR").unwrap());
    let bili = official_root.is_some();
    fs::create_dir(&dir).unwrap();
    let mut builder = EventLoopBuilder::<UserEvent>::with_user_event();
    builder.with_any_thread(true);
    let mut event_loop = builder.build();
    let events = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_visible(false)
        .with_decorations(false)
        .with_inner_size(viewport)
        .build(&event_loop)
        .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let paths = vdl_core::paths::RuntimePaths {
        app_base_dir: dir.clone(),
        config_path: dir.join("test.json"),
        seed_config_path: None,
        profile_root_dir: official_root.unwrap_or_else(|| dir.clone()),
    };
    let cfg = ConfigStore::load_or_default(&paths.config_path);
    cfg.update(|c| {
        c.clipboard_sniff = false;
        c.auto_copy_file = false;
        c.download_path = dir.to_string_lossy().into_owned();
        if !bili {
            c.proxy_mode = "manual".into();
            c.proxy_value.clear();
        }
    })
    .unwrap();
    let (tx, _) = tokio::sync::mpsc::unbounded_channel();
    let (progress, _) = tokio::sync::broadcast::channel(32);
    let state = Arc::new(
        rt.block_on(AppState::start(cfg, paths, Instant::now(), tx, progress))
            .unwrap(),
    );
    state.bili_events.set(events.clone()).unwrap();
    let mut context = wry::WebContext::new(Some(dir.join("main")));
    let mut boot = state.build_boot_init_payload(false);
    boot["accounts"] = json!({});
    let (tx, rx) = mpsc::channel();
    let web = desktop_view(WebViewBuilder::new_with_web_context(&mut context), &boot)
        .with_initialization_script(r#"window.addEventListener("load", () => window.ipc.postMessage(JSON.stringify({id:0,cmd:"test.loaded"})))"#)
        .with_ipc_handler(move |r| {
            if let Ok(req) = serde_json::from_str::<IpcRequest>(r.body()) {
                let _ = tx.send(req);
            }
        })
        .build(&window).unwrap();
    mute_test_window(&web);
    let mut official = bili_window::OfficialWindow::default();
    let mut parses = 0;
    let mut lookups = 0;
    let mut status = None;
    let start = Instant::now();
    let mut finished = false;
    const RESULT: &str = r##"
        setTimeout(async () => {
            const el = id => document.getElementById(id);
            const sel = el("qualitySelect");
            const input = el("shareInput").closest(".command-bar");
            const video = document.querySelector("#previewStage video");
            const audio = el("previewAudio");
            const slider = el("previewVolume");
            const mute = el("btnPreviewMute");
            const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
            const report = {label:sel.title, count:sel.options.length, selected:sel.selectedIndex,
                buttons:input.querySelectorAll("button").length,
                status:el("parseStatus").dataset.mode, split:!!audio.getAttribute("src"),
                visible:slider.offsetWidth > 0 && mute.offsetWidth > 0};
            if (report.status !== "ready") {
                report.stage = "parse";
                report.failure = window.parseFailure || "parse_failed";
                report.officialAction = !!el("parseStatus").querySelector("button");
                el("shareInput").value = "";
                window.ipc.postMessage(JSON.stringify({id:0,cmd:"test.result",params:report}));
                return;
            }
            report.stage = "playback";
            try {
                const level = n => {
                    slider.value = String(n);
                    slider.dispatchEvent(new Event("input", {bubbles: true}));
                };
                if (!video) throw new Error("没有视频元素");
                if (report.split) {
                    if (!report.visible) throw new Error("分轨控件未出现");
                    level(21);
                }
                await Promise.race([video.play(), wait(14000).then(() => { throw new Error("播放等待超时"); })]);
                const track = report.split ? audio : video;
                for (let i=0; i<80 && (track.paused || track.currentTime < 0.2); i++) await wait(100);
                report.playing = !video.paused && !track.paused && track.readyState >= 2;
                report.width = video.videoWidth;
                report.height = video.videoHeight;
                report.start = track.currentTime;
                if (report.split) {
                    report.initial = Math.round(audio.volume * 100);
                    mute.click();
                    await wait(120);
                    report.silent = audio.muted && video.muted;
                    mute.click();
                    await wait(120);
                    report.restored = !audio.muted && Math.round(audio.volume * 100) === 21;
                    level(63);
                }
                await wait(400);
                report.level = Math.round(track.volume * 100);
                report.end = track.currentTime;
                report.delta = Math.abs(video.currentTime - track.currentTime);
                report.readout = el("previewVolumeText").textContent;
            } catch(e) { report.error = e.name; }
            video?.pause();
            await wait(160);
            report.paused = audio.paused && (!video || video.paused);
            el("shareInput").value = "";
            window.ipc.postMessage(JSON.stringify({id:0,cmd:"test.result",params:report}));
        }, 400);
    "##;
    event_loop.run_return(|event, target, flow| {
        *flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(30));
        if start.elapsed() > Duration::from_secs(60) || finished {
            *flow = ControlFlow::Exit;
            return;
        }
        match event {
            Event::UserEvent(UserEvent::BiliLookup(req)) => {
                lookups += 1;
                official.lookup(req, target, &events, &state.rt_paths.profile_root_dir);
            }
            Event::UserEvent(UserEvent::BiliLoaded(id)) => official.loaded(id, &events),
            Event::UserEvent(UserEvent::BiliResult(id, value)) => official.finish(id, value),
            Event::UserEvent(UserEvent::EvalScript(js)) => web.evaluate_script(&js).unwrap(),
            Event::MainEventsCleared => {
                while let Ok(req) = rx.try_recv() {
                    match req.cmd.as_str() {
                        "test.loaded" => {
                            let link = serde_json::to_string(&url).unwrap();
                            web.evaluate_script(&format!(r#"document.getElementById("shareInput").value={link};document.getElementById("btnParse").click();"#)).unwrap();
                        }
                        "test.result" => {
                            status = Some(req.params);
                            capture(&web, &dir.join("one-click.png"));
                            finished = true;
                        }
                        "app.ready" | "parse.share" => {
                            let parse = req.cmd == "parse.share";
                            if parse { parses += 1; }
                            let st = state.clone();
                            let sender = events.clone();
                            rt.spawn(async move {
                                let reply = dispatch_ipc(st, req).await;
                                let failure = parse_failure_class(&reply);
                                let mut script = reply_script(reply);
                                if parse {
                                    let code = serde_json::to_string(&failure).unwrap();
                                    script.push_str(&format!("window.parseFailure={code};"));
                                    script.push_str(RESULT);
                                }
                                let _ = sender.send_event(UserEvent::EvalScript(script));
                            });
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    });
    state.begin_shutdown();
    let result = status.expect("未能取得单击结果");
    println!("解析次数 {parses}，官网加载次数 {lookups}，返回 {result}");
    assert_eq!(parses, 1);
    if result["stage"] == "parse" {
        panic!("站点解析未通过，未进入播放器，原因 {}", result["failure"]);
    }
    assert_eq!(lookups, usize::from(bili));
    assert_eq!(result["stage"], "playback");
    assert_eq!(result["buttons"], 3);
    assert_eq!(result["selected"], 0);
    assert!(result["count"].as_u64().unwrap_or_default() > 0);
    assert!(result["width"].as_u64().unwrap_or_default() > 0);
    assert!(result["height"].as_u64().unwrap_or_default() > 0);
    assert_eq!(result["playing"], true);
    assert_eq!(result["paused"], true);
    assert!(result["end"].as_f64().unwrap() > result["start"].as_f64().unwrap());
    assert!(result["delta"].as_f64().unwrap() < 0.5);
    if result["split"] == true {
        for flag in ["visible", "silent", "restored"] {
            assert_eq!(result[flag], true, "{flag}");
        }
        assert_eq!(result["initial"], 21);
        assert_eq!(result["level"], 63);
        assert_eq!(result["readout"], "63%");
    }
    if bili {
        assert_eq!(result["split"], true);
        assert!(result["label"]
            .as_str()
            .is_some_and(|v| v.contains("1080P") || v.contains("4K") || v.contains("8K")));
    }
}
