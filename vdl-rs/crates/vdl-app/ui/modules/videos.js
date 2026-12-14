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

let playingVideo = null;
let videoProgressSave = Promise.resolve();

function saveVideoProgress(force = false, ended = false) {
  const playback = playingVideo;
  if (!playback || (!ended && vidEl.readyState < 1)) return;
  const now = performance.now();
  if (!force && (vidEl.paused || now - playback.savedAt < 10_000)) return;
  const position = ended || vidEl.ended ? 0 : Math.round((vidEl.currentTime || 0) * 1000);
  const duration = Number.isFinite(vidEl.duration) ? Math.round(vidEl.duration * 1000) : 0;
  if (playback.lastSave?.position_ms === position && playback.lastSave.duration_ms === duration) return;
  const { entry } = playback.item;
  const currentEntry = videoItemsByPath.get(entry.path)?.entry || entry;
  entry.position_ms = currentEntry.position_ms = position;
  if (duration > 0) entry.duration_ms = currentEntry.duration_ms = duration;
  const progress = { path: entry.path, position_ms: position, duration_ms: duration };
  playback.savedAt = now;
  playback.lastSave = progress;
  // 等前一次的落盘回执，避免较早的进度覆盖完播写入的 0。
  videoProgressSave = videoProgressSave.then(() => rpc("library.videos.progress", progress)).catch(() => {
    if (playback.lastSave === progress) playback.lastSave = null;
  });
}

vidEl.ontimeupdate = () => {
  syncPlayerUi();
  saveVideoProgress();
};
vidEl.onplay = syncPlayerUi;
vidEl.onpause = () => {
  syncPlayerUi();
  if (vidEl.paused) saveVideoProgress(true);
};
vidEl.onloadedmetadata = syncPlayerUi;
vidEl.onended = () => {
  syncPlayerUi();
  saveVideoProgress(true, true);
};

