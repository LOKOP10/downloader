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

// ==================== 启动水合与首帧入口 ====================
function updateBootTime(result) {
  if (Number.isFinite(result?.boot_ms)) {
    document.getElementById("bootPill").textContent = `启动 ${Math.round(result.boot_ms)} ms`;
  }
}

const initialProxyRevision = proxyDescRevision;

function applyBootPayload(data) {
  state.version = data.version || state.version;
  const aboutVersion = document.getElementById("aboutVersionLabel");
  if (aboutVersion) aboutVersion.textContent = `视频下载器 v${state.version}`;
  const statusVersion = document.getElementById("statusRight");
  if (statusVersion) statusVersion.textContent = `v${state.version}`;
  state.config = data.config || {};
  state.systemTheme = data.system_theme || "dark";
  state.resolvedTheme = data.resolved_theme || "dark";
  const hasBootAccounts = !!(data.accounts && typeof data.accounts === "object");
  if (hasBootAccounts) state.accounts = data.accounts;
  if (taskSnapshotVersion === 0 && Array.isArray(data.tasks) && data.tasks.length > 0) {
    replaceTasks(data.tasks, state.tasks);
    flushTaskUpdates();
  }
  state.logPath = data.log_path || "";
  state.logDir = data.log_dir || "";
  state.kernelReady = !!data.kernel_ready;
  if (initialProxyRevision === proxyDescRevision) applyProxyDescription(data.proxy_desc);
  updateBootTime(data);
  applyVisualConfig(state.config);
  applyVideoLoopUi();

  requestAnimationFrame(() => {
    rpc("app.ready").then(updateBootTime).catch(() => {});

    setTimeout(() => {
      ensureSettingsHydrated();
      if (taskSnapshotVersion > 0) flushTaskUpdates();
      if (!hasBootAccounts) {
        rpc("settings.accounts").then(res => {
          if (res && res.accounts && Object.keys(state.accounts || {}).length === 0) {
            state.accounts = res.accounts;
            renderAccounts();
          }
        }).catch(() => {});
      }
    }, 0);
  });
}

const preloadedBoot = window.__VDL_BOOT__;
if (preloadedBoot && typeof preloadedBoot === "object") {
  delete window.__VDL_BOOT__;
  applyBootPayload(preloadedBoot);
} else {
  rpc("app.init").then(applyBootPayload).catch(e => toast("初始化失败: " + e.message));
}
