(() => {
  const ACCENTS = [
    ["deepsea", "#1A4A8E"], ["pclblue", "#2B7AE4"], ["emerald", "#0E8A58"], ["lava", "#E05A24"],
    ["titanium", "#646E7A"], ["celadon", "#3E7D78"], ["rosegold", "#9E6B75"],
    ["danxia", "#995353"], ["cambrian", "#3B4F66"], ["pearl", "#687486"]
  ];
  const PLATFORMS = [
    ["douyin", "抖音", "cookie"],
    ["bilibili", "Bilibili", "bili_cookie"],
    ["x", "X (Twitter)", "x_cookie"],
    ["instagram", "Instagram", "ins_cookie"],
    ["xiaohongshu", "小红书", "xhs_cookie"],
    ["youtube", "YouTube", "yt_cookie"],
    ["jmcomic", "禁漫天堂", "jm_cookie"]
  ];
  const COOKIE_SPECS = {
    douyin: {
      guide: "在浏览器登录 www.douyin.com 后，按 F12 → 应用/Application → Cookies 中找到以下字段：",
      fields: [
        ["sessionid", "抖音网页版登录后的 sessionid（最重要）", true],
        ["ttwid", "ttwid（可选，提高接口通过率）", false],
        ["msToken", "msToken（可选）", false]
      ]
    },
    x: {
      guide: "在浏览器登录 x.com 后，按 F12 → 应用/Application → Cookies → x.com 中找到以下字段：",
      fields: [
        ["auth_token", "x.com 登录后的 auth_token", true],
        ["ct0", "x.com 登录后的 ct0（CSRF 令牌）", true]
      ]
    },
    instagram: {
      guide: "在浏览器登录 instagram.com 后，按 F12 → 应用/Application → Cookies → instagram.com 中找到：",
      fields: [
        ["sessionid", "instagram.com 登录后的 sessionid", true],
        ["csrftoken", "instagram.com 登录后的 csrftoken", true],
        ["ds_user_id", "instagram.com 的 ds_user_id（可选）", false]
      ]
    },
    bilibili: {
      guide: "在浏览器登录 bilibili.com 后，按 F12 → 应用/Application → Cookies → bilibili.com 中找到：",
      fields: [
        ["SESSDATA", "bilibili.com 登录后的 SESSDATA（必填，解锁高画质）", true],
        ["bili_jct", "bilibili.com 的 bili_jct（可选，CSRF）", false],
        ["DedeUserID", "bilibili.com 的 DedeUserID（可选）", false]
      ]
    },
    xiaohongshu: {
      guide: "在浏览器登录 xiaohongshu.com 后，按 F12 → 应用/Application → Cookies 中找到：",
      fields: [
        ["web_session", "xiaohongshu.com 登录后的 web_session（最重要）", true],
        ["a1", "xiaohongshu.com 的 a1（可选）", false],
        ["webId", "xiaohongshu.com 的 webId（可选）", false]
      ]
    },
    jmcomic: {
      guide: "在浏览器登录 18comic.vip 后，按 F12 → 应用/Application → Cookies 中找到 AVS：",
      fields: [["AVS", "禁漫登录后的 AVS（大部分本子免登录）", true]]
    },
    youtube: {
      guide: "强烈建议优先点击「网页登录」（部分 Cookie 带 HttpOnly 控制台不可见），手动填请查找：",
      fields: [
        ["SAPISID", "youtube.com 的 SAPISID（必填）", true],
        ["SID", "youtube.com 的 SID（必填）", true],
        ["HSID", "HSID（可选）", false],
        ["SSID", "SSID（可选）", false],
        ["__Secure-1PSID", "__Secure-1PSID（可选）", false],
        ["__Secure-3PSID", "__Secure-3PSID（可选）", false]
      ]
    }
  };

  let seq = 1;
  const pending = new Map();
  const state = {
    version: "2.1.1",
    config: {},
    resolvedTheme: "dark",
    systemTheme: "dark",
    accounts: {},
    tasks: [],
    removedTaskIds: new Set(),
    completedToastSeen: new Set(),
    currentInfo: null,
    previewOptions: [],
    jmSessionId: "",
    jmChapters: [],
    jmChapterIdx: 0,
    jmPageIdx: 0,
    jmPageCount: 0,
    taskFilter: "all",
    videoItems: [],
    filteredVideos: [],
    playingIdx: -1,
    videoCtrlHidden: false,
    videoLoop: (() => { try { return localStorage.getItem("vdl_video_loop") === "1"; } catch { return false; } })(),
    mangaBooks: [],
    mangaPrefs: { fit: "page", rtl: false, paper: false },
    mangaPages: [],
    mangaIdx: 0,
    mangaFolder: "",
    mangaFav: false,
    mangaStrip: false,
    mangaZoom: 1.0,
    mangaBarsHidden: false,
    batchItems: [],
    batchSecUid: "",
    batchNickname: "",
    batchCursor: 0,
    batchHasMore: false,
    lastBatchClipSeen: "",
    clipSniffPayload: null,
    clipSniffTimer: null,
    logSeq: 0,
    logEntries: [],
    logTimer: null,
    logPath: "",
    logDir: "",
    sidecarReady: false,
    ffmpegPath: "",
    proxyDesc: "",
    webpQueue: [],
    gifQueue: [],
    activeJobs: { webp: "", gif: "", frames: "", ffmpeg: "" },
    frmMeta: { duration_ms: 0, fps: 30, in_ms: 0, out_ms: 0, view_in: 0, view_out: 0, activeHandle: "out", pos_ms: 0, dragging: null, stopAtOut: false },
    fpState: { files: [], fps: 24, idx: 0, timer: null, outDir: "" }
  };

  // ==================== IPC 与基础工具 ====================
  function rpc(cmd, params = {}) {
    return new Promise((resolve, reject) => {
      const id = seq++;
      pending.set(id, { resolve, reject });
      window.ipc.postMessage(JSON.stringify({ id, cmd, params }));
    });
  }

  window.__vdlDispatch = (msg) => {
    if (msg.type === "ipc_reply") {
      const p = pending.get(msg.id);
      if (p) {
        pending.delete(msg.id);
        if (msg.ok) p.resolve(msg.data);
        else p.reject(new Error(msg.error || "未知错误"));
      }
    } else if (msg.type === "task_update") {
      onTaskUpdateEvent(msg.task);
    } else if (msg.type === "tool_progress") {
      onToolProgressEvent(msg);
    } else if (msg.type === "tool_done") {
      onToolDoneEvent(msg);
    } else if (msg.type === "clipboard_link") {
      onClipboardLinkEvent(msg);
    } else if (msg.type === "ffmpeg_ready") {
      onFfmpegReadyEvent(msg);
    }
  };

  function onFfmpegReadyEvent(msg) {
    const p = String(msg?.ffmpeg_path || "").trim();
    if (!p) return;
    state.ffmpegPath = p;
    const desc = document.getElementById("ffmpegPathDesc");
    if (desc) desc.textContent = `已就绪：${p}`;
    updateRailTelemetry();
  }

  function suppressSelfCopy(text, dedupKey = "") {
    const raw = String(text || "").trim();
    if (!raw && !dedupKey) return;
    rpc("clipboard.suppress", { text: raw, dedup_key: String(dedupKey || "") }).catch(() => {});
  }

  async function readClipboardSafe() {
    try {
      const clip = await navigator.clipboard.readText();
      if (clip && clip.trim()) return clip;
    } catch {}
    try {
      const r = await rpc("clipboard.read_text");
      return String(r?.text || "");
    } catch {
      return "";
    }
  }

  function hideClipSniffBar() {
    const bar = document.getElementById("clipSniffBar");
    if (bar) bar.classList.remove("show");
    clearTimeout(state.clipSniffTimer);
    state.clipSniffTimer = null;
  }

  function armClipSniffTimer() {
    clearTimeout(state.clipSniffTimer);
    state.clipSniffTimer = setTimeout(() => hideClipSniffBar(), 12000);
  }

  function onClipboardLinkEvent(msg) {
    if (!msg || !msg.target) return;
    state.clipSniffPayload = msg;
    const bar = document.getElementById("clipSniffBar");
    const badge = document.getElementById("clipSniffBadge");
    const txt = document.getElementById("clipSniffText");
    const batchBtn = document.getElementById("btnClipSniffBatch");
    if (!bar || !badge || !txt) return;
    badge.textContent = msg.label || String(msg.platform || "LINK").toUpperCase();
    txt.textContent = msg.target;
    txt.title = msg.raw_text || msg.target;
    if (batchBtn) batchBtn.style.display = msg.is_user_profile ? "inline-flex" : "none";
    bar.classList.add("show");
    armClipSniffTimer();
  }

  document.addEventListener("copy", () => {
    const sel = window.getSelection ? window.getSelection().toString().trim() : "";
    if (sel) suppressSelfCopy(sel);
  });

  function toast(msg, duration = 2600) {
    const el = document.getElementById("toast");
    el.textContent = msg;
    el.classList.add("show");
    clearTimeout(el._t);
    el._t = setTimeout(() => el.classList.remove("show"), duration);
  }

  function fmtBytes(n) {
    if (!n) return "0 B";
    const u = ["B", "KB", "MB", "GB"];
    let i = 0, v = n;
    while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
    return (i === 0 ? Math.round(v) : v.toFixed(1)) + " " + u[i];
  }

  function fmtCount(n) {
    n = Number(n || 0);
    if (n < 10000) return String(n);
    if (n < 1e8) return (n / 1e4).toFixed(1) + "万";
    return (n / 1e8).toFixed(1) + "亿";
  }

  function fmtDuration(ms) {
    const sec = Math.round(Number(ms || 0) / 1000);
    if (!sec) return "";
    const m = Math.floor(sec / 60), s = sec % 60;
    return m > 0 ? `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}` : `${s}s`;
  }

  function fmtClockMs(ms) {
    const t = Math.max(0, Math.round(Number(ms || 0)));
    const rem = t % 1000;
    const sec = Math.floor(t / 1000);
    const h = Math.floor(sec / 3600);
    const m = Math.floor((sec % 3600) / 60);
    const s = sec % 60;
    return `${String(h).padStart(2, "0")}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}.${String(rem).padStart(3, "0")}`;
  }

  function fmtMmSs(ms) {
    const total = Math.max(0, Math.floor(Number(ms || 0) / 1000));
    const h = Math.floor(total / 3600);
    const m = Math.floor((total % 3600) / 60);
    const s = total % 60;
    return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}` : `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
  }

  function parseTimeToMs(str) {
    const raw = String(str || "").trim();
    if (!raw) return null;
    const parts = raw.split(":");
    if (parts.length > 3) return null;
    let total = 0;
    for (const p of parts) {
      const v = Number(p);
      if (!Number.isFinite(v) || v < 0) return null;
      total = total * 60 + v;
    }
    return Math.round(total * 1000);
  }

  function parseFpsFromLabel(label) {
    const txt = String(label || "");
    const m1 = txt.match(/(\d{2,3})\s*(?:fps|帧)/i);
    if (m1) return Number(m1[1]);
    const m2 = txt.match(/p(\d{2,3})(?![0-9])/i);
    if (m2 && Number(m2[1]) >= 24) return Number(m2[1]);
    return 0;
  }

  function setFpsBadge(el, label) {
    const fps = parseFpsFromLabel(label);
    if (!fps) { el.style.display = "none"; return; }
    el.style.display = "inline-block";
    el.textContent = `${fps}fps`;
    el.className = "fps-pill " + (fps >= 50 ? "fps-high" : (fps >= 25 ? "fps-mid" : "fps-low"));
  }

  function folderNameOf(p) {
    const s = String(p || "").replace(/[\\/]+$/, "");
    const idx = Math.max(s.lastIndexOf("/"), s.lastIndexOf("\\"));
    return idx >= 0 ? s.slice(idx + 1) : s;
  }

  function parentDirOf(p) {
    const s = String(p || "").replace(/[\\/]+$/, "");
    const idx = Math.max(s.lastIndexOf("/"), s.lastIndexOf("\\"));
    return idx > 0 ? s.slice(0, idx) : "";
  }

  // ==================== 应用内确认框与帮助弹窗 ====================
  let confirmResolver = null;
  function openConfirm(title, bodyText, okLabel = "确认") {
    return new Promise((resolve) => {
      confirmResolver = resolve;
      document.getElementById("confirmTitle").textContent = title;
      document.getElementById("confirmBody").textContent = bodyText;
      document.getElementById("btnConfirmOk").textContent = okLabel;
      document.getElementById("confirmModal").classList.add("open");
    });
  }
  document.getElementById("btnConfirmCancel").onclick = () => {
    document.getElementById("confirmModal").classList.remove("open");
    if (confirmResolver) { confirmResolver(false); confirmResolver = null; }
  };
  document.getElementById("btnConfirmOk").onclick = () => {
    document.getElementById("confirmModal").classList.remove("open");
    if (confirmResolver) { confirmResolver(true); confirmResolver = null; }
  };

  function openShortcutHelp(title, pairs) {
    document.getElementById("shortcutTitle").textContent = title;
    const list = document.getElementById("shortcutList");
    list.innerHTML = "";
    pairs.forEach(([k, desc]) => {
      const row = document.createElement("div");
      row.className = "row";
      row.style.justifyContent = "space-between";
      row.innerHTML = `<span class="boot-pill"></span><span style="color:var(--text-secondary)"></span>`;
      row.children[0].textContent = k;
      row.children[1].textContent = desc;
      list.appendChild(row);
    });
    document.getElementById("shortcutModal").classList.add("open");
  }
  document.getElementById("btnShortcutClose").onclick = () => document.getElementById("shortcutModal").classList.remove("open");

  // 关闭所有点击外部下拉菜单
  document.addEventListener("click", (e) => {
    if (!e.target.closest(".dropdown-wrap")) {
      document.querySelectorAll(".dropdown-menu").forEach(m => m.classList.remove("open"));
    }
  });

  // ==================== 主题、状态栏与全屏控制 ====================
  function effectiveDark(cfg) {
    if (cfg.theme === "light") return false;
    if (cfg.theme === "dark") return true;
    return state.systemTheme !== "light";
  }

  function updateRailTelemetry() {
    const scLed = document.getElementById("railLedSidecar");
    const scTxt = document.getElementById("railTxtSidecar");
    if (scLed && scTxt) {
      scLed.className = "led-dot " + (state.sidecarReady ? "live" : "warn");
      scTxt.textContent = state.sidecarReady ? "READY" : "OFF";
    }
    const ffLed = document.getElementById("railLedFfmpeg");
    const ffTxt = document.getElementById("railTxtFfmpeg");
    if (ffLed && ffTxt) {
      ffLed.className = "led-dot " + (state.ffmpegPath ? "live" : "warn");
      ffTxt.textContent = state.ffmpegPath ? "READY" : "MISS";
    }
    const pxLed = document.getElementById("railLedProxy");
    const pxTxt = document.getElementById("railTxtProxy");
    if (pxLed && pxTxt) {
      const mode = state.config?.proxy_mode || "system";
      const desc = String(state.proxyDesc || "");
      if (mode === "off") {
        pxLed.className = "led-dot";
        pxTxt.textContent = "DIRECT";
      } else if (mode === "manual") {
        pxLed.className = "led-dot live";
        pxTxt.textContent = "MANUAL";
      } else if (desc.includes("未检测") || desc.includes("直连")) {
        pxLed.className = "led-dot";
        pxTxt.textContent = "DIRECT";
      } else {
        pxLed.className = "led-dot live";
        pxTxt.textContent = "ACTIVE";
      }
    }
  }

  function applyVisualConfig(cfg) {
    const isDark = effectiveDark(cfg);
    document.body.classList.toggle("theme-light", !isDark);
    document.body.classList.toggle("mica-on", !!cfg.mica_effect);
    document.body.classList.toggle("reduce-motion", !!cfg.reduce_motion);
    document.getElementById("btnThemeQuick").textContent = isDark ? "☀" : "🌙";
    document.getElementById("btnThemeQuick").title = isDark ? "切换到浅色主题" : "切换到深色主题";
    const pair = ACCENTS.find(a => a[0] === cfg.accent_color) || ACCENTS[0];
    document.documentElement.style.setProperty("--accent", pair[1]);
    document.querySelectorAll(".swatch").forEach(s => s.classList.toggle("active", s.dataset.key === pair[0]));
    const dirLabel = folderNameOf(cfg.download_path) || cfg.download_path || "默认";
    const sr = document.getElementById("statusRight");
    sr.textContent = `${dirLabel} · v${state.version}`;
    sr.title = `当前下载目录：${cfg.download_path || ""}（点击打开）`;
    updateRailTelemetry();
    if (currentPageName() === "tools") requestAnimationFrame(() => drawRangeSlider());
  }

  document.getElementById("statusRight").onclick = () => {
    if (state.config.download_path) rpc("system.open", { target: state.config.download_path });
  };

  document.getElementById("btnThemeQuick").onclick = async () => {
    const isDark = effectiveDark(state.config);
    const nextTheme = isDark ? "light" : "dark";
    state.config.theme = nextTheme;
    document.getElementById("cfgTheme").value = nextTheme;
    await persistSettings(true);
  };

  function currentPageName() {
    const active = document.querySelector(".page.active");
    return active ? active.id.replace("page-", "") : "home";
  }

  function stopHomePreviewAudio() {
    const au = document.getElementById("previewAudio");
    if (au) { au.pause(); au.removeAttribute("src"); au.load(); }
  }

  function switchPage(target) {
    if (document.fullscreenElement) document.exitFullscreen?.().catch(() => {});
    if (target !== "home") {
      const pv = document.querySelector("#previewStage video");
      if (pv) pv.pause();
      stopHomePreviewAudio();
    }
    document.querySelectorAll(".nav-item").forEach(b => b.classList.toggle("active", b.dataset.page === target));
    document.querySelectorAll(".page").forEach(p => p.classList.toggle("active", p.id === `page-${target}`));
    if (target === "videos") loadVideoLibrary();
    if (target === "manga") loadMangaLibrary();
    if (target === "batch") checkBatchClipboardPrefill();
    if (target === "tasks" && document.getElementById("logDrawer").style.display !== "none") pollLogs();
  }

  const syncNativeFullscreen = () => {
    const active = !!(document.fullscreenElement || document.webkitFullscreenElement);
    document.body.classList.toggle("is-fullscreen", active);
    window.ipc.postMessage(JSON.stringify({ id: 0, cmd: "win.fullscreen", params: { fullscreen: active } }));
  };
  document.addEventListener("fullscreenchange", syncNativeFullscreen);
  document.addEventListener("webkitfullscreenchange", syncNativeFullscreen);

  document.getElementById("titlebar").addEventListener("mousedown", (e) => {
    if (!e.target.closest(".win-btn") && e.button === 0) {
      window.ipc.postMessage(JSON.stringify({ id: 0, cmd: "win.drag", params: {} }));
    }
  });
  document.getElementById("btnMin").onclick = () => window.ipc.postMessage(JSON.stringify({ id: 0, cmd: "win.minimize", params: {} }));
  document.getElementById("btnMax").onclick = () => window.ipc.postMessage(JSON.stringify({ id: 0, cmd: "win.maximize", params: {} }));
  document.getElementById("btnClose").onclick = () => window.ipc.postMessage(JSON.stringify({ id: 0, cmd: "win.close", params: {} }));
  document.querySelectorAll(".nav-item").forEach(btn => { btn.onclick = () => switchPage(btn.dataset.page); });

  // 原生文件拖放响应
  window.__vdlDragState = (on) => {
    document.getElementById("dropOverlay").classList.toggle("show", !!on);
  };
  window.__vdlOnFileDrop = async (paths) => {
    if (!Array.isArray(paths) || !paths.length) return;
    const pg = currentPageName();
    if (pg === "videos") {
      try {
        const r = await rpc("library.videos.add_files", { paths });
        toast(`已拖入导入 ${r.added} 个视频`);
        loadVideoLibrary();
      } catch (e) { toast(e.message); }
    } else if (pg === "manga") {
      let totalAdded = 0;
      for (const p of paths) {
        try {
          const r = await rpc("library.manga.add", { folder: p, library_root: false });
          totalAdded += (r.added || 0);
        } catch {}
      }
      toast(totalAdded ? `已导入 ${totalAdded} 本漫画` : "拖入的文件夹中未发现图片");
      loadMangaLibrary();
    } else if (pg === "tools") {
      const activeTool = document.querySelector("#toolTabs .seg-tab.active")?.dataset.tool;
      if (activeTool === "webp") {
        const webps = paths.filter(p => /\.webp$/i.test(p));
        if (!webps.length) return toast("请拖入 .webp 文件");
        state.webpQueue.push(...webps);
        renderWebpQueue();
        toast(`已添加 ${webps.length} 个 WebP 文件`);
      } else if (activeTool === "gif") {
        const mp4s = paths.filter(p => /\.mp4$/i.test(p));
        if (!mp4s.length) return toast("请拖入 .mp4 文件");
        state.gifQueue.push(...mp4s);
        renderGifQueue();
        toast(`已添加 ${mp4s.length} 个 MP4 文件`);
      } else if (activeTool === "frames") {
        const vid = paths.find(p => /\.(mp4|mkv|mov|webm|avi|flv|ts|m4v)$/i.test(p));
        if (!vid) return toast("请拖入视频文件");
        await loadFramesSourceVideo(vid);
      }
    }
  };

  // ==================== 1. 首页解析 & DASH伴音同步 & 禁漫在线预览 ====================
  async function doParse(textOverride) {
    const inp = document.getElementById("shareInput");
    const text = (textOverride ?? inp.value).trim();
    if (!text) return toast("请输入链接或分享文案");
    const st = document.getElementById("parseStatus");
    st.textContent = "正在解析...";
    const invokeOnce = () => rpc("parse.share", { text });
    try {
      let res = await invokeOnce();
      const emptyPlay = !res.info.play_url && !(res.info.image_urls || []).length && res.info.source !== "jmcomic";
      if (emptyPlay) {
        st.textContent = "首次返回为空，正在自动重试一次...";
        res = await invokeOnce();
      }
      state.currentInfo = res.info;
      state.previewOptions = res.preview_options || [];
      if (res.proxy_desc) { state.proxyDesc = res.proxy_desc; updateRailTelemetry(); }
      st.textContent = `解析成功 [${res.info.source}] · 用时 ${res.elapsed_ms} ms`;
      renderParseResult(res);
    } catch (e) {
      st.textContent = `解析失败：${e.message}`;
      toast(e.message);
    }
  }

  function splitTitleAndTags(raw) {
    const text = String(raw || "").trim();
    const tags = [];
    const seen = new Set();
    const cleaned = text.replace(/#\s*([^\s#]+)/g, (_, tag) => {
      const t = tag.trim();
      if (t && !seen.has(t)) { seen.add(t); tags.push("#" + t); }
      return "";
    }).replace(/[ \t]{2,}/g, " ").replace(/\n{3,}/g, "\n\n").trim();
    return { body: cleaned || text, tags };
  }

  /**
   * 消除原生 <video controls> 点击画面约 300ms 的双击判别延迟，同时屏蔽画面双击放大全屏：
   * 底部控制栏按钮在 Chromium Shadow DOM 内独立消费点击事件，
   * 冒泡到 video 的 click/dblclick 仅来自画面区域，preventDefault() 可阻断延时等待与双击全屏。
   */
  function bindInstantNativeVideoToggle(videoEl) {
    if (!videoEl || videoEl.dataset.instantClickBound === "1") return;
    videoEl.dataset.instantClickBound = "1";
    videoEl.addEventListener("click", (e) => {
      if (e.button !== 0 || e.defaultPrevented) return;
      if (!videoEl.currentSrc && !videoEl.src) return;
      e.preventDefault();
      if (videoEl.paused) videoEl.play().catch(() => {});
      else videoEl.pause();
    });
    videoEl.addEventListener("dblclick", (e) => {
      if (!videoEl.currentSrc && !videoEl.src) return;
      e.preventDefault();
    });
  }

  function bindDashAudioSync(videoEl, audioUrl) {
    const audioEl = document.getElementById("previewAudio");
    stopHomePreviewAudio();
    if (!audioUrl) return;
    audioEl.src = audioUrl;
    audioEl.volume = videoEl.muted ? 0 : videoEl.volume;
    audioEl.playbackRate = videoEl.playbackRate;

    const syncPos = () => {
      if (Math.abs((audioEl.currentTime || 0) - (videoEl.currentTime || 0)) > 0.22) {
        audioEl.currentTime = videoEl.currentTime || 0;
      }
    };
    videoEl.onplay = () => { syncPos(); audioEl.play().catch(() => {}); };
    videoEl.onpause = () => audioEl.pause();
    videoEl.onseeking = () => { audioEl.currentTime = videoEl.currentTime || 0; };
    videoEl.onseeked = () => {
      audioEl.currentTime = videoEl.currentTime || 0;
      if (!videoEl.paused && audioEl.paused) audioEl.play().catch(() => {});
    };
    videoEl.onratechange = () => { audioEl.playbackRate = videoEl.playbackRate; };
    videoEl.onvolumechange = () => { audioEl.muted = videoEl.muted; audioEl.volume = videoEl.volume; };
    videoEl.onwaiting = () => audioEl.pause();
    videoEl.onplaying = () => { syncPos(); if (!videoEl.paused) audioEl.play().catch(() => {}); };
    videoEl.ontimeupdate = () => {
      if (!videoEl.paused && audioEl.paused && audioEl.readyState >= 2) {
        syncPos();
        audioEl.play().catch(() => {});
      } else if (!videoEl.paused && Math.abs((audioEl.currentTime || 0) - (videoEl.currentTime || 0)) > 0.35) {
        audioEl.currentTime = videoEl.currentTime || 0;
      }
    };
  }

  function loadHomePreviewVideo(videoEl, previewInfo, posterUrl) {
    if (!previewInfo) return;
    const hintBar = document.getElementById("previewHintBar");
    const baseSrc = previewInfo.preview_url || "";
    const baseHints = [];
    if (previewInfo.downgraded_from) {
      baseHints.push(`流畅预览：${previewInfo.label}（点下载仍保存 ${previewInfo.downgraded_from}）`);
    }
    if (previewInfo.audio_preview_url) {
      baseHints.push("已开启音视频双轨同步预览");
    }

    const renderHintBar = (msg, withRetry = false) => {
      if (!msg && !baseHints.length) {
        hintBar.style.display = "none";
        hintBar.innerHTML = "";
        return;
      }
      hintBar.innerHTML = "";
      const span = document.createElement("span");
      span.textContent = msg || baseHints.join(" · ");
      hintBar.appendChild(span);
      if (withRetry) {
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "btn btn-sm";
        btn.style.marginLeft = "8px";
        btn.textContent = "重试预览";
        btn.onclick = () => attachStream(true);
        hintBar.appendChild(btn);
      }
      hintBar.style.display = "block";
    };

    let autoRetried = false;
    const attachStream = (manual = false) => {
      if (manual) autoRetried = false;
      const sep = baseSrc.includes("?") ? "&" : "?";
      videoEl.src = manual || autoRetried ? `${baseSrc}${sep}t=${Date.now()}` : baseSrc;
      if (posterUrl) videoEl.poster = posterUrl;
      bindDashAudioSync(videoEl, previewInfo.audio_preview_url || "");
      renderHintBar(manual ? "正在重新连接预览流…" : "", false);
      if (manual) videoEl.load();
    };

    videoEl.onloadedmetadata = () => renderHintBar("", false);
    videoEl.onerror = () => {
      if (!baseSrc) return;
      if (!autoRetried) {
        autoRetried = true;
        renderHintBar("预览流连接波动，正在自动重连…", false);
        setTimeout(() => attachStream(false), 450);
      } else {
        const code = videoEl.error ? `代码 ${videoEl.error.code}` : "网络/超时";
        renderHintBar(`预览加载失败（${code}，可直接下载或检查左侧代理状态）`, true);
      }
    };

    attachStream(false);
  }

  function renderParseResult(res) {
    const info = res.info;
    const sb = document.getElementById("homeStandby");
    if (sb) sb.style.display = "none";
    document.getElementById("resultPanel").style.display = "block";
    const { body, tags } = splitTitleAndTags(info.title || info.aweme_id || "未命名作品");
    const titleEl = document.getElementById("resTitle");
    const toggleTitleBtn = document.getElementById("btnToggleTitle");
    titleEl.textContent = body;
    titleEl.classList.add("clamped");
    toggleTitleBtn.textContent = "展开全文 ▾";
    toggleTitleBtn.style.display = "none";
    requestAnimationFrame(() => {
      const overflowed = titleEl.scrollHeight > titleEl.clientHeight + 2;
      toggleTitleBtn.style.display = overflowed ? "inline-block" : "none";
    });
    toggleTitleBtn.onclick = () => {
      const collapsed = titleEl.classList.toggle("clamped");
      toggleTitleBtn.textContent = collapsed ? "展开全文 ▾" : "收起 ▴";
    };

    const isJm = info.source === "jmcomic";
    const authorTail = (!isJm && info.music_title) ? ` · 🎵 ${info.music_title}` : "";
    document.getElementById("resAuthor").textContent = `@${info.author || "未知作者"} · ID ${info.aweme_id || "-"}${authorTail}`;
    document.getElementById("statDigg").textContent = fmtCount(info.digg_count);
    document.getElementById("statComment").textContent = fmtCount(info.comment_count);
    document.getElementById("statThird").textContent = fmtCount(info.share_count);
    document.getElementById("statThirdLbl").textContent = info.source === "youtube" ? "观看" : (isJm ? "浏览" : "分享");

    const allTags = [...tags];
    if (isJm && info.music_title) {
      info.music_title.split("/").map(s => s.trim()).filter(Boolean).forEach(t => {
        if (!allTags.includes(t)) allTags.push(t);
      });
    }

    const chips = document.getElementById("resChips");
    const hasLive = (info.image_live_url_groups || []).some(g => g && g.length);
    let tagsExpanded = false;
    const renderChips = () => {
      chips.innerHTML = "";
      const addChip = (txt, cls = "") => {
        const s = document.createElement("span");
        s.className = "chip " + cls;
        s.textContent = txt;
        chips.appendChild(s);
        return s;
      };
      addChip(sourceLabel(info.source));
      addChip(isJm ? `禁漫本子 ${(info.extra?.pages || "?")}P` : (info.is_image ? `图集 ${info.image_urls.length}P` : "视频"));
      const durTxt = fmtDuration(info.duration);
      if (durTxt) addChip(durTxt);
      if (hasLive) addChip("含 Live 动图", "ok");

      const visibleTags = tagsExpanded ? allTags : allTags.slice(0, 3);
      visibleTags.forEach(t => addChip(t));
      if (allTags.length > 3) {
        const more = document.createElement("button");
        more.type = "button";
        more.className = "chip chip-toggle";
        more.textContent = tagsExpanded ? "收起标签 ▴" : `+${allTags.length - 3} 个标签 ▾`;
        more.onclick = () => { tagsExpanded = !tagsExpanded; renderChips(); };
        chips.appendChild(more);
      }
    };
    renderChips();
    document.getElementById("liveGifRow").style.display = hasLive ? "block" : "none";
    document.getElementById("btnAuthorBatch").style.display = (info.source === "douyin" && info.sec_uid) ? "inline-block" : "none";

    const sel = document.getElementById("qualitySelect");
    const fpsBadge = document.getElementById("qualityFpsBadge");
    sel.innerHTML = "";
    const opts = res.preview_options || [];
    opts.forEach((o, i) => {
      const op = document.createElement("option");
      op.value = i;
      const sz = (info.quality_sizes && info.quality_sizes[o.url]) ? ` · ${fmtBytes(info.quality_sizes[o.url])}` : "";
      op.textContent = o.label + sz;
      sel.appendChild(op);
    });
    document.getElementById("qualityRow").style.display = opts.length ? "block" : "none";
    document.getElementById("soloDownloadRow").style.display = opts.length ? "none" : "block";
    if (opts.length) setFpsBadge(fpsBadge, opts[0].label);
    else fpsBadge.style.display = "none";

    const stage = document.getElementById("previewStage");
    const thumbs = document.getElementById("galleryThumbs");
    const hintBar = document.getElementById("previewHintBar");
    const jmBar = document.getElementById("jmPreviewBar");
    stage.innerHTML = "";
    thumbs.innerHTML = "";
    thumbs.style.display = "none";
    hintBar.style.display = "none";
    stopHomePreviewAudio();

    // 重置禁漫与预览循环状态
    state.jmSessionId = "";
    document.getElementById("jmChapterSel").style.display = "none";
    document.getElementById("jmPageNav").style.display = "none";
    document.getElementById("btnPreviewLoop").style.display = "none";
    jmBar.style.display = info.source === "jmcomic" ? "block" : "none";

    const setStageNote = (text) => {
      stage.innerHTML = "";
      const d = document.createElement("div");
      d.className = "stage-empty-note";
      d.textContent = text;
      stage.appendChild(d);
    };
    const showStageImage = (src, fallbackText) => {
      stage.innerHTML = "";
      const img = document.createElement("img");
      img.src = src;
      img.onerror = () => setStageNote(fallbackText || "封面暂时无法加载（可直接在线预览或下载）");
      stage.appendChild(img);
    };

    if (info.is_image && res.image_proxies?.length) {
      showStageImage(res.image_proxies[0], "图片加载失败");
      if (res.image_proxies.length > 1) {
        thumbs.style.display = "flex";
        res.image_proxies.forEach((pu, idx) => {
          const t = document.createElement("img");
          t.className = "gallery-thumb" + (idx === 0 ? " active" : "");
          t.src = pu;
          t.onclick = () => {
            showStageImage(pu, "图片加载失败");
            thumbs.querySelectorAll(".gallery-thumb").forEach(x => x.classList.toggle("active", x === t));
          };
          thumbs.appendChild(t);
        });
      }
    } else if (opts.length) {
      const video = document.createElement("video");
      video.controls = true;
      video.preload = "metadata";
      video.loop = !!state.videoLoop;
      bindInstantNativeVideoToggle(video);
      stage.appendChild(video);
      document.getElementById("btnPreviewLoop").style.display = "inline-block";
      applyVideoLoopUi();
      loadHomePreviewVideo(video, res.recommended_preview || opts[0], res.cover_proxy);
      sel.onchange = async () => {
        const idx = Number(sel.value);
        const raw = opts[idx];
        if (raw) setFpsBadge(fpsBadge, raw.label);
        try {
          const rec = await rpc("preview.select", { info, quality_index: idx });
          loadHomePreviewVideo(video, rec, res.cover_proxy);
        } catch {
          if (raw) loadHomePreviewVideo(video, raw, res.cover_proxy);
        }
      };
    } else if (res.cover_proxy) {
      showStageImage(res.cover_proxy, isJm ? "暂无本子封面（可直接点下方「在线预览本子」或「立即下载」）" : "封面加载失败");
    } else if (isJm && (info.cover_url || "").startsWith("jmcover://")) {
      setStageNote("正在拉取本子封面…");
      const reqId = info.aweme_id;
      rpc("preview.jm_cover", { cover_url: info.cover_url }).then(r => {
        if (!state.currentInfo || state.currentInfo.aweme_id !== reqId || state.jmSessionId) return;
        if (r?.cover_proxy) {
          showStageImage(r.cover_proxy, "暂无本子封面（可直接点下方「在线预览本子」或「立即下载」）");
        } else {
          setStageNote("暂无本子封面（可直接点下方「在线预览本子」或「立即下载」）");
        }
      }).catch(() => {
        if (state.currentInfo?.aweme_id === reqId && !state.jmSessionId) {
          setStageNote("暂无本子封面（可直接点下方「在线预览本子」或「立即下载」）");
        }
      });
    } else {
      setStageNote("暂无可视化预览（可直接下载）");
    }
    const copyUrlBtn = document.getElementById("btnCopyUrl");
    if (copyUrlBtn) copyUrlBtn.textContent = isJm ? "复制车号" : "复制直链";
  }

  // 禁漫在线逐话逐页预览
  async function loadJmPreviewPage(chapterIdx, pageIdx) {
    if (!state.jmSessionId) return;
    document.getElementById("jmPageBadge").textContent = "加载中...";
    try {
      const r = await rpc("preview.jm_page", {
        session_id: state.jmSessionId,
        chapter: chapterIdx,
        page: pageIdx
      });
      state.jmChapterIdx = r.chapter;
      state.jmPageIdx = r.page;
      state.jmPageCount = r.page_count || 1;
      const stage = document.getElementById("previewStage");
      stage.innerHTML = "";
      const img = document.createElement("img");
      img.src = r.image_url;
      stage.appendChild(img);
      document.getElementById("jmChapterSel").value = String(state.jmChapterIdx);
      document.getElementById("jmPageBadge").textContent = `${state.jmPageIdx + 1} / ${state.jmPageCount}`;
    } catch (e) {
      toast(e.message);
    }
  }
  document.getElementById("btnJmOpenPreview").onclick = async () => {
    if (!state.currentInfo) return;
    const btn = document.getElementById("btnJmOpenPreview");
    btn.disabled = true;
    btn.textContent = "打开中...";
    try {
      const r = await rpc("preview.jm_open", { spec: state.currentInfo.play_url || state.currentInfo.aweme_id });
      state.jmSessionId = r.session_id;
      state.jmChapters = r.chapters || [];
      const chSel = document.getElementById("jmChapterSel");
      chSel.innerHTML = "";
      state.jmChapters.forEach(c => {
        const op = document.createElement("option");
        op.value = String(c.index);
        op.textContent = c.title || `第 ${c.index + 1} 话`;
        chSel.appendChild(op);
      });
      chSel.style.display = state.jmChapters.length > 1 ? "inline-block" : "none";
      document.getElementById("jmPageNav").style.display = "flex";
      await loadJmPreviewPage(0, 0);
    } catch (e) {
      toast(e.message);
    } finally {
      btn.disabled = false;
      btn.textContent = "在线预览本子";
    }
  };
  document.getElementById("jmChapterSel").onchange = (e) => loadJmPreviewPage(Number(e.target.value), 0);
  document.getElementById("btnJmPrevPg").onclick = () => {
    if (state.jmPageIdx > 0) loadJmPreviewPage(state.jmChapterIdx, state.jmPageIdx - 1);
  };
  document.getElementById("btnJmNextPg").onclick = () => {
    if (state.jmPageIdx + 1 < state.jmPageCount) loadJmPreviewPage(state.jmChapterIdx, state.jmPageIdx + 1);
  };
  document.getElementById("btnJmPrevCh").onclick = () => {
    if (state.jmChapterIdx > 0) loadJmPreviewPage(state.jmChapterIdx - 1, 0);
  };
  document.getElementById("btnJmNextCh").onclick = () => {
    if (state.jmChapterIdx + 1 < state.jmChapters.length) loadJmPreviewPage(state.jmChapterIdx + 1, 0);
  };

  document.getElementById("btnParse").onclick = () => doParse();
  document.getElementById("btnClearInput").onclick = () => {
    document.getElementById("shareInput").value = "";
    document.getElementById("parseStatus").textContent = "就绪 — 等待输入媒体分享文本或直链";
    document.getElementById("resultPanel").style.display = "none";
    const sb = document.getElementById("homeStandby");
    if (sb) sb.style.display = "block";
    stopHomePreviewAudio();
  };
  document.getElementById("shareInput").addEventListener("keydown", (e) => { if (e.key === "Enter") doParse(); });
  document.getElementById("btnPasteParse").onclick = async () => {
    const clip = (await readClipboardSafe()).trim();
    if (!clip) return toast("剪贴板为空或读取失败，请直接 Ctrl+V 粘贴");
    document.getElementById("shareInput").value = clip;
    doParse(clip);
  };

  (() => {
    const bar = document.getElementById("clipSniffBar");
    if (!bar) return;
    bar.addEventListener("mouseenter", () => {
      clearTimeout(state.clipSniffTimer);
      state.clipSniffTimer = null;
    });
    bar.addEventListener("mouseleave", () => {
      if (bar.classList.contains("show")) armClipSniffTimer();
    });
    const dismiss = () => {
      const p = state.clipSniffPayload;
      if (p) suppressSelfCopy(p.raw_text || p.target, p.dedup_key || "");
      hideClipSniffBar();
    };
    document.getElementById("btnClipSniffClose").onclick = dismiss;
    document.getElementById("btnClipSniffIgnore").onclick = dismiss;
    document.getElementById("btnClipSniffParse").onclick = () => {
      const p = state.clipSniffPayload;
      hideClipSniffBar();
      if (!p) return;
      const raw = p.raw_text || p.target;
      switchPage("home");
      document.getElementById("shareInput").value = raw;
      doParse(raw);
    };
    document.getElementById("btnClipSniffBatch").onclick = () => {
      const p = state.clipSniffPayload;
      hideClipSniffBar();
      if (!p) return;
      state.lastBatchClipSeen = p.target;
      switchPage("batch");
      document.getElementById("batchUserInput").value = p.target;
    };
  })();

  const triggerDownload = async () => {
    if (!state.currentInfo) return;
    const idx = Number(document.getElementById("qualitySelect").value || 0);
    const live_as_gif = document.getElementById("chkLiveGif").checked;
    try {
      const res = await rpc("download.enqueue", { info: state.currentInfo, quality_index: idx, live_as_gif });
      toast(state.currentInfo.source === "jmcomic" ? "已加入禁漫异步下载队列" : `已加入下载队列 (${res.tasks.length} 项)`);
    } catch (e) { toast(e.message); }
  };
  document.getElementById("btnDownloadNow").onclick = triggerDownload;
  document.getElementById("btnDownloadSolo").onclick = triggerDownload;

  window.__vdlOnPlayerDownload = async (uri) => {
    const isHomePreview = (state.previewOptions || []).some(o => o.preview_url === uri);
    const homeActive = currentPageName() === "home";
    if ((isHomePreview || homeActive) && state.currentInfo) {
      await triggerDownload();
      return;
    }
    const curLocal = state.playingIdx >= 0 ? state.filteredVideos[state.playingIdx] : null;
    if (curLocal?.entry?.path) {
      try {
        await rpc("download.copy_file", { path: curLocal.entry.path });
        toast("该视频已在本地库，已复制文件到剪贴板");
      } catch (e) { toast(e.message); }
      return;
    }
    toast("请先解析视频或选中本地视频后再下载");
  };

  document.getElementById("btnCopyTitle").onclick = async () => {
    if (!state.currentInfo) return;
    const t = document.getElementById("resTitle").textContent || state.currentInfo.title || "";
    if (!t) return;
    suppressSelfCopy(t);
    await navigator.clipboard.writeText(t);
    toast("已复制标题");
  };
  document.getElementById("btnDownloadCover").onclick = async () => {
    if (!state.currentInfo) return;
    try { await rpc("download.enqueue_cover", { info: state.currentInfo }); toast("封面已入队下载"); }
    catch (e) { toast(e.message); }
  };
  document.getElementById("btnCopyUrl").onclick = async () => {
    if (!state.currentInfo?.play_url) return toast("当前作品没有直链");
    const isJm = state.currentInfo.source === "jmcomic";
    const copyVal = (isJm && state.currentInfo.aweme_id) ? `JM${state.currentInfo.aweme_id}` : state.currentInfo.play_url;
    suppressSelfCopy(copyVal);
    await navigator.clipboard.writeText(copyVal);
    toast(isJm ? `已复制禁漫车号：${copyVal}` : "已复制直链地址");
  };
  document.getElementById("btnAuthorBatch").onclick = () => {
    if (!state.currentInfo?.sec_uid) return;
    document.getElementById("batchUserInput").value = `https://www.douyin.com/user/${state.currentInfo.sec_uid}`;
    switchPage("batch");
    document.getElementById("btnBatchFetch").click();
  };

  // ==================== 2. 批量抓拍 (7 列 + 剪贴板感应) ====================
  document.querySelectorAll("#batchModeTabs .seg-tab").forEach(btn => {
    btn.onclick = () => {
      const m = btn.dataset.mode;
      document.querySelectorAll("#batchModeTabs .seg-tab").forEach(b => b.classList.toggle("active", b === btn));
      document.getElementById("batchUserPane").style.display = m === "user" ? "block" : "none";
      document.getElementById("batchLinksPane").style.display = m === "links" ? "block" : "none";
    };
  });

  async function checkBatchClipboardPrefill() {
    const inp = document.getElementById("batchUserInput");
    if (inp.value.trim()) return;
    const clip = (await readClipboardSafe()).trim();
    if (clip && clip !== state.lastBatchClipSeen && /https?:\/\/|douyin\.com|iesdouyin/i.test(clip)) {
      state.lastBatchClipSeen = clip;
      inp.value = clip;
      toast("已自动识别并填入剪贴板中的主页链接");
    }
  }

  document.getElementById("btnBatchPaste").onclick = async () => {
    const clip = (await readClipboardSafe()).trim();
    if (clip) document.getElementById("batchUserInput").value = clip;
    else toast("剪贴板为空或读取失败");
  };

  function updateBatchSelCount() {
    const dedup = document.getElementById("chkBatchDedup").checked;
    const cnt = state.batchItems.filter(x => x.checked && !(dedup && x.downloaded)).length;
    document.getElementById("batchSelCount").textContent = `已选 ${cnt} / ${state.batchItems.length} 项`;
  }

  function renderBatchList() {
    const wrap = document.getElementById("batchTableWrap");
    const empty = document.getElementById("batchEmptyState");
    const tbody = document.getElementById("batchTableBody");
    const dedup = document.getElementById("chkBatchDedup").checked;
    if (!state.batchItems.length) {
      wrap.style.display = "none";
      empty.style.display = "block";
      updateBatchSelCount();
      return;
    }
    wrap.style.display = "block";
    empty.style.display = "none";
    tbody.innerHTML = "";
    state.batchItems.forEach((row, idx) => {
      const tr = document.createElement("tr");
      const disabled = dedup && row.downloaded;
      const typeTxt = row.info.is_image ? `图集 ${row.info.image_urls?.length || 0}P` : "视频";
      const durTxt = fmtDuration(row.info.duration) || "-";
      const qRaw = row.downloaded ? "已下载" : (row.info.quality || "-");
      const fps = parseFpsFromLabel(qRaw);
      const qHtmlFps = fps ? `<span class="fps-pill ${fps >= 50 ? "fps-high" : (fps >= 25 ? "fps-mid" : "fps-low")}">${fps}fps</span>` : "";

      tr.innerHTML = `<td><input type="checkbox" class="bchk" data-idx="${idx}" ${row.checked && !disabled ? "checked" : ""} ${disabled ? "disabled" : ""} /></td><td class="c-title"></td><td class="c-type"></td><td class="c-dur mono"></td><td class="c-qual"></td><td class="c-digg mono"></td><td class="c-comm mono"></td>`;
      tr.querySelector(".c-title").textContent = row.info.title || row.info.aweme_id || "-";
      tr.querySelector(".c-title").title = row.info.title || "";
      tr.querySelector(".c-type").textContent = row.downloaded ? `${typeTxt} · 已下` : typeTxt;
      tr.querySelector(".c-dur").textContent = durTxt;
      const qualTd = tr.querySelector(".c-qual");
      const qSpan = document.createElement("span");
      qSpan.textContent = fps ? qRaw.replace(new RegExp(`\\s*·?\\s*${fps}fps`, "i"), "") + " " : qRaw;
      qualTd.appendChild(qSpan);
      if (qHtmlFps) qualTd.insertAdjacentHTML("beforeend", qHtmlFps);
      tr.querySelector(".c-digg").textContent = fmtCount(row.info.digg_count);
      tr.querySelector(".c-comm").textContent = fmtCount(row.info.comment_count);

      const chk = tr.querySelector(".bchk");
      chk.onchange = (e) => { row.checked = e.target.checked; updateBatchSelCount(); };
      tr.onclick = (e) => {
        if (e.target === chk || disabled) return;
        chk.checked = !chk.checked;
        row.checked = chk.checked;
        updateBatchSelCount();
      };
      tbody.appendChild(tr);
    });
    updateBatchSelCount();
  }

  async function fetchBatchPage(cursor) {
    const st = document.getElementById("batchUserStatus");
    st.textContent = "正在通过 Edge/签名引擎抓取主页作品（首次启动稍慢）...";
    try {
      const r = await rpc("batch.fetch_posts", { sec_uid: state.batchSecUid, max_cursor: cursor });
      const rows = (r.items || []).map(x => ({ info: x.info, downloaded: x.downloaded, checked: !x.downloaded }));
      state.batchItems = cursor === 0 ? rows : state.batchItems.concat(rows);
      state.batchNickname = r.nickname || state.batchNickname || "";
      state.batchCursor = r.next_cursor || 0;
      state.batchHasMore = !!r.has_more;
      document.getElementById("btnBatchMore").style.display = state.batchHasMore ? "inline-block" : "none";
      st.textContent = `作者「${r.nickname || "-"}」已加载 ${state.batchItems.length} 个作品` + (r.limited ? "（疑似未登录受限，仅首屏）" : "");
      renderBatchList();
    } catch (e) {
      st.textContent = `抓拍失败：${e.message}`;
      toast(e.message);
    }
  }

  document.getElementById("btnBatchFetch").onclick = async () => {
    const raw = document.getElementById("batchUserInput").value.trim();
    if (!raw) return toast("请输入作者主页链接");
    try {
      const r = await rpc("batch.resolve_user", { text: raw });
      state.batchSecUid = r.sec_uid;
      state.batchNickname = "";
      await fetchBatchPage(0);
    } catch (e) {
      document.getElementById("batchUserStatus").textContent = e.message;
      toast(e.message);
    }
  };
  document.getElementById("btnBatchMore").onclick = () => fetchBatchPage(state.batchCursor);
  document.getElementById("chkBatchDedup").onchange = renderBatchList;
  document.getElementById("btnBatchAll").onclick = () => { state.batchItems.forEach(x => { if (!x.downloaded) x.checked = true; }); renderBatchList(); };
  document.getElementById("btnBatchNone").onclick = () => { state.batchItems.forEach(x => { x.checked = false; }); renderBatchList(); };
  document.getElementById("btnBatchDownloadSel").onclick = async () => {
    const dedup = document.getElementById("chkBatchDedup").checked;
    const picked = state.batchItems.filter(x => x.checked && !(dedup && x.downloaded));
    if (!picked.length) return toast("未选中可下载项");
    for (const row of picked) {
      await rpc("download.enqueue", {
        info: row.info,
        quality_index: 0,
        is_batch: true,
        batch_author: state.batchNickname || row.info.author || "",
      }).catch(() => {});
    }
    toast(`已批量入队 ${picked.length} 项`);
  };
  document.getElementById("btnBatchLogin").onclick = async () => {
    toast("正在打开 Edge 登录抖音，扫码后请等待窗口自动保存...");
    try { const r = await rpc("settings.login_site", { platform: "douyin" }); toast(r.message); }
    catch (e) { toast(e.message); }
  };

  document.getElementById("btnBatchRunLinks").onclick = async () => {
    const lines = document.getElementById("batchInput").value.split(/\r?\n/).map(s => s.trim()).filter(Boolean);
    if (!lines.length) return toast("请输入至少一条链接");
    const logEl = document.getElementById("batchLinksLog");
    logEl.textContent = `并发解析 ${lines.length} 条链接...`;
    let ok = 0, fail = 0;
    await Promise.all(lines.map(async (line) => {
      try {
        const r = await rpc("parse.share", { text: line });
        await rpc("download.enqueue", { info: r.info, quality_index: 0 });
        ok++;
      } catch { fail++; }
    }));
    logEl.textContent = `完成：成功入队 ${ok} 条，失败 ${fail} 条`;
    toast(`批量入队完成 (${ok}/${lines.length})`);
  };

  // ==================== 3. 下载任务（阅读漫画直达 + 应用内确认删源文件） ====================
  let renderQueued = false;
  function onTaskUpdateEvent(t) {
    if (!t || state.removedTaskIds.has(t.task_id)) return;
    const idx = state.tasks.findIndex(x => x.task_id === t.task_id);
    if (idx >= 0) state.tasks[idx] = t;
    else state.tasks.unshift(t);
    if (t.status === "已完成" && !state.completedToastSeen.has(t.task_id)) {
      state.completedToastSeen.add(t.task_id);
      if (state.config.auto_copy_file && /\.(mp4|mkv|webm|mov|gif)$/i.test(t.save_path || "")) {
        toast(`下载完成并已复制到剪贴板：${t.name}`);
      }
    }
    if (!renderQueued) {
      renderQueued = true;
      requestAnimationFrame(() => { renderQueued = false; renderTasks(); });
    }
  }

  document.querySelectorAll("#taskFilterTabs .seg-tab").forEach(btn => {
    btn.onclick = () => {
      state.taskFilter = btn.dataset.filter;
      document.querySelectorAll("#taskFilterTabs .seg-tab").forEach(b => b.classList.toggle("active", b === btn));
      renderTasks();
    };
  });

  async function openComicFromTask(t) {
    const isJm = (t.url || "").startsWith("jmcomic://");
    const targetFolder = isJm ? t.save_path : parentDirOf(t.save_path);
    if (!targetFolder) return toast("未找到漫画文件夹路径");
    try {
      const r = await rpc("library.manga.add", { folder: targetFolder, library_root: false, title: isJm ? t.name : "" });
      const openDir = r.first_folder || targetFolder;
      switchPage("manga");
      await loadMangaLibrary();
      await openMangaByFolder(openDir);
    } catch (e) { toast(e.message); }
  }

  function buildTaskActionButtons(ops, t, isJm, isImgGallery) {
    ops.innerHTML = "";
    const addOp = (label, fn, cls = "") => {
      const b = document.createElement("button");
      b.type = "button";
      b.className = "btn btn-sm " + cls;
      b.textContent = label;
      b.onclick = fn;
      ops.appendChild(b);
      return b;
    };
    if (["等待中", "下载中", "合并中"].includes(t.status)) {
      const btnCancel = addOp("取消", async () => {
        btnCancel.disabled = true;
        btnCancel.textContent = "取消中…";
        try {
          await rpc("download.cancel", { task_id: t.task_id });
        } catch (e) {
          btnCancel.disabled = false;
          btnCancel.textContent = "取消";
          toast(e.message);
        }
      });
    }
    if (["失败", "已取消"].includes(t.status)) {
      addOp("重试", () => rpc("download.retry", { task_id: t.task_id }).catch(e => toast(e.message)));
    }
    if (t.status === "已完成") {
      if ((isJm || isImgGallery) && t.save_path) {
        addOp("阅读漫画", () => openComicFromTask(t), "btn-primary");
      } else {
        addOp("复制文件", () => rpc("download.copy_file", { path: t.save_path }).then(() => toast("文件已入剪贴板")).catch(e => toast(e.message)));
      }
      addOp("打开目录", () => rpc("system.open", { target: t.save_path, select: true }));
      addOp("删源文件", async () => {
        const confirmDesc = (isJm || isImgGallery)
          ? `确定彻底删除本地文件夹及全部图片，并同步清理书架记录吗？（此操作不可撤销）\n${t.save_path}`
          : `确定删除本地文件及关联封面吗？（此操作不可撤销）\n${t.save_path}`;
        const ok = await openConfirm("删除磁盘源文件", confirmDesc, "删除源文件");
        if (!ok) return;
        try {
          if (isJm || isImgGallery) releaseMangaReaderIfOpen(t.save_path);
          await rpc("download.delete_file", { task_id: t.task_id, path: t.save_path });
          state.removedTaskIds.add(t.task_id);
          state.tasks = state.tasks.filter(x => x.task_id !== t.task_id);
          renderTasks();
          toast((isJm || isImgGallery) ? "已从磁盘删除本子目录及关联记录" : "已从磁盘删除源文件");
        } catch (e) { toast(e.message); }
      }, "btn-danger");
    }
    const btnRemove = addOp("移除", () => {
      state.removedTaskIds.add(t.task_id);
      state.tasks = state.tasks.filter(x => x.task_id !== t.task_id);
      renderTasks();
      rpc("download.remove", { task_id: t.task_id }).catch(() => {});
    });
    btnRemove.title = "仅从下载任务列表移除记录（不删除已下载源文件）";
  }

  function patchTaskRow(row, t) {
    const pct = t.total > 0 ? Math.min(100, Math.round((t.downloaded * 100) / t.total)) : (t.status === "已完成" ? 100 : 0);
    const isDone = t.status === "已完成";
    const isErr = ["失败", "已取消"].includes(t.status);
    const isRun = ["等待中", "下载中", "合并中"].includes(t.status);
    row.className = "task-row " + (isDone ? "is-done" : (isErr ? "is-err" : (isRun ? "is-run" : "")));
    const pillTag = isDone ? "DONE" : (t.status === "失败" ? "FAIL" : (t.status === "已取消" ? "VOID" : "RUN"));
    row.querySelector(".task-pill").textContent = pillTag;
    row.querySelector(".task-title-txt").textContent = `${t.name} [${t.quality || "-"}]`;
    const isJm = (t.url || "").startsWith("jmcomic://");
    const progressUnit = isJm && t.total > 0 ? `${t.downloaded}/${t.total} 页` : `${fmtBytes(t.downloaded)} / ${fmtBytes(t.total)}`;
    const speedText = t.speed > 0 ? ` · ${fmtBytes(t.speed)}/s` : "";
    const errText = t.error ? ` · ${t.error}` : "";
    row.querySelector(".task-sub").textContent = `${t.status} · ${pct}% (${progressUnit})${speedText}${errText}`;
    row.querySelector(".progress-fill").style.width = `${pct}%`;

    const isImgGallery = /\.(jpg|jpeg|png|webp|gif)$/i.test(t.save_path || "") && !String(t.quality).includes("封面");
    const btnSig = `${t.status}|${isJm ? 1 : 0}|${isImgGallery ? 1 : 0}|${t.save_path ? 1 : 0}`;
    if (row.dataset.btnSig !== btnSig) {
      row.dataset.btnSig = btnSig;
      buildTaskActionButtons(row.querySelector(".row"), t, isJm, isImgGallery);
    }
  }

  function renderTasks() {
    const activeCount = state.tasks.filter(t => ["等待中", "下载中", "合并中"].includes(t.status)).length;
    const badge = document.getElementById("taskBadge");
    badge.style.display = activeCount > 0 ? "inline-block" : "none";
    badge.textContent = activeCount;
    document.getElementById("statusLeft").textContent = activeCount > 0 ? `正在下载 ${activeCount} 个任务` : "就绪";
    const stLed = document.getElementById("statusLed");
    if (stLed) stLed.className = "led-dot " + (activeCount > 0 ? "live" : "live");

    const listEl = document.getElementById("taskList");
    const filtered = state.tasks.filter(t => {
      if (state.taskFilter === "active") return ["等待中", "下载中", "合并中"].includes(t.status);
      if (state.taskFilter === "done") return t.status === "已完成";
      if (state.taskFilter === "failed") return ["失败", "已取消"].includes(t.status);
      return true;
    });
    if (!filtered.length) {
      listEl.innerHTML = `<div class="empty-state"><svg class="empty-ico" viewBox="0 0 40 40" fill="none" stroke="currentColor" stroke-width="1.4"><path d="M20 7v17M13 18l7 7 7-7"/><rect x="6" y="27" width="28" height="6" rx="1.5"/></svg><div>当前筛选下暂无任务</div></div>`;
      return;
    }

    // Keyed 复用行节点：下载中高频刷新进度时绝不销毁按钮 DOM，防止吞掉“取消/移除”点击
    const existingById = new Map();
    Array.from(listEl.children).forEach(el => {
      const tid = el.dataset?.taskId;
      if (tid) existingById.set(tid, el);
      else el.remove();
    });
    const keepIds = new Set(filtered.map(t => t.task_id));
    existingById.forEach((el, tid) => {
      if (!keepIds.has(tid)) el.remove();
    });

    filtered.forEach((t, idx) => {
      let row = existingById.get(t.task_id);
      if (!row) {
        row = document.createElement("div");
        row.dataset.taskId = t.task_id;
        row.innerHTML = `<div style="min-width:0"><div class="task-name"><span class="task-pill"></span><span class="task-title-txt"></span></div><div class="task-sub"></div><div class="progress-track"><div class="progress-fill" style="width:0%"></div></div></div><div class="row"></div>`;
      }
      patchTaskRow(row, t);
      const currentAtIdx = listEl.children[idx];
      if (currentAtIdx !== row) {
        listEl.insertBefore(row, currentAtIdx || null);
      }
    });
  }

  document.getElementById("btnRetryAllFailed").onclick = async () => { const r = await rpc("download.retry_failed"); toast(`已重试 ${r.retried} 个失败任务`); };
  document.getElementById("btnClearFinished").onclick = async () => {
    const finTasks = state.tasks.filter(t => ["已完成", "已取消"].includes(t.status));
    if (!finTasks.length) return toast("暂无已结束任务");
    const ok = await openConfirm("清理已结束列表", `仅从当前任务列表中移除 ${finTasks.length} 条已完成/已取消记录（不删除磁盘文件）`, "清理列表");
    if (!ok) return;
    finTasks.forEach(t => state.removedTaskIds.add(t.task_id));
    const r = await rpc("download.clear_finished");
    state.tasks = (r.tasks || []).filter(t => !state.removedTaskIds.has(t.task_id));
    renderTasks();
  };
  document.getElementById("btnOpenDlDir").onclick = () => rpc("system.open", { target: state.config.download_path });

  let _logPolling = false;
  let _lastRenderedSeq = 0;

  function isLogDrawerOpen(id) {
    const el = document.getElementById(id);
    return !!(el && el.style.display !== "none");
  }

  function createLogLineEl(item) {
    const line = document.createElement("div");
    line.textContent = item.text;
    if (item.level === "ERROR") line.style.color = "var(--danger)";
    else if (item.level === "WARNING") line.style.color = "var(--warning)";
    return line;
  }

  function matchFfmpegFilter(item) {
    const only = document.getElementById("chkFfmpegLogOnly");
    if (!only || !only.checked) return true;
    return String(item.text || "").toLowerCase().includes("[ffmpeg]");
  }

  function appendLogItemsToBox(boxId, items, filterFn) {
    const box = document.getElementById(boxId);
    if (!box || !items.length) return;
    let added = false;
    items.forEach(item => {
      if (filterFn && !filterFn(item)) return;
      box.appendChild(createLogLineEl(item));
      added = true;
    });
    if (added) box.scrollTop = box.scrollHeight;
  }

  function rebuildLogBox(boxId, filterFn) {
    const box = document.getElementById(boxId);
    if (!box) return;
    box.innerHTML = "";
    appendLogItemsToBox(boxId, state.logEntries, filterFn);
  }

  function syncLogPollingTimer() {
    const needPoll = isLogDrawerOpen("logDrawer") || isLogDrawerOpen("ffmpegLogDrawer") || !!state.activeJobs.ffmpeg;
    if (needPoll && !state.logTimer) {
      state.logTimer = setInterval(pollLogs, 700);
    } else if (!needPoll && state.logTimer) {
      clearInterval(state.logTimer);
      state.logTimer = null;
    }
  }

  async function pollLogs() {
    if (_logPolling) return;
    _logPolling = true;
    try {
      const r = await rpc("logs.since", { seq: state.logSeq });
      state.logSeq = r.seq || state.logSeq;
      if (r.lines?.length) {
        const fresh = [];
        r.lines.forEach(item => {
          if (item.seq <= _lastRenderedSeq) return;
          _lastRenderedSeq = item.seq;
          state.logEntries.push(item);
          fresh.push(item);
        });
        if (state.logEntries.length > 500) {
          state.logEntries.splice(0, state.logEntries.length - 500);
        }
        if (fresh.length) {
          appendLogItemsToBox("logBox", fresh, null);
          appendLogItemsToBox("ffmpegLogBox", fresh, matchFfmpegFilter);
        }
      }
    } catch {}
    finally { _logPolling = false; }
  }

  async function copyLogTextFrom(boxId) {
    const box = document.getElementById(boxId);
    const txt = box ? box.innerText.trim() : "";
    if (!txt) return toast("当前暂无可复制的日志");
    suppressSelfCopy(txt);
    await navigator.clipboard.writeText(txt);
    toast("日志已复制");
  }

  function openAppLogFile() {
    if (state.logPath) rpc("system.open", { target: state.logPath, open_file: true });
    else toast("日志文件尚不存在");
  }

  document.getElementById("btnToggleLog").onclick = async () => {
    const btn = document.getElementById("btnToggleLog");
    const dr = document.getElementById("logDrawer");
    const open = dr.style.display === "none";
    dr.style.display = open ? "block" : "none";
    btn.classList.toggle("btn-primary", open);
    if (open) {
      rebuildLogBox("logBox", null);
      await pollLogs();
      dr.scrollIntoView({ behavior: "smooth", block: "nearest" });
    }
    syncLogPollingTimer();
  };
  document.getElementById("btnClearLogs").onclick = async () => {
    await rpc("logs.clear");
    state.logEntries = [];
    document.getElementById("logBox").innerHTML = "";
    document.getElementById("ffmpegLogBox").innerHTML = "";
    toast("已清空当前显示日志（历史记录仍保存在 app.log）");
  };
  document.getElementById("btnCopyLogs").onclick = () => copyLogTextFrom("logBox");
  document.getElementById("btnOpenLogFile").onclick = openAppLogFile;

  // ==================== 4. 本地视频库 & 全功能播放器 ====================
  const vidEl = document.getElementById("localVideoPlayer");
  const playerStage = document.getElementById("localPlayerStage");

  function applyVideoLoopUi() {
    const on = !!state.videoLoop;
    vidEl.loop = on;
    const pv = document.querySelector("#previewStage video");
    if (pv) pv.loop = on;
    ["btnVidLoop", "btnPreviewLoop"].forEach(id => {
      const btn = document.getElementById(id);
      if (!btn) return;
      btn.classList.toggle("btn-primary", on);
      btn.setAttribute("aria-pressed", on ? "true" : "false");
      btn.title = id === "btnVidLoop"
        ? (on ? "单曲循环：已开启 (L)" : "单曲循环：未开启 (L)")
        : (on ? "预览循环：已开启" : "预览循环：未开启");
    });
  }

  function toggleVideoLoop() {
    state.videoLoop = !state.videoLoop;
    try { localStorage.setItem("vdl_video_loop", state.videoLoop ? "1" : "0"); } catch {}
    applyVideoLoopUi();
    toast(state.videoLoop ? "已开启循环播放" : "已关闭循环播放");
  }

  function syncPlayerUi() {
    document.getElementById("btnVidPlay").textContent = vidEl.paused ? "播放" : "暂停";
    document.getElementById("btnVidMute").textContent = vidEl.muted || vidEl.volume === 0 ? "🔇" : "🔊";
    const dur = vidEl.duration || 0;
    const cur = vidEl.currentTime || 0;
    document.getElementById("vidTimeLabel").textContent = `${fmtMmSs(cur * 1000)} / ${fmtMmSs(dur * 1000)}`;
    if (!vidEl._seeking && dur > 0) {
      document.getElementById("vidSeekBar").value = String(Math.round((cur / dur) * 1000));
    }
  }

  function playVideoAt(idx, forceRestart = false) {
    const item = state.filteredVideos[idx];
    if (!item || !item.exists) return toast("源文件不存在");
    state.playingIdx = idx;
    document.getElementById("videoPlayerPanel").style.display = "block";
    document.getElementById("playingTitle").textContent = item.entry.title || "视频";
    state.videoCtrlHidden = false;
    document.getElementById("localControlsOverlay").classList.remove("hidden-ctrl");

    vidEl.src = item.play_url;
    vidEl.loop = !!state.videoLoop;
    applyVideoLoopUi();
    vidEl.playbackRate = Number(document.getElementById("playSpeed").value || 1);
    vidEl.volume = Number(document.getElementById("vidVolSlider").value || 80) / 100;

    const resumeBanner = document.getElementById("videoResumeBanner");
    const durMs = item.entry.duration_ms || 0;
    const posMs = item.entry.position_ms || 0;
    const nearEnd = durMs > 0 && (durMs - posMs) <= 5000;
    if (!forceRestart && posMs > 1500 && !nearEnd) {
      vidEl.currentTime = posMs / 1000;
      document.getElementById("videoResumeText").textContent = `已从 ${fmtMmSs(posMs)} 续播`;
      resumeBanner.style.display = "inline-flex";
    } else {
      vidEl.currentTime = 0;
      resumeBanner.style.display = "none";
    }

    vidEl.ontimeupdate = () => {
      syncPlayerUi();
      if (vidEl._saveTick && Date.now() - vidEl._saveTick < 3000) return;
      vidEl._saveTick = Date.now();
      const posNow = Math.round((vidEl.currentTime || 0) * 1000);
      const durNow = Math.round((vidEl.duration || 0) * 1000);
      item.entry.position_ms = posNow;
      if (durNow > 0) item.entry.duration_ms = durNow;
      rpc("library.videos.progress", { path: item.entry.path, position_ms: posNow, duration_ms: durNow }).catch(() => {});
    };
    vidEl.onplay = syncPlayerUi;
    vidEl.onpause = syncPlayerUi;
    vidEl.onloadedmetadata = syncPlayerUi;
    vidEl.onended = () => {
      item.entry.position_ms = 0;
      rpc("library.videos.progress", { path: item.entry.path, position_ms: 0, duration_ms: Math.round((vidEl.duration || 0) * 1000) }).catch(() => {});
      syncPlayerUi();
    };
    vidEl.play().catch(() => {});
    syncPlayerUi();
  }

  const seekVidBy = (deltaSec) => {
    if (!vidEl.src) return;
    vidEl.currentTime = Math.max(0, Math.min(vidEl.duration || 1e9, (vidEl.currentTime || 0) + deltaSec));
    syncPlayerUi();
  };
  const stepVidVol = (delta) => {
    const next = Math.max(0, Math.min(1, vidEl.volume + delta));
    vidEl.volume = next;
    vidEl.muted = false;
    document.getElementById("vidVolSlider").value = String(Math.round(next * 100));
    syncPlayerUi();
  };
  const togglePlayerFullscreen = () => {
    if (document.fullscreenElement) document.exitFullscreen?.().catch(() => {});
    else playerStage.requestFullscreen?.().catch(() => {});
  };

  document.getElementById("btnVidPlay").onclick = () => { if (vidEl.paused) vidEl.play().catch(() => {}); else vidEl.pause(); };
  document.getElementById("btnVidBack10").onclick = () => seekVidBy(-10);
  document.getElementById("btnVidFwd10").onclick = () => seekVidBy(10);
  document.getElementById("btnVidRestart").onclick = () => { vidEl.currentTime = 0; document.getElementById("videoResumeBanner").style.display = "none"; vidEl.play().catch(() => {}); };
  document.getElementById("btnBannerRestart").onclick = () => { vidEl.currentTime = 0; document.getElementById("videoResumeBanner").style.display = "none"; };
  document.getElementById("btnPlayPrev").onclick = () => {
    if (!state.filteredVideos.length) return;
    playVideoAt((state.playingIdx - 1 + state.filteredVideos.length) % state.filteredVideos.length);
  };
  document.getElementById("btnPlayNext").onclick = () => {
    if (!state.filteredVideos.length) return;
    playVideoAt((state.playingIdx + 1) % state.filteredVideos.length);
  };
  document.getElementById("playSpeed").onchange = (e) => { vidEl.playbackRate = Number(e.target.value || 1); };
  document.getElementById("btnVidLoop").onclick = toggleVideoLoop;
  document.getElementById("btnPreviewLoop").onclick = toggleVideoLoop;
  document.getElementById("btnVidMute").onclick = () => { vidEl.muted = !vidEl.muted; syncPlayerUi(); };
  document.getElementById("vidVolSlider").oninput = (e) => { vidEl.volume = Number(e.target.value) / 100; vidEl.muted = false; syncPlayerUi(); };
  document.getElementById("btnVidHideCtrl").onclick = () => {
    state.videoCtrlHidden = !state.videoCtrlHidden;
    document.getElementById("localControlsOverlay").classList.toggle("hidden-ctrl", state.videoCtrlHidden);
  };
  document.getElementById("btnVidFullscreen").onclick = togglePlayerFullscreen;
  vidEl.ondblclick = togglePlayerFullscreen;
  vidEl.onclick = () => { if (vidEl.paused) vidEl.play().catch(() => {}); else vidEl.pause(); };
  const vidSeekBar = document.getElementById("vidSeekBar");
  vidSeekBar.oninput = () => {
    vidEl._seeking = true;
    if (vidEl.duration) vidEl.currentTime = (Number(vidSeekBar.value) / 1000) * vidEl.duration;
    syncPlayerUi();
  };
  vidSeekBar.onchange = () => { vidEl._seeking = false; };
  document.getElementById("btnPlayerHelp").onclick = () => openShortcutHelp("本地视频播放器快捷键", [
    ["Space", "播放 / 暂停"],
    ["← / →", "后退 / 快进 5 秒"],
    ["↑ / ↓", "音量增大 / 减小 5%"],
    ["M", "静音切换"],
    ["L", "单曲循环开关"],
    ["0", "从头播放"],
    ["PgUp / PgDn", "上一集 / 下一集"],
    ["F11 或 双击画面", "进入 / 退出全屏"],
    ["Tab", "隐藏 / 显示控制栏"],
    ["Esc", "退出全屏或关闭播放器"]
  ]);

  function filterAndSortVideos() {
    const q = (document.getElementById("videoSearchInput").value || "").trim().toLowerCase();
    const sortBy = document.getElementById("videoSortSelect").value;
    let items = (state.videoItems || []).filter(item => {
      if (!q) return true;
      return (item.entry.title || "").toLowerCase().includes(q) || (item.entry.path || "").toLowerCase().includes(q);
    });
    items.sort((a, b) => {
      if (sortBy === "name") return (a.entry.title || "").localeCompare(b.entry.title || "", "zh-CN", { numeric: true });
      if (sortBy === "progress") {
        const pa = a.entry.duration_ms ? a.entry.position_ms / a.entry.duration_ms : 0;
        const pb = b.entry.duration_ms ? b.entry.position_ms / b.entry.duration_ms : 0;
        return pb - pa;
      }
      return (b.entry.last_played || "").localeCompare(a.entry.last_played || "");
    });
    state.filteredVideos = items;
    const grid = document.getElementById("videoGrid");
    if (!items.length) {
      grid.innerHTML = `<div class="empty-state">${state.videoItems.length ? "没有匹配搜索词的视频" : "暂无入库视频，点击上方「添加视频」或拖入视频文件"}</div>`;
      return;
    }
    grid.innerHTML = "";
    items.forEach((item, idx) => {
      const pct = item.entry.duration_ms ? Math.min(100, Math.round((item.entry.position_ms * 100) / item.entry.duration_ms)) : 0;
      const card = document.createElement("div");
      card.className = "media-card";
      const thumbHtml = item.cover_url
        ? `<img class="media-thumb" src="${item.cover_url}" />`
        : `<div class="media-thumb-empty"><svg viewBox="0 0 36 36" width="28" height="28" fill="none" stroke="currentColor" stroke-width="1.3"><rect x="4" y="7" width="28" height="22" rx="2"/><polygon points="15,13 24,18 15,23" fill="currentColor" fill-opacity="0.25"/></svg></div>`;
      card.innerHTML = `<div class="media-thumb-wrap">${thumbHtml}${pct > 0 ? `<div class="card-progress-track"><div class="card-progress-fill" style="width:${pct}%"></div></div>` : ""}</div><div class="media-card-body"><div class="media-card-title"></div><div class="media-card-meta"></div><div class="row-wrap"><button class="btn btn-sm btn-restart" title="从头播放">重头播</button><button class="btn btn-sm btn-star ${item.entry.favorite ? "fav" : ""}">${item.entry.favorite ? "★" : "☆"}</button><button class="btn btn-sm btn-dir">目录</button><button class="btn btn-sm btn-del btn-danger">删除</button></div></div>`;
      card.querySelector(".media-card-title").textContent = item.entry.title || "视频";
      card.querySelector(".media-card-title").title = item.entry.path;
      const progText = item.entry.position_ms > 1500 ? ` · 续播 ${fmtMmSs(item.entry.position_ms)}` : "";
      card.querySelector(".media-card-meta").textContent = item.exists ? `${fmtBytes(item.file_size)}${progText}` : "源文件缺失 / 离线盘未接";
      card.querySelector(".media-thumb-wrap").onclick = () => playVideoAt(idx);
      card.querySelector(".btn-restart").onclick = () => playVideoAt(idx, true);
      card.querySelector(".btn-star").onclick = async () => {
        const r = await rpc("library.videos.favorite", { path: item.entry.path });
        item.entry.favorite = !!r.favorite;
        filterAndSortVideos();
      };
      card.querySelector(".btn-dir").onclick = () => rpc("system.open", { target: item.entry.path, select: true });
      card.querySelector(".btn-del").onclick = () => openDeleteVideoPrompt(item);
      grid.appendChild(card);
    });
  }

  async function loadVideoLibrary() {
    try {
      const res = await rpc("library.videos.load");
      state.videoItems = res.items || [];
      document.getElementById("videoLibStatus").textContent = `共 ${state.videoItems.length} 个视频 · 支持拖放视频或文件夹`;
      filterAndSortVideos();
    } catch (e) { toast(e.message); }
  }

  document.getElementById("videoSearchInput").oninput = filterAndSortVideos;
  document.getElementById("videoSortSelect").onchange = filterAndSortVideos;
  document.getElementById("btnAddVideoFiles").onclick = async () => {
    const r = await rpc("system.pick_files", { filter: "视频文件 (*.mp4;*.mkv;*.webm;*.mov;*.avi;*.flv;*.m4v;*.ts)|*.mp4;*.mkv;*.webm;*.mov;*.avi;*.flv;*.m4v;*.ts|所有文件 (*.*)|*.*" });
    if (!r.paths?.length) return;
    const res = await rpc("library.videos.add_files", { paths: r.paths });
    toast(`已添加 ${res.added} 个新视频`);
    loadVideoLibrary();
  };
  document.getElementById("btnPickAndScanVideoDir").onclick = async () => {
    const r = await rpc("system.pick_folder", { initial: state.config.download_path });
    if (!r.path) return;
    const res = await rpc("library.videos.scan", { folder: r.path });
    toast(`扫描新增 ${res.added} 个视频`);
    loadVideoLibrary();
  };
  document.getElementById("btnCheckVideos").onclick = async () => {
    try {
      const { report } = await rpc("library.videos.check_files");
      const msg = `新增 ${report.added} · 清理失效 ${report.removed} · 离线保护 ${report.offline} · 补封面 ${report.updated_covers}`;
      document.getElementById("videoLibStatus").textContent = msg;
      toast(msg);
      loadVideoLibrary();
    } catch (e) { toast(e.message); }
  };
  document.getElementById("btnVideosMore").onclick = (e) => {
    e.stopPropagation();
    document.getElementById("videosMoreMenu").classList.toggle("open");
  };
  document.querySelectorAll("#videosMoreMenu .dropdown-item").forEach(item => {
    item.onclick = async () => {
      document.getElementById("videosMoreMenu").classList.remove("open");
      const act = item.dataset.action;
      if (act === "import_dl") {
        const res = await rpc("library.videos.scan", { folder: state.config.download_path });
        toast(`从下载目录扫入 ${res.added} 个视频`);
        loadVideoLibrary();
      } else if (act === "reload") {
        await loadVideoLibrary();
        toast("已重新加载视频记录");
      } else if (act === "prune") {
        const r = await rpc("library.videos.prune_missing");
        toast(`已清理 ${r.removed} 条失效记录`);
        loadVideoLibrary();
      }
    };
  });

  function releaseLocalPlayerIfPlaying(targetPath) {
    const cur = state.playingIdx >= 0 ? state.filteredVideos[state.playingIdx] : null;
    if (!cur || (targetPath && cur.entry.path !== targetPath)) return false;
    if (document.fullscreenElement) document.exitFullscreen?.().catch(() => {});
    vidEl.pause();
    vidEl.removeAttribute("src");
    vidEl.load();
    document.getElementById("videoPlayerPanel").style.display = "none";
    state.playingIdx = -1;
    return true;
  }

  let pendingDeleteTarget = null;
  function releaseMangaReaderIfOpen(targetFolder) {
    if (!state.mangaFolder) return false;
    const norm = s => String(s || "").replace(/\//g, "\\").replace(/\\+$/, "").toLowerCase();
    if (targetFolder && norm(state.mangaFolder) !== norm(targetFolder)) return false;
    const stripBox = document.getElementById("mangaStripBox");
    if (stripBox) { stripBox.innerHTML = ""; stripBox._loadedFolder = ""; }
    if (mangaPageImg) mangaPageImg.removeAttribute("src");
    if (mangaPanel) mangaPanel.style.display = "none";
    state.mangaPages = [];
    state.mangaFolder = "";
    return true;
  }

  async function execDeleteLibraryItem(target, deleteDisk) {
    if (!target) return;
    if (target.kind === "manga") {
      if (deleteDisk && releaseMangaReaderIfOpen(target.book.folder)) {
        await new Promise(r => setTimeout(r, 60));
      }
      try {
        const r = await rpc("library.manga.remove", { folder: target.book.folder, delete_disk: deleteDisk });
        document.getElementById("deleteVideoModal").classList.remove("open");
        pendingDeleteTarget = null;
        await loadMangaLibrary();
        if (deleteDisk) {
          toast(r.deleted_disk ? "已永久删除漫画源文件及书架记录" : "已从书架移除记录");
        } else {
          toast("已从书架移除记录（原图目录保留）");
        }
      } catch (e) { toast(e.message); }
      return;
    }
    const item = target.item;
    if (!item) return;
    if (deleteDisk && releaseLocalPlayerIfPlaying(item.entry.path)) {
      await new Promise(r => setTimeout(r, 80));
    }
    try {
      let r;
      try {
        r = await rpc("library.videos.remove", { path: item.entry.path, delete_disk: deleteDisk });
      } catch (err) {
        if (deleteDisk) {
          await new Promise(r2 => setTimeout(r2, 120));
          r = await rpc("library.videos.remove", { path: item.entry.path, delete_disk: true });
        } else throw err;
      }
      document.getElementById("deleteVideoModal").classList.remove("open");
      pendingDeleteTarget = null;
      await loadVideoLibrary();
      if (deleteDisk) {
        if (r.cover_warnings?.length) toast(`已删除视频文件，部分封面未删：${r.cover_warnings[0]}`);
        else toast(r.deleted_disk ? `已永久删除源文件${r.removed_extras ? `及 ${r.removed_extras} 个关联封面` : ""}` : "已移除记录");
      } else toast("已从视频库移除记录（源文件保留）");
    } catch (e) { toast(e.message); }
  }

  function openDeleteVideoPrompt(item) {
    if (!item.exists) { execDeleteLibraryItem({ kind: "video", item }, false); return; }
    pendingDeleteTarget = { kind: "video", item };
    const fname = folderNameOf(item.entry.path) || item.entry.title || "视频";
    const sizeTxt = item.file_size ? `大小 ${fmtBytes(item.file_size)}` : "源文件在磁盘中";
    const covTxt = item.extra_cover_count ? ` · 将同时清理 ${item.extra_cover_count} 个关联封面` : "";
    const titleEl = document.getElementById("delVidTitle");
    if (titleEl) titleEl.textContent = "删除视频";
    document.getElementById("delVidName").textContent = fname;
    document.getElementById("delVidMeta").textContent = `${sizeTxt}${covTxt} · 删除源文件后不可撤销，请选择处理方式：`;
    document.getElementById("deleteVideoModal").classList.add("open");
  }

  function openDeleteMangaPrompt(book, exists) {
    if (exists === false) { execDeleteLibraryItem({ kind: "manga", book }, false); return; }
    pendingDeleteTarget = { kind: "manga", book };
    const titleEl = document.getElementById("delVidTitle");
    if (titleEl) titleEl.textContent = "移除漫画 / 本子";
    document.getElementById("delVidName").textContent = book.title || folderNameOf(book.folder) || "漫画";
    document.getElementById("delVidMeta").textContent = `共 ${book.page_count || "?"} 页 · 目录 ${book.folder} · 删除源文件将清理整个文件夹且不可撤销：`;
    document.getElementById("deleteVideoModal").classList.add("open");
  }

  document.getElementById("btnDelVidCancel").onclick = () => { pendingDeleteTarget = null; document.getElementById("deleteVideoModal").classList.remove("open"); };
  document.getElementById("btnDelVidRecordOnly").onclick = () => execDeleteLibraryItem(pendingDeleteTarget, false);
  document.getElementById("btnDelVidWithDisk").onclick = () => execDeleteLibraryItem(pendingDeleteTarget, true);
  document.getElementById("btnClosePlayer").onclick = () => releaseLocalPlayerIfPlaying("");

  // ==================== 5. 漫画书架 & 全功能阅读器 ====================
  const mangaVp = document.getElementById("mangaViewport");
  const mangaSingleBox = document.getElementById("mangaSingleBox");
  const mangaPageImg = document.getElementById("mangaPageImg");
  const mangaPanel = document.getElementById("mangaReaderPanel");

  function saveMangaPrefs() {
    rpc("library.manga.preferences", state.mangaPrefs).catch(() => {});
  }

  function applyMangaAppearance() {
    mangaVp.classList.toggle("paper", !!state.mangaPrefs.paper);
    document.getElementById("btnMangaPaper").textContent = state.mangaPrefs.paper ? "深色背景" : "纸色背景";
    document.getElementById("mangaFitSelect").value = state.mangaPrefs.fit || "page";
    document.getElementById("btnMangaDir").textContent = state.mangaPrefs.rtl ? "日漫从右到左" : "普通从左到右";
    document.getElementById("btnMangaFavReader").textContent = state.mangaFav ? "★ 已收藏" : "☆ 收藏";
    document.getElementById("btnMangaFavReader").classList.toggle("fav", state.mangaFav);
    document.getElementById("btnMangaZoomReset").textContent = `${Math.round(state.mangaZoom * 100)}%`;

    mangaSingleBox.className = "manga-single-box fit-" + (state.mangaPrefs.fit || "page");
    if (Math.abs(state.mangaZoom - 1.0) > 0.01) {
      mangaSingleBox.className = "manga-single-box";
      mangaPageImg.style.width = `${Math.round(state.mangaZoom * 100)}%`;
      mangaPageImg.style.maxWidth = "none";
      mangaPageImg.style.maxHeight = "none";
    } else {
      mangaPageImg.style.width = "";
      mangaPageImg.style.maxWidth = "";
      mangaPageImg.style.maxHeight = "";
    }
    mangaPanel.classList.toggle("bars-hidden", state.mangaBarsHidden);
    document.getElementById("btnMangaShowBar").style.display = state.mangaBarsHidden ? "block" : "none";
  }

  function renderMangaReader() {
    applyMangaAppearance();
    const stripBox = document.getElementById("mangaStripBox");
    if (state.mangaStrip) {
      mangaSingleBox.style.display = "none";
      stripBox.style.display = "flex";
      if (!stripBox._loadedFolder || stripBox._loadedFolder !== state.mangaFolder) {
        stripBox._loadedFolder = state.mangaFolder;
        stripBox.innerHTML = "";
        state.mangaPages.forEach(u => {
          const im = document.createElement("img");
          im.loading = "lazy";
          im.src = u;
          stripBox.appendChild(im);
        });
      }
    } else {
      stripBox.style.display = "none";
      mangaSingleBox.style.display = "flex";
      if (state.mangaPages.length) {
        mangaPageImg.src = state.mangaPages[state.mangaIdx];
        mangaVp.scrollTop = 0;
        const n = state.mangaPages.length;
        document.getElementById("mangaPageLabel").textContent = `${state.mangaIdx + 1} / ${n}`;
        const slider = document.getElementById("mangaPageSlider");
        slider.max = String(n);
        slider.value = String(state.mangaIdx + 1);
        document.getElementById("mangaJumpInput").max = String(n);
        rpc("library.manga.progress", { folder: state.mangaFolder, page_index: state.mangaIdx }).catch(() => {});
      }
    }
  }

  async function openMangaBook(book) {
    try {
      const pRes = await rpc("library.manga.pages", { folder: book.folder });
      state.mangaPages = pRes.pages || [];
      if (!state.mangaPages.length) return toast("该目录没有找到图片页");
      state.mangaIdx = Math.min(book.page_index || 0, state.mangaPages.length - 1);
      state.mangaFolder = book.folder;
      state.mangaFav = !!book.favorite;
      state.mangaZoom = 1.0;
      state.mangaBarsHidden = false;
      document.getElementById("mangaTitle").textContent = book.title || folderNameOf(book.folder);
      mangaPanel.style.display = "block";
      renderMangaReader();
    } catch (e) { toast(e.message); }
  }

  async function openMangaByFolder(folderPath) {
    const key = folderPath.toLowerCase();
    const match = (state.mangaBooks || []).find(b => b.book.folder.toLowerCase() === key);
    if (match) await openMangaBook(match.book);
    else await openMangaBook({ folder: folderPath, title: folderNameOf(folderPath), page_index: 0, favorite: false });
  }

  function filterAndSortManga() {
    const q = (document.getElementById("mangaSearchInput").value || "").trim().toLowerCase();
    const filt = document.getElementById("mangaFilterSelect").value;
    const sortBy = document.getElementById("mangaSortSelect").value;
    let items = (state.mangaBooks || []).filter(({ book }) => {
      if (q && !(book.title || "").toLowerCase().includes(q) && !book.folder.toLowerCase().includes(q)) return false;
      if (filt === "read") return (book.page_index || 0) > 0 || !!book.last_read;
      if (filt === "unread") return (book.page_index || 0) === 0 && !book.last_read;
      if (filt === "fav") return !!book.favorite;
      return true;
    });
    items.sort((a, b) => {
      if (sortBy === "name") return (a.book.title || "").localeCompare(b.book.title || "", "zh-CN", { numeric: true });
      if (sortBy === "progress") {
        const pa = a.book.page_count ? (a.book.page_index + 1) / a.book.page_count : 0;
        const pb = b.book.page_count ? (b.book.page_index + 1) / b.book.page_count : 0;
        return pb - pa;
      }
      return (b.book.last_read || "").localeCompare(a.book.last_read || "");
    });
    const grid = document.getElementById("mangaGrid");
    if (!items.length) {
      grid.innerHTML = `<div class="empty-state">${state.mangaBooks.length ? "当前筛选无匹配漫画" : "书架为空，请添加漫画文件夹或下载图集/禁漫后阅读"}</div>`;
      return;
    }
    grid.innerHTML = "";
    items.forEach(({ book, cover_url, exists }) => {
      const pct = book.page_count ? Math.round(((book.page_index + 1) * 100) / book.page_count) : 0;
      const card = document.createElement("div");
      card.className = "media-card";
      const thumbHtml = cover_url
        ? `<img class="media-thumb" src="${cover_url}" />`
        : `<div class="media-thumb-empty"><svg viewBox="0 0 36 36" width="28" height="28" fill="none" stroke="currentColor" stroke-width="1.3"><path d="M6 8h10a2.5 2.5 0 012.5 2.5v17.5a2 2 0 00-2-2H6V8zM30 8H20a2.5 2.5 0 00-2.5 2.5v17.5a2 2 0 012-2H30V8z"/></svg></div>`;
      card.innerHTML = `<div class="media-thumb-wrap">${thumbHtml}<div class="card-progress-track"><div class="card-progress-fill" style="width:${pct}%"></div></div></div><div class="media-card-body"><div class="media-card-title"></div><div class="media-card-meta"></div><div class="row-wrap"><button class="btn btn-sm btn-star ${book.favorite ? "fav" : ""}">${book.favorite ? "★" : "☆"}</button><button class="btn btn-sm btn-dir">目录</button><button class="btn btn-sm btn-del btn-danger">移出</button></div></div>`;
      card.querySelector(".media-card-title").textContent = book.title || "漫画";
      card.querySelector(".media-card-title").title = book.folder;
      card.querySelector(".media-card-meta").textContent = exists === false ? "文件夹暂时无法读取（记录已保留）" : `第 ${book.page_index + 1}/${book.page_count || "?"} 页 · ${pct}%`;
      card.querySelector(".media-thumb-wrap").onclick = () => openMangaBook(book);
      card.querySelector(".btn-star").onclick = async () => {
        book.favorite = !book.favorite;
        await rpc("library.manga.progress", { folder: book.folder, page_index: book.page_index || 0, favorite: book.favorite });
        filterAndSortManga();
      };
      card.querySelector(".btn-dir").onclick = () => rpc("system.open", { target: book.folder });
      card.querySelector(".btn-del").onclick = () => openDeleteMangaPrompt(book, exists);
      grid.appendChild(card);
    });
  }

  async function loadMangaLibrary() {
    try {
      const res = await rpc("library.manga.load");
      state.mangaBooks = res.books || [];
      if (res.preferences) state.mangaPrefs = { ...state.mangaPrefs, ...res.preferences };
      document.getElementById("mangaLibStatus").textContent = `书架共 ${state.mangaBooks.length} 本漫画 · 移出时可选保留原图或删除源文件`;
      filterAndSortManga();
    } catch (e) { toast(e.message); }
  }

  document.getElementById("mangaSearchInput").oninput = filterAndSortManga;
  document.getElementById("mangaFilterSelect").onchange = filterAndSortManga;
  document.getElementById("mangaSortSelect").onchange = filterAndSortManga;
  document.getElementById("btnPickAddManga").onclick = async () => {
    const r = await rpc("system.pick_folder", { initial: state.config.download_path });
    if (!r.path) return;
    try {
      const res = await rpc("library.manga.add", { folder: r.path, library_root: false });
      toast(res.added ? "已加入书架" : "该漫画已在书架中，已刷新页数");
      await loadMangaLibrary();
      await openMangaByFolder(res.first_folder || r.path);
    } catch (e) { toast(e.message); }
  };
  document.getElementById("btnPickScanMangaRoot").onclick = async () => {
    const r = await rpc("system.pick_folder", { initial: state.config.download_path });
    if (!r.path) return;
    try {
      const res = await rpc("library.manga.add", { folder: r.path, library_root: true });
      toast(`已扫入 ${res.added} 本新漫画`);
      loadMangaLibrary();
    } catch (e) { toast(e.message); }
  };
  document.getElementById("btnCheckManga").onclick = async () => {
    const { report } = await rpc("library.manga.check_files");
    const msg = `书架已刷新：${report.refreshed} 本正常，${report.unavailable} 本离线（记录已保留）`;
    document.getElementById("mangaLibStatus").textContent = msg;
    toast(msg);
    loadMangaLibrary();
  };
  document.getElementById("btnMangaMore").onclick = (e) => {
    e.stopPropagation();
    document.getElementById("mangaMoreMenu").classList.toggle("open");
  };
  document.querySelectorAll("#mangaMoreMenu .dropdown-item").forEach(item => {
    item.onclick = async () => {
      document.getElementById("mangaMoreMenu").classList.remove("open");
      const act = item.dataset.action;
      if (act === "import_dl") {
        const res = await rpc("library.manga.add", { folder: state.config.download_path, library_root: true }).catch(e => { toast(e.message); return null; });
        if (res) { toast(`从下载目录扫入 ${res.added} 本漫画`); loadMangaLibrary(); }
      } else if (act === "import_yiejian") {
        const fp = await rpc("system.pick_file", { filter: "页间书架记录 (library.json;*.json)|*.json|所有文件 (*.*)|*.*" });
        if (!fp.path) return;
        try {
          const res = await rpc("library.manga.import_yiejian", { path: fp.path });
          toast(`已从页间阅读器导入 ${res.added} 本漫画（已有记录保留）`);
          loadMangaLibrary();
        } catch (e) { toast(e.message); }
      } else if (act === "reload") {
        await loadMangaLibrary();
        toast("已重新加载书架");
      }
    };
  });

  const turnPrev = () => { if (state.mangaIdx > 0) { state.mangaIdx--; renderMangaReader(); } };
  const turnNext = () => { if (state.mangaIdx < state.mangaPages.length - 1) { state.mangaIdx++; renderMangaReader(); } };
  const stepLeft = () => (state.mangaPrefs.rtl ? turnNext() : turnPrev());
  const stepRight = () => (state.mangaPrefs.rtl ? turnPrev() : turnNext());
  const toggleMangaFs = () => {
    if (document.fullscreenElement) document.exitFullscreen?.().catch(() => {});
    else mangaPanel.requestFullscreen?.().catch(() => {});
  };

  document.getElementById("btnMangaMode").onclick = () => { state.mangaStrip = !state.mangaStrip; renderMangaReader(); };
  document.getElementById("btnMangaDir").onclick = () => { state.mangaPrefs.rtl = !state.mangaPrefs.rtl; saveMangaPrefs(); applyMangaAppearance(); };
  document.getElementById("mangaFitSelect").onchange = (e) => { state.mangaPrefs.fit = e.target.value; state.mangaZoom = 1.0; saveMangaPrefs(); applyMangaAppearance(); };
  document.getElementById("btnMangaPaper").onclick = () => { state.mangaPrefs.paper = !state.mangaPrefs.paper; saveMangaPrefs(); applyMangaAppearance(); };
  document.getElementById("btnMangaZoomOut").onclick = () => { state.mangaZoom = Math.max(0.25, Number((state.mangaZoom - 0.15).toFixed(2))); applyMangaAppearance(); };
  document.getElementById("btnMangaZoomReset").onclick = () => { state.mangaZoom = 1.0; applyMangaAppearance(); };
  document.getElementById("btnMangaZoomIn").onclick = () => { state.mangaZoom = Math.min(4.0, Number((state.mangaZoom + 0.15).toFixed(2))); applyMangaAppearance(); };
  document.getElementById("btnMangaHideBar").onclick = () => { state.mangaBarsHidden = true; applyMangaAppearance(); };
  document.getElementById("btnMangaShowBar").onclick = () => { state.mangaBarsHidden = false; applyMangaAppearance(); };
  document.getElementById("btnMangaFs").onclick = toggleMangaFs;
  document.getElementById("btnPrevPage").onclick = stepLeft;
  document.getElementById("btnNextPage").onclick = stepRight;
  document.getElementById("mangaPageSlider").oninput = (e) => {
    state.mangaIdx = Math.max(0, Math.min(state.mangaPages.length - 1, Number(e.target.value) - 1));
    renderMangaReader();
  };
  document.getElementById("btnMangaJump").onclick = () => {
    const p = Number(document.getElementById("mangaJumpInput").value);
    if (!Number.isFinite(p) || p < 1 || p > state.mangaPages.length) return toast("页码超出范围");
    state.mangaIdx = p - 1;
    renderMangaReader();
  };
  document.getElementById("btnMangaFavReader").onclick = async () => {
    state.mangaFav = !state.mangaFav;
    await rpc("library.manga.progress", { folder: state.mangaFolder, page_index: state.mangaIdx, favorite: state.mangaFav });
    applyMangaAppearance();
    loadMangaLibrary();
  };
  document.getElementById("btnMangaHelp").onclick = () => openShortcutHelp("漫画阅读器快捷键", [
    ["← / → 或 点击左右半区", "翻页（日漫模式反向）"],
    ["PageUp / PageDown", "上一页 / 下一页"],
    ["Space", "向下滚动一屏；到底自动翻页"],
    ["Home / End", "第一页 / 最后一页"],
    ["+ / - / 0 / Ctrl+滚轮", "放大 / 缩小 / 重置缩放"],
    ["F11 或 双击画面", "全屏阅读"],
    ["Tab", "隐藏 / 显示工具栏"],
    ["Esc", "退出全屏或关闭阅读器"]
  ]);
  document.getElementById("btnCloseReader").onclick = () => {
    if (document.fullscreenElement) document.exitFullscreen?.().catch(() => {});
    mangaPanel.style.display = "none";
  };

  // 阅读器平移拖拽 + 点击左右半区翻页 + Ctrl+滚轮缩放
  let vpDrag = { down: false, moved: false, sx: 0, sy: 0, sl: 0, st: 0 };
  mangaVp.addEventListener("mousedown", (e) => {
    if (e.button !== 0) return;
    vpDrag = { down: true, moved: false, sx: e.clientX, sy: e.clientY, sl: mangaVp.scrollLeft, st: mangaVp.scrollTop };
  });
  window.addEventListener("mousemove", (e) => {
    if (!vpDrag.down) return;
    const dx = e.clientX - vpDrag.sx, dy = e.clientY - vpDrag.sy;
    if (Math.abs(dx) > 4 || Math.abs(dy) > 4) vpDrag.moved = true;
    if (vpDrag.moved) { mangaVp.scrollLeft = vpDrag.sl - dx; mangaVp.scrollTop = vpDrag.st - dy; }
  });
  window.addEventListener("mouseup", (e) => {
    if (!vpDrag.down) return;
    const wasMoved = vpDrag.moved;
    vpDrag.down = false;
    if (!wasMoved && !state.mangaStrip && e.target.closest("#mangaViewport") && !e.target.closest("button")) {
      const rect = mangaVp.getBoundingClientRect();
      if (e.clientX - rect.left < rect.width * 0.45) stepLeft();
      else stepRight();
    }
  });
  mangaVp.ondblclick = toggleMangaFs;
  mangaVp.addEventListener("wheel", (e) => {
    if (e.ctrlKey && !state.mangaStrip) {
      e.preventDefault();
      const delta = e.deltaY < 0 ? 0.15 : -0.15;
      state.mangaZoom = Math.max(0.25, Math.min(4.0, Number((state.mangaZoom + delta).toFixed(2))));
      applyMangaAppearance();
    }
  }, { passive: false });

  // ==================== 全局快捷键分派（视频 / 漫画 / 帧播放弹窗 / 工具） ====================
  document.addEventListener("keydown", (e) => {
    if (e.target.matches("input, textarea, select")) return;
    if (document.getElementById("framePlayerModal").classList.contains("open")) {
      if (e.key === " ") { e.preventDefault(); toggleFpPlay(); }
      else if (e.key === "ArrowLeft") { e.preventDefault(); showFpFrame(state.fpState.idx - 1); }
      else if (e.key === "ArrowRight") { e.preventDefault(); showFpFrame(state.fpState.idx + 1); }
      else if (e.key === "Escape") closeFpModal();
      return;
    }
    const pg = currentPageName();
    if (pg === "videos" && document.getElementById("videoPlayerPanel").style.display !== "none") {
      if (e.key === " ") { e.preventDefault(); document.getElementById("btnVidPlay").click(); }
      else if (e.key === "ArrowLeft") { e.preventDefault(); seekVidBy(-5); }
      else if (e.key === "ArrowRight") { e.preventDefault(); seekVidBy(5); }
      else if (e.key === "ArrowUp") { e.preventDefault(); stepVidVol(0.05); }
      else if (e.key === "ArrowDown") { e.preventDefault(); stepVidVol(-0.05); }
      else if (e.key.toLowerCase() === "m") { document.getElementById("btnVidMute").click(); }
      else if (e.key.toLowerCase() === "l") { document.getElementById("btnVidLoop").click(); }
      else if (e.key === "0") { document.getElementById("btnVidRestart").click(); }
      else if (e.key === "PageUp") { e.preventDefault(); document.getElementById("btnPlayPrev").click(); }
      else if (e.key === "PageDown") { e.preventDefault(); document.getElementById("btnPlayNext").click(); }
      else if (e.key === "F11") { e.preventDefault(); togglePlayerFullscreen(); }
      else if (e.key === "Tab") { e.preventDefault(); document.getElementById("btnVidHideCtrl").click(); }
      else if (e.key === "?" || e.key.toLowerCase() === "h") { document.getElementById("btnPlayerHelp").click(); }
      else if (e.key === "Escape") {
        if (document.fullscreenElement) document.exitFullscreen?.();
        else releaseLocalPlayerIfPlaying("");
      }
      return;
    }
    if (pg === "manga" && mangaPanel.style.display !== "none") {
      if (e.key === "ArrowLeft") { e.preventDefault(); stepLeft(); }
      else if (e.key === "ArrowRight") { e.preventDefault(); stepRight(); }
      else if (e.key === "PageUp") { e.preventDefault(); turnPrev(); }
      else if (e.key === "PageDown") { e.preventDefault(); turnNext(); }
      else if (e.key === "Home") { e.preventDefault(); state.mangaIdx = 0; renderMangaReader(); }
      else if (e.key === "End") { e.preventDefault(); state.mangaIdx = Math.max(0, state.mangaPages.length - 1); renderMangaReader(); }
      else if (e.key === " ") {
        e.preventDefault();
        if (mangaVp.scrollTop + mangaVp.clientHeight >= mangaVp.scrollHeight - 8) turnNext();
        else mangaVp.scrollBy({ top: mangaVp.clientHeight * 0.8, behavior: "smooth" });
      }
      else if (e.key === "+" || e.key === "=") { document.getElementById("btnMangaZoomIn").click(); }
      else if (e.key === "-") { document.getElementById("btnMangaZoomOut").click(); }
      else if (e.key === "0") { document.getElementById("btnMangaZoomReset").click(); }
      else if (e.key === "F11") { e.preventDefault(); toggleMangaFs(); }
      else if (e.key === "Tab") { e.preventDefault(); state.mangaBarsHidden = !state.mangaBarsHidden; applyMangaAppearance(); }
      else if (e.key === "?" || e.key === "/") { document.getElementById("btnMangaHelp").click(); }
      else if (e.key === "Escape") {
        if (document.fullscreenElement) document.exitFullscreen?.();
        else if (state.mangaBarsHidden) { state.mangaBarsHidden = false; applyMangaAppearance(); }
        else mangaPanel.style.display = "none";
      }
    }
  });

  // ==================== 6. 工具箱三套件 ====================
  function switchToolTab(t) {
    document.querySelectorAll("#toolTabs .seg-tab").forEach(b => b.classList.toggle("active", b.dataset.tool === t));
    ["webp", "gif", "frames"].forEach(k => { document.getElementById(`toolPane-${k}`).style.display = k === t ? "block" : "none"; });
    if (t === "frames") drawRangeSlider();
  }
  document.querySelectorAll("#toolTabs .seg-tab").forEach(btn => { btn.onclick = () => switchToolTab(btn.dataset.tool); });

  function renderFileQueue(boxId, list, onMove, onRemove) {
    const box = document.getElementById(boxId);
    if (!list.length) {
      box.innerHTML = `<div class="empty-state" style="padding:18px">列表为空</div>`;
      return;
    }
    box.innerHTML = "";
    list.forEach((p, idx) => {
      const row = document.createElement("div");
      row.className = "queue-item";
      row.innerHTML = `<span class="queue-item-name"></span><div class="row"></div>`;
      row.querySelector(".queue-item-name").textContent = `${idx + 1}. ${folderNameOf(p)}`;
      row.querySelector(".queue-item-name").title = p;
      const ops = row.querySelector(".row");
      if (onMove) {
        const up = document.createElement("button"); up.className = "btn btn-sm"; up.textContent = "↑"; up.disabled = idx === 0; up.onclick = () => onMove(idx, -1);
        const dn = document.createElement("button"); dn.className = "btn btn-sm"; dn.textContent = "↓"; dn.disabled = idx === list.length - 1; dn.onclick = () => onMove(idx, 1);
        ops.append(up, dn);
      }
      const rm = document.createElement("button"); rm.className = "btn btn-sm btn-danger"; rm.textContent = "移除"; rm.onclick = () => onRemove(idx);
      ops.appendChild(rm);
      box.appendChild(row);
    });
  }

  // ---- A: WebP 转 MP4 ----
  const renderWebpQueue = () => renderFileQueue("webpQueue", state.webpQueue, (i, d) => {
    const j = i + d;
    [state.webpQueue[i], state.webpQueue[j]] = [state.webpQueue[j], state.webpQueue[i]];
    renderWebpQueue();
  }, (i) => { state.webpQueue.splice(i, 1); renderWebpQueue(); });

  document.getElementById("webpMode").onchange = (e) => {
    document.getElementById("webpMergedNameWrap").style.display = e.target.value === "merge" ? "flex" : "none";
  };
  document.getElementById("webpMergedNameWrap").style.display = "none";
  document.getElementById("btnWebpAdd").onclick = async () => {
    const r = await rpc("system.pick_files", { filter: "WebP 动图 (*.webp)|*.webp|所有文件 (*.*)|*.*" });
    if (r.paths?.length) { state.webpQueue.push(...r.paths); renderWebpQueue(); }
  };
  document.getElementById("btnWebpClear").onclick = () => { state.webpQueue = []; renderWebpQueue(); };
  document.getElementById("btnPickWebpOut").onclick = async () => {
    const r = await rpc("system.pick_folder", { initial: document.getElementById("webpOutDir").value });
    if (r.path) document.getElementById("webpOutDir").value = r.path;
  };
  document.getElementById("btnWebpRun").onclick = async () => {
    if (!state.webpQueue.length) return toast("请先添加至少一个 WebP 文件");
    document.getElementById("btnWebpRun").disabled = true;
    document.getElementById("btnWebpCancel").style.display = "inline-block";
    document.getElementById("webpProgressTrack").style.display = "block";
    document.getElementById("webpProgressFill").style.width = "0%";
    document.getElementById("webpProgressText").textContent = "启动 WebP 引擎...";
    document.getElementById("webpResults").style.display = "none";
    try {
      const r = await rpc("tools.start", {
        tool: "webp_convert",
        sources: state.webpQueue,
        merge: document.getElementById("webpMode").value === "merge",
        merged_name: document.getElementById("webpMergedName").value,
        crf: Number(document.getElementById("webpCrf").value),
        background: document.getElementById("webpBg").value,
        out_dir: document.getElementById("webpOutDir").value,
        overwrite: document.getElementById("chkWebpOverwrite").checked
      });
      state.activeJobs.webp = r.job_id;
    } catch (e) {
      document.getElementById("btnWebpRun").disabled = false;
      document.getElementById("btnWebpCancel").style.display = "none";
      toast(e.message);
    }
  };
  document.getElementById("btnWebpCancel").onclick = () => { if (state.activeJobs.webp) rpc("tools.cancel", { job_id: state.activeJobs.webp }); };

  // ---- B: MP4 转 GIF ----
  const renderGifQueue = () => renderFileQueue("gifQueue", state.gifQueue, null, (i) => { state.gifQueue.splice(i, 1); renderGifQueue(); });
  document.getElementById("btnGifAdd").onclick = async () => {
    const r = await rpc("system.pick_files", { filter: "MP4 视频 (*.mp4)|*.mp4|所有文件 (*.*)|*.*" });
    if (r.paths?.length) { state.gifQueue.push(...r.paths); renderGifQueue(); }
  };
  document.getElementById("btnGifClear").onclick = () => { state.gifQueue = []; renderGifQueue(); };
  document.getElementById("btnPickGifOut").onclick = async () => {
    const r = await rpc("system.pick_folder", { initial: document.getElementById("gifOutDir").value });
    if (r.path) document.getElementById("gifOutDir").value = r.path;
  };
  document.getElementById("btnGifRun").onclick = async () => {
    if (!state.gifQueue.length) return toast("请先添加至少一个 MP4 文件");
    document.getElementById("btnGifRun").disabled = true;
    document.getElementById("btnGifCancel").style.display = "inline-block";
    document.getElementById("gifProgressTrack").style.display = "block";
    document.getElementById("gifProgressFill").style.width = "0%";
    document.getElementById("gifProgressText").textContent = "启动 GIF 调色板编码...";
    document.getElementById("gifResults").style.display = "none";
    try {
      const r = await rpc("tools.start", {
        tool: "mp4_to_gif",
        sources: state.gifQueue,
        fps: Number(document.getElementById("gifFps").value),
        width: Number(document.getElementById("gifWidth").value) || null,
        start_text: document.getElementById("gifStartStr").value,
        duration_text: document.getElementById("gifDurStr").value,
        colors: Number(document.getElementById("gifColors").value),
        dither: document.getElementById("gifDither").value,
        infinite_loop: document.getElementById("chkGifLoop").checked,
        overwrite: document.getElementById("chkGifOverwrite").checked,
        out_dir: document.getElementById("gifOutDir").value
      });
      state.activeJobs.gif = r.job_id;
    } catch (e) {
      document.getElementById("btnGifRun").disabled = false;
      document.getElementById("btnGifCancel").style.display = "none";
      toast(e.message);
    }
  };
  document.getElementById("btnGifCancel").onclick = () => { if (state.activeJobs.gif) rpc("tools.cancel", { job_id: state.activeJobs.gif }); };

  // 结果列表 + 弹窗预览复用
  let previewMediaPath = "";
  function openMediaPreviewModal(title, url, localPath, isVideo) {
    previewMediaPath = localPath;
    document.getElementById("mediaPrevTitle").textContent = title;
    const st = document.getElementById("mediaPrevStage");
    st.innerHTML = "";
    if (isVideo) {
      const v = document.createElement("video"); v.controls = true; v.autoplay = true; v.src = url;
      bindInstantNativeVideoToggle(v);
      st.appendChild(v);
    } else {
      const im = document.createElement("img"); im.src = url;
      st.appendChild(im);
    }
    document.getElementById("mediaPreviewModal").classList.add("open");
  }
  document.getElementById("btnMediaPrevClose").onclick = () => {
    const v = document.querySelector("#mediaPrevStage video"); if (v) v.pause();
    document.getElementById("mediaPrevStage").innerHTML = "";
    document.getElementById("mediaPreviewModal").classList.remove("open");
  };
  document.getElementById("btnMediaPrevOpenDir").onclick = () => { if (previewMediaPath) rpc("system.open", { target: previewMediaPath, select: true }); };

  function renderToolResultList(boxId, items, isVideo) {
    const box = document.getElementById(boxId);
    if (!items?.length) { box.style.display = "none"; return; }
    box.style.display = "flex";
    box.innerHTML = "";
    items.forEach(it => {
      const row = document.createElement("div");
      row.className = "queue-item";
      const meta = `${it.width || "?"}×${it.height || "?"} · ${it.frames || "?"}帧 · ${((it.duration_ms || 0) / 1000).toFixed(2)}s`;
      row.innerHTML = `<span class="queue-item-name"></span><div class="row"><button class="btn btn-sm btn-primary btn-prev">预览结果</button><button class="btn btn-sm btn-open">目录</button></div>`;
      row.querySelector(".queue-item-name").textContent = `${folderNameOf(it.output)} (${meta})`;
      row.querySelector(".queue-item-name").title = it.output;
      row.querySelector(".btn-prev").onclick = () => openMediaPreviewModal(folderNameOf(it.output), it.preview_url, it.output, isVideo);
      row.querySelector(".btn-open").onclick = () => rpc("system.open", { target: it.output, select: true });
      box.appendChild(row);
    });
  }

  // ---- C: 导出原始帧（真实视频 + Canvas RangeSlider + FrameSequencePlayer） ----
  const frmVid = document.getElementById("frmSrcVideo");
  bindInstantNativeVideoToggle(frmVid);
  const sliderCanvas = document.getElementById("rangeSliderCanvas");
  const RS_PAD = 14;

  function rsXAt(ms, w) {
    const span = Math.max(1, state.frmMeta.view_out - state.frmMeta.view_in);
    const ratio = Math.max(0, Math.min(1, (ms - state.frmMeta.view_in) / span));
    return RS_PAD + ratio * Math.max(1, w - RS_PAD * 2);
  }
  function rsMsAt(x, w) {
    const span = Math.max(0, state.frmMeta.view_out - state.frmMeta.view_in);
    const ratio = Math.max(0, Math.min(1, (x - RS_PAD) / Math.max(1, w - RS_PAD * 2)));
    return Math.round(state.frmMeta.view_in + ratio * span);
  }

  function updateFramesUiFields() {
    document.getElementById("frmInEdit").value = fmtClockMs(state.frmMeta.in_ms);
    document.getElementById("frmOutEdit").value = fmtClockMs(state.frmMeta.out_ms);
    const durS = Math.max(0, (state.frmMeta.out_ms - state.frmMeta.in_ms) / 1000);
    const est = state.frmMeta.fps > 0 ? Math.round(durS * state.frmMeta.fps) : 0;
    document.getElementById("frmEstimateLabel").textContent = `已选区间：${durS.toFixed(3)} 秒 · 预计导出约 ${est} 帧 (${state.frmMeta.fps.toFixed(2)} fps)`;
    const zoomed = state.frmMeta.view_in > 0 || (state.frmMeta.view_out < state.frmMeta.duration_ms && state.frmMeta.duration_ms > 0);
    document.getElementById("btnFrmZoom").textContent = zoomed ? "全片视图" : "放大选区";
    drawRangeSlider();
  }

  function drawRangeSlider() {
    const rect = sliderCanvas.getBoundingClientRect();
    const w = Math.max(200, Math.round(rect.width || 600));
    const h = 58;
    if (sliderCanvas.width !== w) sliderCanvas.width = w;
    if (sliderCanvas.height !== h) sliderCanvas.height = h;
    const ctx = sliderCanvas.getContext("2d");
    ctx.clearRect(0, 0, w, h);

    const cs = getComputedStyle(document.documentElement);
    const borderCol = cs.getPropertyValue("--border-strong").trim() || "#394252";
    const textMuted = cs.getPropertyValue("--text-tertiary").trim() || "#7C8797";
    const textMain = cs.getPropertyValue("--text-primary").trim() || "#F1F4F8";
    const accent = cs.getPropertyValue("--accent").trim() || "#2B7AE4";

    const cy = 36;
    const trackW = Math.max(1, w - RS_PAD * 2);

    // 精密刻度尺（Top Ruler Ticks）
    const ticks = 40;
    for (let i = 0; i <= ticks; i++) {
      const tx = RS_PAD + (i / ticks) * trackW;
      const major = i % 10 === 0;
      const mid = i % 5 === 0;
      ctx.strokeStyle = major ? borderCol : textMuted;
      ctx.globalAlpha = major ? 0.85 : (mid ? 0.5 : 0.25);
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(tx, major ? 13 : (mid ? 16 : 19));
      ctx.lineTo(tx, 23);
      ctx.stroke();
    }
    ctx.globalAlpha = 1;

    // 凹槽轨道底框
    ctx.fillStyle = cs.getPropertyValue("--bg-chassis").trim() || "#0F1216";
    ctx.fillRect(RS_PAD, cy - 4, trackW, 8);
    ctx.strokeStyle = borderCol;
    ctx.lineWidth = 1;
    ctx.strokeRect(RS_PAD + 0.5, cy - 3.5, trackW - 1, 7);

    if (state.frmMeta.duration_ms <= 0) {
      ctx.fillStyle = textMuted;
      ctx.font = "11px monospace";
      ctx.fillText("TIMELINE STANDBY — LOAD VIDEO TO CALIBRATE", RS_PAD + 8, cy + 19);
      return;
    }

    const xin = rsXAt(state.frmMeta.in_ms, w);
    const xout = rsXAt(state.frmMeta.out_ms, w);
    const xhead = rsXAt(state.frmMeta.pos_ms, w);

    // 顶部标尺时间码读数（完全避开播放头准星）
    ctx.fillStyle = textMuted;
    ctx.font = "9.5px monospace";
    const t0Label = fmtMmSs(state.frmMeta.view_in);
    const tMidLabel = fmtMmSs((state.frmMeta.view_in + state.frmMeta.view_out) / 2);
    const t1Label = fmtMmSs(state.frmMeta.view_out);
    ctx.fillText(t0Label, RS_PAD + 2, 10);
    ctx.fillText(tMidLabel, w / 2 - 14, 10);
    ctx.fillText(t1Label, w - RS_PAD - 34, 10);

    // 选区亮带
    ctx.fillStyle = accent;
    ctx.fillRect(xin, cy - 3, Math.max(2, xout - xin), 6);

    // 播放头垂线及轨道上方倒三角游标（不干扰顶部文字）
    ctx.fillStyle = textMain;
    ctx.fillRect(xhead - 1, 24, 2, h - 28);
    ctx.beginPath();
    ctx.moveTo(xhead - 4.5, 22);
    ctx.lineTo(xhead + 4.5, 22);
    ctx.lineTo(xhead, 27);
    ctx.closePath();
    ctx.fill();

    // CNC 硬件方拨片滑块 (IN 绿 / OUT 红)
    const drawHandle = (x, color, label) => {
      const hw = 12, hh = 20;
      ctx.fillStyle = color;
      ctx.beginPath();
      ctx.roundRect ? ctx.roundRect(x - hw / 2, cy - hh / 2, hw, hh, 3) : ctx.rect(x - hw / 2, cy - hh / 2, hw, hh);
      ctx.fill();
      ctx.strokeStyle = "#FFFFFF";
      ctx.lineWidth = 1.5;
      ctx.stroke();
      // 拨片防滑竖纹
      ctx.fillStyle = "rgba(255,255,255,0.75)";
      ctx.fillRect(x - 1.5, cy - 5, 1, 10);
      ctx.fillRect(x + 0.5, cy - 5, 1, 10);
      // 底部标牌
      ctx.fillStyle = color;
      ctx.font = "bold 9.5px monospace";
      ctx.fillText(label, x - 6, h - 3);
    };
    drawHandle(xin, "#10B981", "IN");
    drawHandle(xout, "#EF4444", "OUT");
  }

  sliderCanvas.addEventListener("mousedown", (e) => {
    if (state.frmMeta.duration_ms <= 0) return;
    sliderCanvas.focus();
    const rect = sliderCanvas.getBoundingClientRect();
    const x = e.clientX - rect.left;
    const xin = rsXAt(state.frmMeta.in_ms, rect.width);
    const xout = rsXAt(state.frmMeta.out_ms, rect.width);
    if (Math.abs(x - xin) <= 12 && Math.abs(x - xin) <= Math.abs(x - xout)) {
      state.frmMeta.dragging = "in"; state.frmMeta.activeHandle = "in";
    } else if (Math.abs(x - xout) <= 12) {
      state.frmMeta.dragging = "out"; state.frmMeta.activeHandle = "out";
    } else {
      state.frmMeta.dragging = "head";
      const ms = rsMsAt(x, rect.width);
      state.frmMeta.pos_ms = ms;
      frmVid.currentTime = ms / 1000;
      drawRangeSlider();
    }
  });
  window.addEventListener("mousemove", (e) => {
    if (!state.frmMeta.dragging) return;
    const rect = sliderCanvas.getBoundingClientRect();
    const ms = rsMsAt(e.clientX - rect.left, rect.width);
    if (state.frmMeta.dragging === "in") {
      state.frmMeta.in_ms = Math.min(ms, Math.max(0, state.frmMeta.out_ms - 50));
      state.frmMeta.pos_ms = state.frmMeta.in_ms;
      frmVid.currentTime = state.frmMeta.in_ms / 1000;
    } else if (state.frmMeta.dragging === "out") {
      state.frmMeta.out_ms = Math.max(ms, Math.min(state.frmMeta.duration_ms, state.frmMeta.in_ms + 50));
      state.frmMeta.pos_ms = state.frmMeta.out_ms;
      frmVid.currentTime = state.frmMeta.out_ms / 1000;
    } else {
      state.frmMeta.pos_ms = ms;
      frmVid.currentTime = ms / 1000;
    }
    updateFramesUiFields();
  });
  window.addEventListener("mouseup", () => { state.frmMeta.dragging = null; });
  sliderCanvas.addEventListener("keydown", (e) => {
    if (state.frmMeta.duration_ms <= 0 || (e.key !== "ArrowLeft" && e.key !== "ArrowRight")) return;
    e.preventDefault();
    const step = state.frmMeta.fps > 0 ? Math.round(1000 / state.frmMeta.fps) : 33;
    const d = e.key === "ArrowRight" ? step : -step;
    if (state.frmMeta.activeHandle === "in") {
      state.frmMeta.in_ms = Math.max(0, Math.min(state.frmMeta.out_ms - 50, state.frmMeta.in_ms + d));
      frmVid.currentTime = state.frmMeta.in_ms / 1000;
    } else {
      state.frmMeta.out_ms = Math.min(state.frmMeta.duration_ms, Math.max(state.frmMeta.in_ms + 50, state.frmMeta.out_ms + d));
      frmVid.currentTime = state.frmMeta.out_ms / 1000;
    }
    updateFramesUiFields();
  });

  frmVid.ontimeupdate = () => {
    if (state.frmMeta.dragging) return;
    state.frmMeta.pos_ms = Math.round((frmVid.currentTime || 0) * 1000);
    if (state.frmMeta.stopAtOut && state.frmMeta.pos_ms >= state.frmMeta.out_ms) {
      state.frmMeta.stopAtOut = false;
      frmVid.pause();
    }
    drawRangeSlider();
  };

  async function loadFramesSourceVideo(path) {
    document.getElementById("frmInputPath").value = path;
    try {
      const r = await rpc("tools.probe", { input: path });
      const m = r.meta;
      state.frmMeta.duration_ms = m.duration_ms || 0;
      state.frmMeta.fps = m.fps > 0 ? m.fps : 30;
      state.frmMeta.in_ms = 0;
      state.frmMeta.out_ms = Math.min(m.duration_ms || 0, 10000) || m.duration_ms;
      state.frmMeta.view_in = 0;
      state.frmMeta.view_out = m.duration_ms || 0;
      state.frmMeta.pos_ms = 0;
      frmVid.src = r.preview_url;
      const veil = document.getElementById("frmEmptyVeil");
      if (veil && r.preview_url) veil.style.display = "none";
      else if (veil) veil.querySelector("span").textContent = `SOURCE LINKED // ${folderNameOf(path)} (${m.width}×${m.height})`;
      document.getElementById("frmVideoMetaLabel").textContent = `${folderNameOf(path)} · ${m.width}×${m.height} · ${((m.duration_ms || 0) / 1000).toFixed(2)}s · ${state.frmMeta.fps.toFixed(2)} fps`;
      const stem = folderNameOf(path).replace(/\.[^.]+$/, "");
      document.getElementById("frmOutDir").value = `${parentDirOf(path)}\\${stem}_frames`;
      updateFramesUiFields();
    } catch (e) { toast(e.message); }
  }

  document.getElementById("btnPickFrmVideo").onclick = async () => {
    const r = await rpc("system.pick_file", { filter: "视频文件 (*.mp4;*.mkv;*.mov;*.webm;*.avi)|*.mp4;*.mkv;*.mov;*.webm;*.avi|所有文件 (*.*)|*.*" });
    if (r.path) await loadFramesSourceVideo(r.path);
  };
  document.getElementById("btnPickFrmOut").onclick = async () => {
    const r = await rpc("system.pick_folder", { initial: document.getElementById("frmOutDir").value });
    if (r.path) document.getElementById("frmOutDir").value = r.path;
  };
  document.getElementById("frmFmt").onchange = (e) => {
    document.getElementById("frmLevelWrap").style.display = e.target.value === "bmp" ? "none" : "flex";
  };
  document.getElementById("btnFrmGoIn").onclick = () => { frmVid.currentTime = state.frmMeta.in_ms / 1000; };
  document.getElementById("btnFrmGoOut").onclick = () => { frmVid.currentTime = state.frmMeta.out_ms / 1000; };
  document.getElementById("btnFrmSetIn").onclick = () => {
    const ms = Math.round((frmVid.currentTime || 0) * 1000);
    if (ms >= state.frmMeta.out_ms) return toast("起点必须早于终点");
    state.frmMeta.in_ms = ms;
    updateFramesUiFields();
  };
  document.getElementById("btnFrmSetOut").onclick = () => {
    const ms = Math.round((frmVid.currentTime || 0) * 1000);
    if (ms <= state.frmMeta.in_ms) return toast("终点必须晚于起点");
    state.frmMeta.out_ms = ms;
    updateFramesUiFields();
  };
  document.getElementById("frmInEdit").onchange = (e) => {
    const ms = parseTimeToMs(e.target.value);
    if (ms !== null && ms < state.frmMeta.out_ms) { state.frmMeta.in_ms = ms; frmVid.currentTime = ms / 1000; updateFramesUiFields(); }
    else updateFramesUiFields();
  };
  document.getElementById("frmOutEdit").onchange = (e) => {
    const ms = parseTimeToMs(e.target.value);
    if (ms !== null && ms > state.frmMeta.in_ms && ms <= state.frmMeta.duration_ms) { state.frmMeta.out_ms = ms; frmVid.currentTime = ms / 1000; updateFramesUiFields(); }
    else updateFramesUiFields();
  };
  document.getElementById("btnFrmPlaySel").onclick = () => {
    if (!frmVid.src) return;
    state.frmMeta.stopAtOut = true;
    frmVid.currentTime = state.frmMeta.in_ms / 1000;
    frmVid.play().catch(() => {});
  };
  document.getElementById("btnFrmZoom").onclick = () => {
    if (state.frmMeta.duration_ms <= 0) return;
    const zoomed = state.frmMeta.view_in > 0 || state.frmMeta.view_out < state.frmMeta.duration_ms;
    if (zoomed) {
      state.frmMeta.view_in = 0; state.frmMeta.view_out = state.frmMeta.duration_ms;
    } else {
      const span = Math.max(500, state.frmMeta.out_ms - state.frmMeta.in_ms);
      state.frmMeta.view_in = Math.max(0, Math.round(state.frmMeta.in_ms - span * 0.5));
      state.frmMeta.view_out = Math.min(state.frmMeta.duration_ms, Math.round(state.frmMeta.out_ms + span * 0.5));
    }
    updateFramesUiFields();
  };

  document.getElementById("btnFrmExport").onclick = async () => {
    const input = document.getElementById("frmInputPath").value.trim();
    if (!input) return toast("请先选择视频文件");
    document.getElementById("btnFrmExport").disabled = true;
    document.getElementById("btnFrmCancel").style.display = "inline-block";
    document.getElementById("frmProgressTrack").style.display = "block";
    document.getElementById("frmProgressFill").style.width = "0%";
    document.getElementById("frmProgressText").textContent = "开始精确导帧...";
    try {
      const r = await rpc("tools.start", {
        tool: "raw_frames",
        input,
        out_dir: document.getElementById("frmOutDir").value.trim(),
        start_sec: state.frmMeta.in_ms / 1000,
        end_sec: state.frmMeta.out_ms / 1000,
        format: document.getElementById("frmFmt").value,
        compression_level: Number(document.getElementById("frmLevel").value) || 1
      });
      state.activeJobs.frames = r.job_id;
    } catch (e) {
      document.getElementById("btnFrmExport").disabled = false;
      document.getElementById("btnFrmCancel").style.display = "none";
      toast(e.message);
    }
  };
  document.getElementById("btnFrmCancel").onclick = () => { if (state.activeJobs.frames) rpc("tools.cancel", { job_id: state.activeJobs.frames }); };

  // FrameSequencePlayer 弹窗
  function showFpFrame(idx) {
    const files = state.fpState.files;
    if (!files.length) return;
    state.fpState.idx = (idx + files.length) % files.length;
    document.getElementById("fpImg").src = files[state.fpState.idx];
    document.getElementById("fpSlider").value = String(state.fpState.idx);
    const fps = state.fpState.fps || 24;
    const curS = (state.fpState.idx / fps).toFixed(2);
    const totS = (files.length / fps).toFixed(2);
    document.getElementById("fpInfoLabel").textContent = `${state.fpState.idx + 1}/${files.length} 帧 · ${curS}s/${totS}s · ${fps.toFixed(1)}fps`;
  }
  function toggleFpPlay() {
    if (state.fpState.timer) {
      clearInterval(state.fpState.timer); state.fpState.timer = null;
      document.getElementById("btnFpPlay").textContent = "播放";
    } else {
      const interval = Math.max(15, Math.round(1000 / Math.max(1, state.fpState.fps || 24)));
      document.getElementById("btnFpPlay").textContent = "暂停";
      state.fpState.timer = setInterval(() => showFpFrame(state.fpState.idx + 1), interval);
    }
  }
  function closeFpModal() {
    if (state.fpState.timer) { clearInterval(state.fpState.timer); state.fpState.timer = null; }
    document.getElementById("btnFpPlay").textContent = "播放";
    document.getElementById("framePlayerModal").classList.remove("open");
  }
  function openFrameSequencePlayer(data) {
    state.fpState.files = data.frame_urls || [];
    state.fpState.fps = data.fps > 0 ? data.fps : 24;
    state.fpState.outDir = data.out_dir || "";
    const sl = document.getElementById("fpSlider");
    sl.max = String(Math.max(0, state.fpState.files.length - 1));
    document.getElementById("fpTitle").textContent = `原始帧回放 (${state.fpState.files.length} 帧)`;
    showFpFrame(0);
    document.getElementById("framePlayerModal").classList.add("open");
  }
  document.getElementById("btnFpPlay").onclick = toggleFpPlay;
  document.getElementById("btnFpPrev").onclick = () => showFpFrame(state.fpState.idx - 1);
  document.getElementById("btnFpNext").onclick = () => showFpFrame(state.fpState.idx + 1);
  document.getElementById("fpSlider").oninput = (e) => showFpFrame(Number(e.target.value));
  document.getElementById("btnFpClose").onclick = closeFpModal;
  document.getElementById("btnFpOpenDir").onclick = () => { if (state.fpState.outDir) rpc("system.open", { target: state.fpState.outDir }); };
  document.getElementById("btnFrmOpenOut").onclick = () => { if (state.fpState.outDir) rpc("system.open", { target: state.fpState.outDir }); };
  document.getElementById("btnFrmReopenPlayer").onclick = () => { if (state.fpState.files.length) document.getElementById("framePlayerModal").classList.add("open"); };

  // 工具后台推送进度 & 结束分发
  function onToolProgressEvent(ev) {
    const pct = ev.total > 0 ? Math.min(100, Math.round((ev.done * 100) / ev.total)) : 0;
    if (ev.job_id === state.activeJobs.webp) {
      document.getElementById("webpProgressFill").style.width = `${pct}%`;
      document.getElementById("webpProgressText").textContent = ev.message || "处理中...";
    } else if (ev.job_id === state.activeJobs.gif) {
      document.getElementById("gifProgressFill").style.width = `${pct}%`;
      document.getElementById("gifProgressText").textContent = ev.message || "处理中...";
    } else if (ev.job_id === state.activeJobs.frames) {
      document.getElementById("frmProgressFill").style.width = `${pct}%`;
      document.getElementById("frmProgressText").textContent = ev.message || "导帧中...";
    } else if (ev.job_id === state.activeJobs.ffmpeg) {
      const wrap = document.getElementById("ffmpegProgressWrap");
      wrap.style.display = "block";
      wrap.className = "ffmpeg-progress-wrap is-run";
      document.getElementById("ffmpegProgressFill").style.width = `${ev.total > 0 ? pct : 12}%`;
      document.getElementById("ffmpegProgressText").textContent = ev.message || "下载中...";
    }
  }

  function onToolDoneEvent(ev) {
    if (ev.tool === "webp_convert") {
      state.activeJobs.webp = "";
      document.getElementById("btnWebpRun").disabled = false;
      document.getElementById("btnWebpCancel").style.display = "none";
      if (!ev.ok) {
        document.getElementById("webpProgressText").textContent = `错误：${ev.error}`;
        toast(ev.error);
      } else {
        document.getElementById("webpProgressFill").style.width = "100%";
        const errNote = ev.data.failed ? `（失败 ${ev.data.failed}：${(ev.data.errors || [])[0] || ""}）` : "";
        document.getElementById("webpProgressText").textContent = `完成 ${ev.data.succeeded} 项 ${errNote}`;
        renderToolResultList("webpResults", ev.data.results, true);
        toast("WebP 转 MP4 完成");
      }
    } else if (ev.tool === "mp4_to_gif") {
      state.activeJobs.gif = "";
      document.getElementById("btnGifRun").disabled = false;
      document.getElementById("btnGifCancel").style.display = "none";
      if (!ev.ok) {
        document.getElementById("gifProgressText").textContent = `错误：${ev.error}`;
        toast(ev.error);
      } else {
        document.getElementById("gifProgressFill").style.width = "100%";
        const errNote = ev.data.failed ? `（失败 ${ev.data.failed}：${(ev.data.errors || [])[0] || ""}）` : "";
        document.getElementById("gifProgressText").textContent = `完成 ${ev.data.succeeded} 项 ${errNote}`;
        renderToolResultList("gifResults", ev.data.results, false);
        toast("MP4 转 GIF 完成");
      }
    } else if (ev.tool === "raw_frames") {
      state.activeJobs.frames = "";
      document.getElementById("btnFrmExport").disabled = false;
      document.getElementById("btnFrmCancel").style.display = "none";
      if (!ev.ok) {
        document.getElementById("frmProgressText").textContent = `错误：${ev.error}`;
        toast(ev.error);
      } else {
        document.getElementById("frmProgressFill").style.width = "100%";
        document.getElementById("frmProgressText").textContent = `已导出 ${ev.data.frames} 帧（用时 ${ev.data.elapsed_secs.toFixed(1)}s）→ ${ev.data.out_dir}`;
        document.getElementById("btnFrmOpenOut").style.display = "inline-block";
        document.getElementById("btnFrmReopenPlayer").style.display = "inline-block";
        openFrameSequencePlayer(ev.data);
      }
    } else if (ev.tool === "download_ffmpeg") {
      state.activeJobs.ffmpeg = "";
      document.getElementById("btnDownloadFfmpeg").disabled = false;
      document.getElementById("btnCancelFfmpeg").style.display = "none";
      const wrap = document.getElementById("ffmpegProgressWrap");
      const fill = document.getElementById("ffmpegProgressFill");
      const txt = document.getElementById("ffmpegProgressText");
      pollLogs();
      syncLogPollingTimer();
      if (!ev.ok) {
        wrap.style.display = "block";
        wrap.className = "ffmpeg-progress-wrap is-err";
        txt.textContent = ev.error || "下载失败";
        document.getElementById("ffmpegPathDesc").textContent = ev.error || "下载失败";
        toast(ev.error || "下载失败");
      } else {
        wrap.style.display = "block";
        wrap.className = "ffmpeg-progress-wrap is-done";
        fill.style.width = "100%";
        state.ffmpegPath = ev.data?.ffmpeg_path || state.ffmpegPath;
        document.getElementById("ffmpegPathDesc").textContent = `已就绪：${state.ffmpegPath}`;
        txt.textContent = "FFmpeg 安装完成（可点击「查看日志」查看镜像速率与耗时记录）";
        updateRailTelemetry();
        toast("FFmpeg 安装完成");
      }
    }
  }

  // ==================== 7. 设置与分字段 Cookie 配置 ====================
  let editingCookieKey = "";
  let editingCookieCfgField = "";

  function parseCookiePairs(raw) {
    const map = {};
    for (const seg of String(raw || "").split(";")) {
      const idx = seg.indexOf("=");
      if (idx > 0) map[seg.slice(0, idx).trim()] = seg.slice(idx + 1).trim();
    }
    return map;
  }

  function openCookieDialog(platKey, label, cfgField) {
    editingCookieKey = platKey;
    editingCookieCfgField = cfgField;
    const spec = COOKIE_SPECS[platKey] || { guide: "请粘贴完整 Cookie：", fields: [] };
    document.getElementById("cookieModalTitle").textContent = `配置 ${label} Cookie`;
    document.getElementById("cookieModalGuide").textContent = spec.guide;
    const rawCurrent = state.config[cfgField] || "";
    const rawInp = document.getElementById("cookieModalInput");
    rawInp.value = rawCurrent;

    const wrap = document.getElementById("cookieFieldList");
    wrap.innerHTML = "";
    const kv = parseCookiePairs(rawCurrent);
    const fieldInputs = {};
    spec.fields.forEach(([name, hint, required]) => {
      const box = document.createElement("div");
      box.innerHTML = `<div style="font-size:12px;font-weight:600;margin-bottom:3px"></div><input class="input mono" style="width:100%" />`;
      box.children[0].textContent = `${name}${required ? "（必填）" : "（可选）"}`;
      const inp = box.children[1];
      inp.placeholder = hint;
      inp.value = kv[name] || "";
      inp.oninput = () => {
        const merged = { ...parseCookiePairs(rawInp.value) };
        spec.fields.forEach(([fn]) => {
          const val = (fieldInputs[fn]?.value || "").trim();
          if (val) merged[fn] = val;
          else delete merged[fn];
        });
        rawInp.value = Object.entries(merged).map(([k, v]) => `${k}=${v}`).join("; ");
      };
      fieldInputs[name] = inp;
      wrap.appendChild(box);
    });
    rawInp.oninput = () => {
      const nextKv = parseCookiePairs(rawInp.value);
      spec.fields.forEach(([fn]) => {
        if (fieldInputs[fn]) fieldInputs[fn].value = nextKv[fn] || "";
      });
    };
    document.getElementById("cookieModal").classList.add("open");
  }

  document.getElementById("btnCookieClose").onclick = () => document.getElementById("cookieModal").classList.remove("open");
  document.getElementById("btnCookieSave").onclick = async () => {
    if (!editingCookieCfgField) return;
    state.config[editingCookieCfgField] = document.getElementById("cookieModalInput").value.trim();
    document.getElementById("cookieModal").classList.remove("open");
    await persistSettings(false);
    toast(`${editingCookieKey.toUpperCase()} Cookie 已更新`);
  };

  /** 把 VideoInfo.source 转成界面标签：内置平台用固定码，未知来源取域名主干。 */
  function sourceLabel(source) {
    const s = String(source || "").trim().toLowerCase();
    const known = {
      douyin: "DY", bilibili: "BILI", x: "X", instagram: "IG",
      xiaohongshu: "XHS", youtube: "YT", pornhub: "PH",
      hanime1: "HN", jmcomic: "JM"
    };
    if (known[s]) return known[s];
    const host = s.replace(/^https?:\/\//, "").split("/")[0].replace(/^www\./, "");
    const main = (host.split(".")[0] || host).replace(/[^a-z0-9]/g, "");
    return (main.slice(0, 10) || "WEB").toUpperCase();
  }

  const PLAT_CODES = {
    douyin: "DY", bilibili: "BILI", x: "X", instagram: "IG",
    xiaohongshu: "XHS", youtube: "YT", jmcomic: "JM"
  };

  function renderAccounts() {
    const wrap = document.getElementById("accountRows");
    wrap.innerHTML = "";
    PLATFORMS.forEach(([key, label, cfgField]) => {
      const st = state.accounts[key] || {};
      const ledCls = st.profile ? "live" : (st.cookie ? "warn" : "");
      const statusText = st.profile ? "EDGE SESSION" : (st.cookie ? "COOKIE" : "EMPTY");
      const code = PLAT_CODES[key] || key.slice(0, 3).toUpperCase();
      const row = document.createElement("div");
      row.className = "account-slot";
      row.innerHTML = `<div class="account-slot-left"><span class="plat-badge">${code}</span><div style="min-width:0"><div class="setting-label">${label}</div><div class="setting-desc account-st-line"><span class="led-dot ${ledCls}"></span><span>${statusText}</span></div></div></div><div class="row"><button class="btn btn-sm btn-login">登录</button><button class="btn btn-sm btn-ck">Cookie</button></div>`;
      row.querySelector(".btn-login").onclick = async () => {
        toast(`正在拉起 Edge 登录 ${label}...`);
        try {
          const r = await rpc("settings.login_site", { platform: key });
          state.accounts = r.accounts || state.accounts;
          if (r.config) state.config = r.config;
          renderAccounts();
          toast(r.message);
        } catch (e) { toast(e.message); }
      };
      row.querySelector(".btn-ck").onclick = () => openCookieDialog(key, label, cfgField);
      wrap.appendChild(row);
    });
  }

  function initAccentSwatches() {
    const wrap = document.getElementById("accentSwatches");
    ACCENTS.forEach(([key, color]) => {
      const b = document.createElement("button");
      b.className = "swatch";
      b.dataset.key = key;
      b.style.background = color;
      b.onclick = () => { state.config.accent_color = key; applyVisualConfig(state.config); persistSettings(true); };
      wrap.appendChild(b);
    });
  }

  function fillSettingsForm(c, proxyDesc, ffmpegPath) {
    document.getElementById("cfgTheme").value = ["dark", "light", "auto"].includes(c.theme) ? c.theme : "dark";
    document.getElementById("cfgMica").checked = !!c.mica_effect;
    document.getElementById("cfgReduceMotion").checked = !!c.reduce_motion;
    document.getElementById("cfgDownloadPath").value = c.download_path || "";
    document.getElementById("cfgSegmentDownload").checked = c.segment_download !== false;
    document.getElementById("cfgMaxConcurrent").value = c.max_concurrent || 3;
    document.getElementById("cfgConns").value = c.segment_connections || 8;
    document.getElementById("cfgNaming").value = c.naming_rule || "unique_id";
    document.getElementById("cfgAuthorDir").checked = !!c.create_author_folder;
    document.getElementById("cfgDlCover").checked = !!c.download_cover;
    document.getElementById("cfgAutoCopy").checked = !!c.auto_copy_file;
    document.getElementById("cfgClipboardSniff").checked = c.clipboard_sniff !== false;
    document.getElementById("cfgProxyMode").value = c.proxy_mode || "system";
    document.getElementById("cfgProxyVal").value = c.proxy_value || "";
    document.getElementById("proxyDescLabel").textContent = proxyDesc || "";
    document.getElementById("ffmpegPathDesc").textContent = ffmpegPath ? `已就绪：${ffmpegPath}` : "未安装（B 站/YouTube 高画质合流及工具箱需要）";
    document.getElementById("aboutVersionLabel").textContent = `视频下载器 v${state.version}`;
    document.getElementById("aboutLogDesc").textContent = state.logPath ? `${state.logPath}（解析与下载的关键节点都在这里）` : "日志目录可用";
  }

  async function persistSettings(silent = false) {
    const next = {
      ...state.config,
      theme: document.getElementById("cfgTheme").value,
      mica_effect: document.getElementById("cfgMica").checked,
      reduce_motion: document.getElementById("cfgReduceMotion").checked,
      download_path: document.getElementById("cfgDownloadPath").value.trim(),
      segment_download: document.getElementById("cfgSegmentDownload").checked,
      max_concurrent: Number(document.getElementById("cfgMaxConcurrent").value) || 3,
      segment_connections: Number(document.getElementById("cfgConns").value) || 8,
      naming_rule: document.getElementById("cfgNaming").value,
      create_author_folder: document.getElementById("cfgAuthorDir").checked,
      download_cover: document.getElementById("cfgDlCover").checked,
      auto_copy_file: document.getElementById("cfgAutoCopy").checked,
      clipboard_sniff: document.getElementById("cfgClipboardSniff").checked,
      proxy_mode: document.getElementById("cfgProxyMode").value,
      proxy_value: document.getElementById("cfgProxyVal").value.trim(),
    };
    try {
      const r = await rpc("settings.update", { config: next });
      state.config = r.config;
      if (r.system_theme) state.systemTheme = r.system_theme;
      if (r.resolved_theme) state.resolvedTheme = r.resolved_theme;
      state.accounts = r.accounts || state.accounts;
      state.proxyDesc = r.proxy_desc || state.proxyDesc;
      applyVisualConfig(state.config);
      document.getElementById("proxyDescLabel").textContent = r.proxy_desc;
      renderAccounts();
      if (!silent) toast("设置已保存并立即生效");
    } catch (e) { toast(e.message); }
  }

  // 即时保存绑定
  ["cfgTheme", "cfgMica", "cfgReduceMotion", "cfgSegmentDownload", "cfgMaxConcurrent", "cfgConns", "cfgNaming", "cfgAuthorDir", "cfgDlCover", "cfgAutoCopy", "cfgClipboardSniff", "cfgProxyMode"].forEach(id => {
    document.getElementById(id).onchange = () => persistSettings(true);
  });
  document.getElementById("btnSaveSettings").onclick = () => persistSettings(false);
  document.getElementById("btnPickDlPath").onclick = async () => {
    const r = await rpc("system.pick_folder", { initial: document.getElementById("cfgDownloadPath").value });
    if (r.path) { document.getElementById("cfgDownloadPath").value = r.path; await persistSettings(false); }
  };
  document.getElementById("btnReprobeProxy").onclick = async () => {
    const r = await rpc("settings.probe_proxy");
    state.proxyDesc = r.proxy_desc || "";
    document.getElementById("proxyDescLabel").textContent = r.proxy_desc;
    updateRailTelemetry();
    toast("代理探活完成");
  };
  document.getElementById("btnDownloadFfmpeg").onclick = async () => {
    const dlBtn = document.getElementById("btnDownloadFfmpeg");
    const cancelBtn = document.getElementById("btnCancelFfmpeg");
    const wrap = document.getElementById("ffmpegProgressWrap");
    const fill = document.getElementById("ffmpegProgressFill");
    const txt = document.getElementById("ffmpegProgressText");
    dlBtn.disabled = true;
    cancelBtn.style.display = "inline-flex";
    wrap.style.display = "block";
    wrap.className = "ffmpeg-progress-wrap is-run";
    fill.style.width = "8%";
    txt.textContent = "正在启动下载任务...";
    document.getElementById("ffmpegPathDesc").textContent = "正在后台下载并解压 ffmpeg 组件...";
    try {
      const r = await rpc("tools.start", { tool: "download_ffmpeg" });
      state.activeJobs.ffmpeg = r.job_id;
      await pollLogs();
      syncLogPollingTimer();
    } catch (err) {
      state.activeJobs.ffmpeg = "";
      dlBtn.disabled = false;
      cancelBtn.style.display = "none";
      wrap.className = "ffmpeg-progress-wrap is-err";
      txt.textContent = err.message;
      document.getElementById("ffmpegPathDesc").textContent = err.message;
      toast(err.message);
      syncLogPollingTimer();
    }
  };
  document.getElementById("btnCancelFfmpeg").onclick = async () => {
    if (!state.activeJobs.ffmpeg) return;
    document.getElementById("ffmpegProgressText").textContent = "正在取消下载...";
    await rpc("tools.cancel", { job_id: state.activeJobs.ffmpeg });
  };
  document.getElementById("btnToggleFfmpegLog").onclick = async () => {
    const btn = document.getElementById("btnToggleFfmpegLog");
    const dr = document.getElementById("ffmpegLogDrawer");
    const open = dr.style.display === "none";
    dr.style.display = open ? "block" : "none";
    btn.classList.toggle("btn-primary", open);
    if (open) {
      rebuildLogBox("ffmpegLogBox", matchFfmpegFilter);
      await pollLogs();
      dr.scrollIntoView({ behavior: "smooth", block: "nearest" });
    }
    syncLogPollingTimer();
  };
  document.getElementById("chkFfmpegLogOnly").onchange = () => {
    rebuildLogBox("ffmpegLogBox", matchFfmpegFilter);
  };
  document.getElementById("btnCopyFfmpegLogs").onclick = () => copyLogTextFrom("ffmpegLogBox");
  document.getElementById("btnOpenFfmpegLogFile").onclick = openAppLogFile;
  document.getElementById("btnOpenAboutLogFile").onclick = openAppLogFile;
  document.querySelectorAll(".btn-open-tool").forEach(btn => {
    btn.onclick = () => { switchPage("tools"); switchToolTab(btn.dataset.tool); };
  });
  document.getElementById("btnOpenAboutLogDir").onclick = () => {
    const target = state.logDir || state.logPath;
    if (target) rpc("system.open", { target });
    else toast("日志目录尚不存在");
  };

  // ==================== 启动初始化 ====================
  initAccentSwatches();
  // ==================== 解析内核热更新 ====================
  async function refreshCoreStatus() {
    const el = document.getElementById("coreVerDesc");
    if (!el) return;
    try {
      const s = await rpc("core.status");
      const parts = (s.packages || []).map(p => `${p.name} ${p.installed || "未安装"}`);
      el.textContent = `Python ${s.python} · ${parts.join(" · ")}${s.override_exists ? "（已启用覆盖版本）" : ""}`;
    } catch (e) {
      el.textContent = "读取失败：" + (e.message || e);
    }
  }

  const coreTip = () => document.getElementById("coreStatusText");

  document.getElementById("btnCoreCheck").onclick = async (ev) => {
    const btn = ev.currentTarget;
    btn.disabled = true;
    coreTip().textContent = "正在连接 PyPI 检查版本...";
    try {
      const r = await rpc("core.check");
      const ups = (r.packages || []).filter(p => p.update_available);
      const errs = (r.packages || []).filter(p => p.error);
      if (ups.length) {
        coreTip().textContent = "发现新版本：" + ups.map(p => `${p.name} ${p.installed || "未安装"} → ${p.latest}`).join("；");
        document.getElementById("btnCoreInstall").style.display = "";
      } else if (errs.length) {
        coreTip().textContent = "检查失败：" + errs.map(p => `${p.name}：${p.error}`).join("；");
        document.getElementById("btnCoreInstall").style.display = "none";
      } else {
        coreTip().textContent = "已是最新版本。";
        document.getElementById("btnCoreInstall").style.display = "none";
      }
    } catch (e) {
      coreTip().textContent = "检查失败：" + (e.message || e);
    } finally {
      btn.disabled = false;
    }
  };

  document.getElementById("btnCoreInstall").onclick = async (ev) => {
    const btn = ev.currentTarget;
    btn.disabled = true;
    coreTip().textContent = "正在下载并校验解析内核...";
    try {
      const r = await rpc("core.install");
      const ups = r.updated || [];
      const errs = r.errors || [];
      if (ups.length) {
        coreTip().textContent = "更新完成：" + ups.map(p => `${p.name} ${p.from || "未安装"} → ${p.to}`).join("；") + "（解析内核已重启）";
      } else if (errs.length) {
        coreTip().textContent = "更新失败：" + errs.map(p => `${p.name}：${p.error}`).join("；");
      } else {
        coreTip().textContent = "已是最新，无需更新。";
      }
      document.getElementById("btnCoreInstall").style.display = "none";
      refreshCoreStatus();
    } catch (e) {
      coreTip().textContent = "更新失败：" + (e.message || e);
    } finally {
      btn.disabled = false;
    }
  };

  document.getElementById("btnCoreRollback").onclick = async (ev) => {
    const btn = ev.currentTarget;
    btn.disabled = true;
    coreTip().textContent = "正在恢复内置版本...";
    try {
      const r = await rpc("core.rollback");
      coreTip().textContent = (r.removed || []).length ? `已恢复内置版本（删除 ${r.removed.length} 个覆盖包，解析内核已重启）` : "当前没有覆盖版本。";
      refreshCoreStatus();
    } catch (e) {
      coreTip().textContent = "恢复失败：" + (e.message || e);
    } finally {
      btn.disabled = false;
    }
  };

  rpc("app.init").then(data => {
    refreshCoreStatus();
    state.version = data.version || "2.1.1";
    state.config = data.config || {};
    state.systemTheme = data.system_theme || "dark";
    state.resolvedTheme = data.resolved_theme || "dark";
    state.accounts = data.accounts || {};
    state.tasks = data.tasks || [];
    state.logPath = data.log_path || "";
    state.logDir = data.log_dir || "";
    state.sidecarReady = !!data.sidecar_ready;
    state.ffmpegPath = data.ffmpeg_path || "";
    state.proxyDesc = data.proxy_desc || "";
    document.getElementById("bootPill").textContent = `BOOT ${data.boot_ms} ms`;
    applyVisualConfig(state.config);
    fillSettingsForm(state.config, data.proxy_desc, data.ffmpeg_path);
    renderAccounts();
    renderTasks();
    applyVideoLoopUi();
    pollLogs();
  }).catch(e => toast("初始化失败: " + e.message));
})();
