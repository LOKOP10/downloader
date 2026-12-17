// ==================== 核心配置、状态、IPC 与通用工具 ====================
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
  ["youtube", "YouTube", "yt_cookie"]
];
let seq = 1;
const pending = new Map();
const state = {
  version: "2.2.1",
  config: {},
  resolvedTheme: "dark",
  systemTheme: "dark",
  accounts: {},
  tasks: new Map(),
  removedTaskIds: new Set(),
  completedToastSeen: new Set(),
  currentInfo: null,
  previewOptions: [],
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
  kernelReady: false,
  proxyDesc: "",
  webpQueue: [],
  gifQueue: [],
  activeJobs: { webp: "", gif: "", frames: "" },
  frmMeta: { duration_ms: 0, fps: 30, in_ms: 0, out_ms: 0, view_in: 0, view_out: 0, activeHandle: "out", pos_ms: 0, dragging: null, stopAtOut: false },
  fpState: { files: [], fps: 24, idx: 0, timer: null, outDir: "" }
};

// ==================== IPC 与基础工具 ====================
function rpc(cmd, params = {}) {
  return new Promise((resolve, reject) => {
    const id = seq++;
    pending.set(id, { resolve, reject });
    try {
      window.ipc.postMessage(JSON.stringify({ id, cmd, params }));
    } catch (e) {
      pending.delete(id);
      reject(e);
    }
  });
}

window.__vdlDispatch = (msg) => {
  if (msg.type === "ipc_reply") {
    const p = pending.get(msg.id);
    if (p) {
      pending.delete(msg.id);
      if (msg.ok) p.resolve(msg.data);
      else {
        const error = new Error(msg.error || "未知错误");
        error.workPage = msg.data?.work_page;
        p.reject(error);
      }
    }
  } else if (msg.type === "task_snapshot") {
    onTaskSnapshotEvent(msg.tasks);
  } else if (msg.type === "task_update") {
    onTaskUpdateEvent(msg.task);
  } else if (msg.type === "tool_progress") {
    onToolProgressEvent(msg);
  } else if (msg.type === "tool_done") {
    onToolDoneEvent(msg);
  } else if (msg.type === "clipboard_link") {
    onClipboardLinkEvent(msg);
  } else if (msg.type === "proxy_ready") {
    if (!ignoreStartupProxyReady) applyProxyDescription(msg.proxy_desc);
  }
};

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
    scLed.className = "led-dot " + (state.kernelReady ? "live" : "warn");
    scTxt.textContent = state.kernelReady ? "yt-dlp" : "未就绪";
  }
  const ffLed = document.getElementById("railLedFfmpeg");
  const ffTxt = document.getElementById("railTxtFfmpeg");
  if (ffLed && ffTxt) {
    ffLed.className = "led-dot live";
    ffTxt.textContent = "Rust";
    ffTxt.title = "Rust 媒体引擎";
  }
  const pxLed = document.getElementById("railLedProxy");
  const pxTxt = document.getElementById("railTxtProxy");
  if (pxLed && pxTxt) {
    const mode = state.config?.proxy_mode || "system";
    const desc = state.proxyDesc;
    const manualEmpty = mode === "manual" && !String(state.config?.proxy_value || "").trim();
    if (mode === "off") {
      pxLed.className = "led-dot";
      pxTxt.textContent = "直连";
    } else if (mode === "manual" && !manualEmpty) {
      pxLed.className = "led-dot live";
      pxTxt.textContent = "手动";
    } else if (!desc || desc.includes("正在检测")) {
      pxLed.className = "led-dot";
      pxTxt.textContent = "自动";
    } else if (desc.includes("未检测") || desc.includes("直连")) {
      pxLed.className = "led-dot";
      pxTxt.textContent = "直连";
    } else {
      pxLed.className = "led-dot live";
      pxTxt.textContent = "已连接";
    }
  }
}

let proxyDescRevision = 0;
let ignoreStartupProxyReady = false;
function applyProxyDescription(desc) {
  if (typeof desc !== "string") return;
  state.proxyDesc = desc;
  proxyDescRevision++;
  document.getElementById("proxyDescLabel").textContent = desc;
  updateRailTelemetry();
}

function applyVisualConfig(cfg) {
  const isDark = effectiveDark(cfg);
  document.body.classList.toggle("theme-light", !isDark);
  document.body.classList.toggle("mica-on", !!cfg.mica_effect);
  document.body.classList.toggle("reduce-motion", !!cfg.reduce_motion);
  document.getElementById("btnThemeQuick").setAttribute("aria-label", isDark ? "切换到浅色主题" : "切换到深色主题");
  document.getElementById("btnThemeQuick").title = isDark ? "切换到浅色主题" : "切换到深色主题";
  const pair = ACCENTS.find(a => a[0] === cfg.accent_color) || ACCENTS[0];
  document.documentElement.style.setProperty("--accent", pair[1]);
  document.querySelectorAll(".swatch").forEach(s => {
    const selected = s.dataset.key === pair[0];
    s.classList.toggle("active", selected);
    s.setAttribute("aria-pressed", String(selected));
  });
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
  ensureSettingsHydrated();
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
  previewVolumeControls.hidden = true;
}

function switchPage(target) {
  if (document.fullscreenElement) document.exitFullscreen?.().catch(() => {});
  if (target !== "home") {
    const pv = document.querySelector("#previewStage video");
    if (pv) pv.pause();
    // 切页只暂停。返回预览后继续使用原音轨，换源或清空时再卸载。
    document.getElementById("previewAudio").pause();
  }
  const previous = currentPageName();
  document.querySelectorAll(".nav-item").forEach(b => {
    const selected = b.dataset.page === target;
    b.classList.toggle("active", selected);
    if (selected) b.setAttribute("aria-current", "page");
    else b.removeAttribute("aria-current");
  });
  document.querySelectorAll(".page").forEach(p => p.classList.toggle("active", p.id === `page-${target}`));
  if (previous !== target) document.querySelector(".content-stage").scrollTop = 0;
  if (target === "videos") loadVideoLibrary();
  if (target === "manga") loadMangaLibrary();
  if (target === "batch") checkBatchClipboardPrefill();
  if (target === "settings") {
    ensureSettingsHydrated();
    if (!coreStatusLoaded && !coreStatusRequest) refreshCoreStatus();
    if (isLogDrawerOpen("ffmpegLogDrawer")) pollLogs();
  }
  if (target === "tasks") {
    flushTaskUpdates();
    if (isLogDrawerOpen("logDrawer")) pollLogs();
  }
  syncLogPollingTimer();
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

/** 把 VideoInfo.source 转成界面标签：内置平台用固定码，未知来源取域名主干。 */
function sourceLabel(source) {
  const s = String(source || "").trim().toLowerCase();
  const known = {
    douyin: "DY", bilibili: "BILI", x: "X", instagram: "IG",
    xiaohongshu: "XHS", youtube: "YT", pornhub: "PH",
    hanime1: "HN"
  };
  if (known[s]) return known[s];
  const host = s.replace(/^https?:\/\//, "").split("/")[0].replace(/^www\./, "");
  const main = (host.split(".")[0] || host).replace(/[^a-z0-9]/g, "");
  return (main.slice(0, 10) || "WEB").toUpperCase();
}
