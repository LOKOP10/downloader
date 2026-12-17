// ==================== 7. 账号与设置 ====================
let editingCookieKey = "";
let editingCookieCfgField = "";

function openCookieDialog(platKey, label, cfgField) {
  editingCookieKey = platKey;
  editingCookieCfgField = cfgField;
  document.getElementById("cookieModalTitle").textContent = `配置 ${label} Cookie`;
  document.getElementById("cookieModalGuide").textContent = "配置保存在本机。请勿将个人站点设置分享给他人。";
  document.getElementById("cookieModalInput").value = state.config[cfgField] || "";
  document.getElementById("cookieModal").classList.add("open");
}

document.getElementById("btnCookieClose").onclick = () => document.getElementById("cookieModal").classList.remove("open");
document.getElementById("btnCookieSave").onclick = async () => {
  if (!editingCookieCfgField) return;
  const key = editingCookieKey;
  const field = editingCookieCfgField;
  const previous = state.config[field];
  state.config[field] = document.getElementById("cookieModalInput").value.trim();
  const save = document.getElementById("btnCookieSave");
  save.disabled = true;
  try {
    if (!await persistSettings(true)) {
      state.config[field] = previous;
      return;
    }
    if (field === editingCookieCfgField) document.getElementById("cookieModal").classList.remove("open");
    if (key === "bilibili") {
      biliSettingsRevision++;
      biliLastCheck = "";
      renderAccounts();
      if (state.currentInfo?.source === "bilibili") {
        document.getElementById("parseStatus").textContent = "已保存 B 站设置。请重新解析以确认登录状态和画质。";
      }
    }
    toast(`${key.toUpperCase()} 站点设置已保存，请重新解析作品`);
  } finally {
    save.disabled = false;
  }
};

function renderAccounts() {
  const wrap = document.getElementById("accountRows");
  PLATFORMS.forEach(([key, label, cfgField], index) => {
    const row = wrap.children[index] || wrap.appendChild(document.createElement("div"));
    row.className = "account-slot";
    const code = sourceLabel(key);
    const st = state.accounts[key] || {};
    const managed = key !== "youtube";
    const isBili = key === "bilibili";
    const status = { signed_in: "已确认登录", signed_out: "站点返回未登录", guest: "未登录", unknown: "登录状态未确认", official: "已使用官网画质" };
    const ledCls = isBili ? (["signed_in", "official"].includes(biliLastCheck) ? "live" : biliLastCheck === "signed_out" ? "warn" : "") : managed && st.cookie ? "live" : "";
    const statusText = isBili ? (status[biliLastCheck] || (st.cookie ? "已保存 · 待验证" : "未配置")) :
      managed ? (st.cookie ? "已配置" : "未配置") : "公开内容";
    row.innerHTML = `<div class="account-slot-left"><span class="plat-badge">${code}</span><div style="min-width:0"><div class="setting-label">${label}</div><div class="setting-desc account-st-line"><span class="led-dot ${ledCls}"></span><span>${statusText}</span></div></div></div><div class="row"><button class="btn btn-sm btn-login">说明</button><button class="btn btn-sm btn-ck">Cookie</button></div>`;
    const login = row.querySelector(".btn-login");
    if (isBili) {
      row.id = "biliAccount";
      login.textContent = "官网登录";
      login.title = "登录完成后回首页解析视频，自动选择可用的最高画质。";
      login.onclick = async () => {
        login.disabled = true;
        try {
          await rpc("bili.open");
          toast("完成官网登录后，回首页重新解析即可。");
        } catch (e) { toast(e.message); }
        finally { login.disabled = false; }
      };
    } else {
      login.onclick = () => {
        toast(managed ? `${label} 使用已保存的站点设置，当前版本不支持浏览器自动登录。` : `${label} 仅处理公开内容。`);
      };
    }
    const edit = row.querySelector(".btn-ck");
    edit.disabled = !managed;
    if (managed) edit.onclick = () => openCookieDialog(key, label, cfgField);
    else edit.title = "此站点仅使用公开数据";
  });
}

function initAccentSwatches() {
  const wrap = document.getElementById("accentSwatches");
  const names = ["深海蓝", "信号蓝", "翡翠绿", "熔岩橙", "钛灰", "青瓷", "玫瑰金", "丹霞", "寒武蓝", "珍珠灰"];
  ACCENTS.forEach(([key, color], index) => {
    const b = document.createElement("button");
    b.className = "swatch";
    b.dataset.key = key;
    b.style.background = color;
    b.title = names[index] || key;
    b.setAttribute("aria-label", b.title);
    b.setAttribute("aria-pressed", String(key === state.config.accent_color));
    b.onclick = () => { state.config.accent_color = key; applyVisualConfig(state.config); persistSettings(true); };
    wrap.appendChild(b);
  });
}