function playVideoAt(idx, forceRestart = false) {
  const item = state.filteredVideos[idx];
  if (!item || !item.exists) return toast("源文件不存在");
  saveVideoProgress(true);
  playingVideo = { item, savedAt: performance.now(), lastSave: null };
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

let videoItemsByPath = new Map();
let videoLibraryLoadRequest = 0;
const videoCoverTargets = new Map();
const visibleVideoCovers = new Set();
const videoCoverInFlight = new Set();
const videoCoverObserver = new IntersectionObserver(entries => {
  for (const { target, isIntersecting, intersectionRatio } of entries) {
    const path = target.dataset.coverPath;
    if (videoCoverTargets.get(path) !== target) continue;
    if (isIntersecting && intersectionRatio > 0) visibleVideoCovers.add(path);
    else visibleVideoCovers.delete(path);
  }
  loadVisibleVideoCovers();
}, { threshold: 0.01 });

function loadVisibleVideoCovers() {
  if (!document.getElementById("page-videos").classList.contains("active")) return;
  for (const path of visibleVideoCovers) {
    if (videoCoverInFlight.size >= 2) return;
    if (videoCoverInFlight.has(path)) continue;
    visibleVideoCovers.delete(path);
    videoCoverInFlight.add(path);
    fetchVideoCover(path);
  }
}

async function fetchVideoCover(path) {
  let url = "";
  try {
    const result = await rpc("library.videos.cover", { path });
    url = result.cover_url || "";
  } catch {
    // 保留占位，重新加载视频库后可按需再试。
  }
  const item = videoItemsByPath.get(path);
  if (item?.needs_cover && !item.cover_url) {
    item.needs_cover = false;
    item.cover_url = url;
  }
  const placeholder = videoCoverTargets.get(path);
  if (placeholder) {
    videoCoverObserver.unobserve(placeholder);
    videoCoverTargets.delete(path);
    visibleVideoCovers.delete(path);
    if (item?.cover_url) {
      const img = document.createElement("img");
      img.className = "media-thumb";
      img.loading = "lazy";
      img.decoding = "async";
      img.alt = "";
      img.src = item.cover_url;
      placeholder.replaceWith(img);
    }
  }
  videoCoverInFlight.delete(path);
  loadVisibleVideoCovers();
}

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
  videoCoverObserver.disconnect();
  videoCoverObserver.takeRecords();
  videoCoverTargets.clear();
  visibleVideoCovers.clear();
  if (!items.length) {
    grid.innerHTML = `<div class="empty-state"><strong>${state.videoItems.length ? "没有匹配的视频" : "视频库为空"}</strong><div>${state.videoItems.length ? "换个关键词，或清空搜索框。" : "拖入视频文件或文件夹，或点击「添加视频」。"}</div></div>`;
    return;
  }
  grid.innerHTML = "";
  items.forEach((item, idx) => {
    const pct = item.entry.duration_ms ? Math.min(100, Math.round((item.entry.position_ms * 100) / item.entry.duration_ms)) : 0;
    const card = document.createElement("div");
    card.className = "media-card";
    const thumbHtml = item.cover_url
      ? `<img class="media-thumb" loading="lazy" decoding="async" alt="" src="${item.cover_url}" />`
      : `<div class="media-thumb-empty"><svg viewBox="0 0 36 36" width="28" height="28" fill="none" stroke="currentColor" stroke-width="1.3"><rect x="4" y="7" width="28" height="22" rx="2"/><polygon points="15,13 24,18 15,23" fill="currentColor" fill-opacity="0.25"/></svg></div>`;
    card.innerHTML = `<button type="button" class="media-thumb-wrap">${thumbHtml}${pct > 0 ? `<div class="card-progress-track"><div class="card-progress-fill" style="width:${pct}%"></div></div>` : ""}</button><div class="media-card-body"><div class="media-card-title"></div><div class="media-card-meta"></div><div class="row-wrap"><button class="btn btn-sm btn-restart" title="从头播放">从头播放</button><button class="btn btn-sm btn-star ${item.entry.favorite ? "fav" : ""}">${item.entry.favorite ? "★" : "☆"}</button><button class="btn btn-sm btn-dir">目录</button><button class="btn btn-sm btn-del btn-danger">删除</button></div></div>`;
    const thumb = card.querySelector(".media-thumb-wrap");
    thumb.setAttribute("aria-label", `播放 ${item.entry.title || "视频"}`);
    if (item.entry.duration_ms) {
      const time = document.createElement("span");
      time.className = "duration-stamp";
      time.textContent = fmtMmSs(item.entry.duration_ms);
      thumb.appendChild(time);
    }
    const favorite = card.querySelector(".btn-star");
    favorite.setAttribute("aria-label", item.entry.favorite ? "取消收藏" : "收藏视频");
    favorite.setAttribute("aria-pressed", String(!!item.entry.favorite));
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
    if (item.exists && item.needs_cover && !item.cover_url && item.entry.path) {
      const placeholder = card.querySelector(".media-thumb-empty");
      placeholder.dataset.coverPath = item.entry.path;
      videoCoverTargets.set(item.entry.path, placeholder);
      videoCoverObserver.observe(placeholder);
    }
  });
}

async function loadVideoLibrary() {
  const request = ++videoLibraryLoadRequest;
  try {
    const res = await rpc("library.videos.load");
    if (request !== videoLibraryLoadRequest) return;
    state.videoItems = res.items || [];
    videoItemsByPath = new Map(state.videoItems.map(item => [item.entry.path, item]));
    document.getElementById("videoLibStatus").textContent = `共 ${state.videoItems.length} 个视频`;
    filterAndSortVideos();
  } catch (e) {
    if (request === videoLibraryLoadRequest) toast(e.message);
  }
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
  const cur = playingVideo?.item;
  if (!cur || (targetPath && cur.entry.path !== targetPath)) return false;
  if (document.fullscreenElement) document.exitFullscreen?.().catch(() => {});
  saveVideoProgress(true);
  playingVideo = null;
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
  const pgImg = document.getElementById("mangaPageImg");
  const rdPanel = document.getElementById("mangaReaderPanel");
  if (pgImg) pgImg.removeAttribute("src");
  if (rdPanel) rdPanel.style.display = "none";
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
