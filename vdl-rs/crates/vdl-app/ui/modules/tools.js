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
    const empty = document.createElement("button");
    empty.type = "button";
    empty.className = "empty-state";
    const webp = boxId === "webpQueue";
    empty.textContent = webp ? "点击选择或拖入 WebP 文件，支持多选和排序" : "点击选择或拖入 MP4 文件，支持批量转换";
    empty.onclick = () => document.getElementById(webp ? "btnWebpAdd" : "btnGifAdd").click();
    box.replaceChildren(empty);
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
      up.setAttribute("aria-label", "上移文件");
      dn.setAttribute("aria-label", "下移文件");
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
    await startToolJob({
      tool: "webp_convert",
      sources: state.webpQueue,
      merge: document.getElementById("webpMode").value === "merge",
      merged_name: document.getElementById("webpMergedName").value,
      crf: Number(document.getElementById("webpCrf").value),
      background: document.getElementById("webpBg").value,
      out_dir: document.getElementById("webpOutDir").value,
      overwrite: document.getElementById("chkWebpOverwrite").checked
    });
  } catch (e) {
    document.getElementById("btnWebpRun").disabled = false;
    document.getElementById("btnWebpCancel").style.display = "none";
    toast(e.message);
  }
};
document.getElementById("btnWebpCancel").onclick = () => cancelToolJob("webp");

// ---- B: MP4 转 GIF ----
const renderGifQueue = () => renderFileQueue("gifQueue", state.gifQueue, null, (i) => { state.gifQueue.splice(i, 1); renderGifQueue(); });
renderWebpQueue();
renderGifQueue();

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
    await startToolJob({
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
  } catch (e) {
    document.getElementById("btnGifRun").disabled = false;
    document.getElementById("btnGifCancel").style.display = "none";
    toast(e.message);
  }
};
document.getElementById("btnGifCancel").onclick = () => cancelToolJob("gif");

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
    ctx.font = "12px Microsoft YaHei UI, sans-serif";
    ctx.fillText("选择视频后可拖动起点和终点", RS_PAD + 8, cy + 19);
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
  if (currentPageName() === "tools" && document.getElementById("toolPane-frames").style.display !== "none") {
    drawRangeSlider();
  }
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
    else if (veil) veil.querySelector("span").textContent = `${folderNameOf(path)} (${m.width}×${m.height})`;
    document.getElementById("frmVideoMetaLabel").textContent = `${folderNameOf(path)} · ${m.width}×${m.height} · ${((m.duration_ms || 0) / 1000).toFixed(2)}s · ${state.frmMeta.fps.toFixed(2)} fps`;
    const stem = folderNameOf(path).replace(/\.[^.]+$/, "");
    document.getElementById("frmOutDir").value = `${parentDirOf(path)}\\${stem}_frames`;
    updateFramesUiFields();
  } catch (e) { toast(e.message); }
}

document.getElementById("frmEmptyVeil").onclick = () => document.getElementById("btnPickFrmVideo").click();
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
  if (!await openConfirm("导出原始帧", "输出目录中的同名序号图片将被替换，其他文件将保留。", "开始导出")) return;
  document.getElementById("btnFrmExport").disabled = true;
  document.getElementById("btnFrmCancel").style.display = "inline-block";
  document.getElementById("frmProgressTrack").style.display = "block";
  document.getElementById("frmProgressFill").style.width = "0%";
  document.getElementById("frmProgressText").textContent = "开始精确导帧...";
  try {
    await startToolJob({
      tool: "raw_frames",
      input,
      out_dir: document.getElementById("frmOutDir").value.trim(),
      start_sec: state.frmMeta.in_ms / 1000,
      end_sec: state.frmMeta.out_ms / 1000,
      format: document.getElementById("frmFmt").value,
      compression_level: Number(document.getElementById("frmLevel").value) || 1
    });
  } catch (e) {
    document.getElementById("btnFrmExport").disabled = false;
    document.getElementById("btnFrmCancel").style.display = "none";
    toast(e.message);
  }
};
document.getElementById("btnFrmCancel").onclick = () => cancelToolJob("frames");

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
  }
}

const toolJobSlots = new Map([
  ["webp_convert", "webp"], ["mp4_to_gif", "gif"],
  ["raw_frames", "frames"]
]);
const startingToolJobs = new Map();

async function cancelToolJob(slot) {
  const id = state.activeJobs[slot];
  if (!id) {
    const pending = startingToolJobs.get(slot);
    if (pending) pending.cancel = true;
    return;
  }
  try {
    await rpc("tools.cancel", { job_id: id });
  } catch (e) { toast(e.message); }
}

async function startToolJob(params) {
  const slot = toolJobSlots.get(params.tool);
  const job = { cancel: false, done: new Map() };
  startingToolJobs.set(slot, job);
  try {
    const { job_id } = await rpc("tools.start", params);
    state.activeJobs[slot] = job_id;
    const terminal = job.done.get(job_id);
    if (terminal) onToolDoneEvent(terminal);
    else if (job.cancel) await cancelToolJob(slot);
  } finally {
    startingToolJobs.delete(slot);
  }
}

function onToolDoneEvent(ev) {
  const slot = toolJobSlots.get(ev.tool);
  if (!slot || !ev.job_id) return;
  if (state.activeJobs[slot] !== ev.job_id) {
    startingToolJobs.get(slot)?.done.set(ev.job_id, ev);
    return;
  }
  state.activeJobs[slot] = "";
  if (ev.tool === "webp_convert") {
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
  }
}