function fillSettingsForm(c, proxyDesc) {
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
  document.getElementById("aboutVersionLabel").textContent = `VDL MK.II · v${state.version}`;
  document.getElementById("aboutLogDesc").textContent = state.logPath ? `${state.logPath}（解析与下载的关键节点都在这里）` : "日志目录可用";
}

let settingsSave = Promise.resolve();
function persistSettings(silent = false) {
  ensureSettingsHydrated();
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
  const save = settingsSave.then(async () => {
    const r = await rpc("settings.update", { config: next });
    state.config = r.config;
    if (r.system_theme) state.systemTheme = r.system_theme;
    if (r.resolved_theme) state.resolvedTheme = r.resolved_theme;
    state.accounts = r.accounts || state.accounts;
    ignoreStartupProxyReady = true;
    applyProxyDescription(r.proxy_desc);
    applyVisualConfig(state.config);
    renderAccounts();
    if (!silent) toast("设置已保存并立即生效");
    return true;
  }).catch(e => {
    if (settingsSave === save) settingsSave = Promise.resolve();
    toast(`设置未保存：${e.message}`);
    return false;
  });
  settingsSave = save;
  return settingsSave;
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
document.getElementById("btnReprobeProxy").onclick = async (event) => {
  const btn = event.currentTarget;
  btn.disabled = true;
  const saved = settingsSave;
  try {
    await saved;
    const r = await rpc("settings.probe_proxy");
    if (saved !== settingsSave) return;
    ignoreStartupProxyReady = true;
    applyProxyDescription(r.proxy_desc);
    toast("代理探活完成");
  } catch (e) {
    toast(e.message);
  } finally {
    btn.disabled = false;
  }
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
let settingsHydrated = false;
function ensureSettingsHydrated() {
  if (settingsHydrated) return;
  settingsHydrated = true;
  initAccentSwatches();
  fillSettingsForm(state.config, state.proxyDesc);
  applyVisualConfig(state.config);
  renderAccounts();
}
// 独立内核状态由 Rust 查询。检查、安装、回滚共用同一套忙碌状态。
let coreStatusRequest = null;
let coreStatusLoaded = false;
const coreTip = () => document.getElementById("coreStatusText");

function refreshCoreStatus(action = "status") {
  if (coreStatusRequest) return coreStatusRequest;
  const version = document.getElementById("coreVerDesc");
  const check = document.getElementById("btnCoreCheck");
  const install = document.getElementById("btnCoreInstall");
  const rollback = document.getElementById("btnCoreRollback");
  const messages = { check: "正在检查官方版本…", install: "正在下载并校验内核…", rollback: "正在回滚内核…" };
  if (action === "status") version.textContent = "检测中...";
  else coreTip().textContent = messages[action];
  const couldRollback = !rollback.disabled && coreStatusLoaded;
  check.disabled = install.disabled = rollback.disabled = true;
  coreStatusRequest = rpc(`core.${action}`).then(s => {
    state.kernelReady = !!s.installed;
    updateRailTelemetry();
    version.textContent = `yt-dlp  ${s.installed || "未安装"}`;
    coreStatusLoaded = true;
    rollback.disabled = !s.rollback;
    rollback.title = s.rollback ? "回滚至更新前的版本" : "尚无可回滚的版本";
    const hasUpdate = !!s.latest && s.latest !== s.installed;
    install.style.display = !s.installed || hasUpdate ? "" : "none";
    install.textContent = s.installed ? "下载并更新" : "安装内核";
    if (action === "check") coreTip().textContent = hasUpdate ? `可用版本：${s.latest}` : "已是最新版本。";
    if (action === "install") coreTip().textContent = `已安装 yt-dlp ${s.installed}`;
    if (action === "rollback") coreTip().textContent = `已回滚到 yt-dlp ${s.installed}`;
  }).catch(e => {
    if (action === "status") version.textContent = "读取失败";
    coreTip().textContent = e.message;
    rollback.disabled = !couldRollback;
  }).finally(() => {
    check.disabled = install.disabled = false;
    coreStatusRequest = null;
  });
  return coreStatusRequest;
}

for (const [id, action] of [["btnCoreCheck", "check"], ["btnCoreInstall", "install"], ["btnCoreRollback", "rollback"]]) {
  document.getElementById(id).onclick = () => refreshCoreStatus(action);
}
