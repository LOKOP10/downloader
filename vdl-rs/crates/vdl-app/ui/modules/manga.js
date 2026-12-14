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
    grid.innerHTML = `<div class="empty-state"><strong>${state.mangaBooks.length ? "没有匹配的漫画" : "书架为空"}</strong><div>${state.mangaBooks.length ? "试试其他分类或搜索词。" : "拖入漫画文件夹，或点击「添加漫画目录」。"}</div></div>`;
    return;
  }
  grid.innerHTML = "";
  items.forEach(({ book, cover_url, exists }) => {
    const pct = book.page_count ? Math.round(((book.page_index + 1) * 100) / book.page_count) : 0;
    const card = document.createElement("div");
    card.className = "media-card";
    const thumbHtml = cover_url
      ? `<img class="media-thumb" loading="lazy" decoding="async" alt="" src="${cover_url}" />`
      : `<div class="media-thumb-empty"><svg viewBox="0 0 36 36" width="28" height="28" fill="none" stroke="currentColor" stroke-width="1.3"><path d="M6 8h10a2.5 2.5 0 012.5 2.5v17.5a2 2 0 00-2-2H6V8zM30 8H20a2.5 2.5 0 00-2.5 2.5v17.5a2 2 0 012-2H30V8z"/></svg></div>`;
    card.innerHTML = `<button type="button" class="media-thumb-wrap">${thumbHtml}<div class="card-progress-track"><div class="card-progress-fill" style="width:${pct}%"></div></div></button><div class="media-card-body"><div class="media-card-title"></div><div class="media-card-meta"></div><div class="row-wrap"><button class="btn btn-sm btn-star ${book.favorite ? "fav" : ""}">${book.favorite ? "★" : "☆"}</button><button class="btn btn-sm btn-dir">目录</button><button class="btn btn-sm btn-del btn-danger">移出</button></div></div>`;
    card.querySelector(".media-thumb-wrap").setAttribute("aria-label", `阅读 ${book.title || "漫画"}`);
    const favorite = card.querySelector(".btn-star");
    favorite.setAttribute("aria-label", book.favorite ? "取消收藏" : "收藏漫画");
    favorite.setAttribute("aria-pressed", String(!!book.favorite));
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
    document.getElementById("mangaLibStatus").textContent = `共 ${state.mangaBooks.length} 本漫画`;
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
