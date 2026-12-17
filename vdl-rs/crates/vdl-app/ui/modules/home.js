// ==================== 1. 首页解析 & DASH伴音同步 ====================
// 用请求对象区分迟到的回包，完成后仍允许用户主动重新解析。
let homeParseRequest = null;
let biliLastCheck = "";
let biliSettingsRevision = 0;

function setParseStatus(text, mode) {
  const status = document.getElementById("parseStatus");
  status.textContent = text;
  status.dataset.mode = mode;
  status.closest(".console-panel").setAttribute("aria-busy", String(mode === "busy"));
}

function sourceName(source) {
  const entry = PLATFORMS.find(([key]) => key === source);
  return entry?.[1] || ({ pornhub: "Pornhub", hanime1: "Hanime1" })[source] || source || "视频";
}

function addWorkAction(text, target) {
  const request = homeParseRequest;
  const action = document.createElement("button");
  action.type = "button";
  action.className = "link-toggle";
  action.textContent = "在官网查看";
  action.title = "在默认浏览器中打开作品页";
  action.onclick = async () => {
    if (action.disabled) return;
    action.disabled = true;
    try {
      if (!action.isConnected || request !== homeParseRequest || shareInput.value.trim() !== text) return;
      await rpc("system.open_work", { text: target });
    } catch (e) { toast(e.message); }
    finally { action.disabled = false; }
  };
  document.getElementById("parseStatus").appendChild(action);
}

function presentParseResult(res) {
  state.currentInfo = res.info;
  state.previewOptions = res.preview_options || [];
  const extra = res.info.extra || {};
  const count = state.previewOptions.length;
  const messages = ["解析成功", sourceName(res.info.source), `${res.elapsed_ms} ms`];
  if (count > 1) messages.push(`${count} 个可用视频流`);
  if (extra.bili_login_label) messages.push(extra.bili_login_label);
  if (extra.quality_notice) messages.push(extra.quality_notice);
  setParseStatus(messages.join(" · "), "ready");
  if (res.info.source === "bilibili") {
    biliLastCheck = extra.bili_page ? "official" : (extra.bili_login || "");
    renderAccounts();
  }
  renderParseResult(res);
}

async function doParse(textOverride) {
  const inp = document.getElementById("shareInput");
  const text = (textOverride ?? inp.value).trim();
  if (!text) return toast("请输入链接或分享文案");
  if (homeParseRequest?.pending && homeParseRequest.text === text && homeParseRequest.settings === settingsSave) return;
  const request = { text, settings: settingsSave, pending: true };
  homeParseRequest = request;
  if (state.currentInfo) resetHomePreview();
  const proxyRevision = proxyDescRevision;
  setParseStatus("正在解析…", "busy");
  try {
    // 等设置写入结束后再解析，避免第一次读取仍沿用旧配置。
    await request.settings;
    if (request !== homeParseRequest) return;
    const settingsRevision = biliSettingsRevision;
    const res = await rpc("parse.share", { text });
    if (request !== homeParseRequest) return;
    if (!res.info.play_url && !(res.info.image_urls || []).length) {
      throw new Error("本次未获取到可用媒体，请检查链接或稍后再试");
    }
    if (res.proxy_desc && proxyRevision === proxyDescRevision) applyProxyDescription(res.proxy_desc);
    if (res.info.source === "bilibili" && settingsRevision !== biliSettingsRevision) {
      setParseStatus("B 站设置已更改，请重新解析。", "idle");
      return;
    }
    presentParseResult(res);
  } catch (e) {
    if (request !== homeParseRequest) return;
    // 清除旧作品的下载入口，避免在新链接失败后误下载上一次的结果。
    resetHomePreview();
    const detail = e.message.replace(/^\[(access_denied|verification_required|login_required|rate_limited)\] /, "");
    setParseStatus(`解析失败 · ${detail}`, "error");
    if (e.workPage && inp.value.trim() === text) {
      addWorkAction(text, e.workPage);
    } else {
      toast(detail);
    }
  } finally {
    request.pending = false;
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

// 分轨视频的原生播放器没有音轨，音量需要同步到真正发声的 audio 元素。
const previewVolumeControls = document.getElementById("previewVolumeControls");
const previewVolume = document.getElementById("previewVolume");
const previewMute = document.getElementById("btnPreviewMute");
const previewLevel = document.getElementById("previewVolumeText");
// 记住本窗口的分轨音量，避免解析下一条视频时突然恢复满音量。
const splitVolume = { level: 1, muted: false, lastAudible: 1 };

function syncPreviewVolume(video, audio) {
  audio.volume = video.volume;
  audio.muted = video.muted;
  splitVolume.level = video.volume;
  splitVolume.muted = video.muted;
  if (video.volume > 0) splitVolume.lastAudible = video.volume;
  const silent = video.muted || video.volume === 0;
  const percent = Math.round(video.volume * 100);
  previewVolume.value = String(percent);
  previewVolume.setAttribute("aria-valuetext", silent ? `已静音，音量 ${percent}%` : `${percent}%`);
  previewLevel.value = silent ? "0%" : `${percent}%`;
  previewMute.setAttribute("aria-pressed", String(silent));
  previewMute.title = silent ? "取消静音 (M)" : "静音 (M)";
}

function setPreviewVolume(percent) {
  const video = document.querySelector("#previewStage video.split-audio");
  if (!video || previewVolumeControls.hidden) return;
  if (percent == null) {
    if (video.volume === 0) {
      video.volume = splitVolume.lastAudible;
      video.muted = false;
    } else {
      video.muted = !video.muted;
    }
  } else {
    video.volume = Math.max(0, Math.min(100, percent)) / 100;
    video.muted = false;
  }
  syncPreviewVolume(video, document.getElementById("previewAudio"));
}

previewVolume.oninput = () => setPreviewVolume(previewVolume.valueAsNumber);
previewMute.onclick = () => setPreviewVolume(null);

// 原生全屏时顶栏不可见，保留音量快捷键和滚轮。
document.addEventListener("keydown", e => {
  if (e.defaultPrevented || e.altKey || e.ctrlKey || e.metaKey || currentPageName() !== "home" || previewVolumeControls.hidden) return;
  if (e.target.matches("input, textarea, select, [contenteditable=true]") && e.target !== previewVolume) return;
  if (document.querySelector(".modal-backdrop.open")) return;
  const key = e.key.toLowerCase();
  if (key === "m") {
    if (!e.repeat) setPreviewVolume(null);
  } else if (key === "arrowup" || key === "arrowdown") {
    setPreviewVolume(previewVolume.valueAsNumber + (key === "arrowup" ? 5 : -5));
  } else return;
  e.preventDefault();
  e.stopPropagation();
}, true);

function stepPreviewWheel(e) {
  if (e.ctrlKey || !e.deltaY || previewVolumeControls.hidden) return;
  e.preventDefault();
  setPreviewVolume(previewVolume.valueAsNumber + (e.deltaY < 0 ? 5 : -5));
}
previewVolumeControls.addEventListener("wheel", stepPreviewWheel, { passive: false });

function bindDashAudioSync(videoEl, audioUrl, isCurrent) {
  const audioEl = document.getElementById("previewAudio");
  stopHomePreviewAudio();
  if (audioUrl && !videoEl.dataset.hadSplitAudio) {
    videoEl.volume = splitVolume.level;
    videoEl.muted = splitVolume.muted;
    videoEl.dataset.hadSplitAudio = "1";
  }
  videoEl.classList.toggle("split-audio", !!audioUrl);
  if (!audioUrl) return;
  const whileCurrent = fn => () => { if (isCurrent()) fn(); };
  previewVolumeControls.hidden = false;
  syncPreviewVolume(videoEl, audioEl);
  audioEl.playbackRate = videoEl.playbackRate;
  audioEl.src = audioUrl;

  const syncPos = () => {
    if (Math.abs((audioEl.currentTime || 0) - (videoEl.currentTime || 0)) > 0.22) {
      audioEl.currentTime = videoEl.currentTime || 0;
    }
  };
  videoEl.onplay = whileCurrent(() => { syncPos(); audioEl.play().catch(() => {}); });
  videoEl.onpause = whileCurrent(() => audioEl.pause());
  videoEl.onseeking = whileCurrent(() => { audioEl.currentTime = videoEl.currentTime || 0; });
  videoEl.onseeked = whileCurrent(() => {
    audioEl.currentTime = videoEl.currentTime || 0;
    if (!videoEl.paused && audioEl.paused) audioEl.play().catch(() => {});
  });
  videoEl.onratechange = whileCurrent(() => { audioEl.playbackRate = videoEl.playbackRate; });
  videoEl.onvolumechange = whileCurrent(() => syncPreviewVolume(videoEl, audioEl));
  videoEl.onwaiting = whileCurrent(() => audioEl.pause());
  videoEl.onplaying = whileCurrent(() => { syncPos(); if (!videoEl.paused) audioEl.play().catch(() => {}); });
  videoEl.ontimeupdate = whileCurrent(() => {
    if (!videoEl.paused && audioEl.paused && audioEl.readyState >= 2) {
      syncPos();
      audioEl.play().catch(() => {});
    } else if (!videoEl.paused && Math.abs((audioEl.currentTime || 0) - (videoEl.currentTime || 0)) > 0.35) {
      audioEl.currentTime = videoEl.currentTime || 0;
    }
  });
}

function loadHomePreviewVideo(videoEl, previewInfo, posterUrl) {
  if (!previewInfo) return;
  const info = state.currentInfo;
  const isCurrent = () => videoEl.isConnected && state.currentInfo === info && videoEl.onerror === onStreamError;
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
    if (!isCurrent()) return;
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

  const attachStream = (manual = false) => {
    if (!isCurrent()) return;
    const sep = baseSrc.includes("?") ? "&" : "?";
    videoEl.src = manual ? `${baseSrc}${sep}t=${Date.now()}` : baseSrc;
    if (posterUrl) videoEl.poster = posterUrl;
    bindDashAudioSync(videoEl, previewInfo.audio_preview_url || "", isCurrent);
    renderHintBar(manual ? "正在重新连接预览流…" : "", false);
    if (manual) videoEl.load();
  };

  videoEl.onloadedmetadata = () => {
    if (!isCurrent()) return;
    // 单流没有分辨率时取播放器实测值。不能用低档预览的尺寸标注高档下载。
    const w = videoEl.videoWidth, h = videoEl.videoHeight;
    const raw = state.previewOptions[0];
    if (info.source === "douyin" && state.previewOptions.length === 1 && !raw.height && w && h) {
      const sel = document.getElementById("qualitySelect");
      const opt = sel.options[0];
      opt.textContent = `${w}×${h} · ${opt.dataset.label}`;
      sel.title = opt.title = opt.textContent;
    }
    renderHintBar("", false);
  };
  const onStreamError = () => {
    if (!isCurrent() || !baseSrc) return;
    // 播放器无法区分上游拒绝和连接中断，重试交给用户明确触发。
    const code = videoEl.error ? `代码 ${videoEl.error.code}` : "网络/超时";
    renderHintBar(`预览加载失败（${code}）`, true);
  };

  videoEl.onerror = onStreamError;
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
    if (state.currentInfo !== info) return;
    const overflowed = titleEl.scrollHeight > titleEl.clientHeight + 2;
    toggleTitleBtn.style.display = overflowed ? "inline-block" : "none";
  });
  toggleTitleBtn.onclick = () => {
    const collapsed = titleEl.classList.toggle("clamped");
    toggleTitleBtn.textContent = collapsed ? "展开全文 ▾" : "收起 ▴";
  };

  const authorTail = info.music_title ? ` · ${info.music_title}` : "";
  document.getElementById("resAuthor").textContent = `@${info.author || "未知作者"} · ID ${info.aweme_id || "-"}${authorTail}`;
  document.getElementById("statDigg").textContent = fmtCount(info.digg_count);
  document.getElementById("statComment").textContent = fmtCount(info.comment_count);
  document.getElementById("statThird").textContent = fmtCount(info.share_count);
  document.getElementById("statThirdLbl").textContent = info.source === "youtube" ? "观看" : "分享";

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
    addChip(sourceName(info.source));
    addChip(info.is_image ? `图集 ${info.image_urls.length}P` : "视频");
    const durTxt = fmtDuration(info.duration);
    if (durTxt) addChip(durTxt);
    if (hasLive) addChip("含 Live 动图", "ok");

    const visibleTags = tagsExpanded ? tags : tags.slice(0, 3);
    visibleTags.forEach(t => addChip(t));
    if (tags.length > 3) {
      const more = document.createElement("button");
      more.type = "button";
      more.className = "chip chip-toggle";
      more.textContent = tagsExpanded ? "收起标签 ▴" : `+${tags.length - 3} 个标签 ▾`;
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
  sel.onchange = null;
  const opts = res.preview_options || [];
  opts.forEach((o, i) => {
    const op = document.createElement("option");
    op.value = i;
    const size = info.quality_sizes?.[o.url];
    const sz = size ? ` · ${info.extra?.quality_size_estimated === "1" ? "约 " : ""}${fmtBytes(size)}` : "";
    op.dataset.label = op.title = op.textContent = o.label + sz;
    sel.appendChild(op);
  });
  document.getElementById("qualityRow").style.display = opts.length ? "block" : "none";
  document.getElementById("soloDownloadRow").style.display = opts.length ? "none" : "block";
  sel.title = sel.selectedOptions[0]?.textContent || "";
  if (opts.length) setFpsBadge(fpsBadge, opts[0].label);
  else fpsBadge.style.display = "none";

  const stage = document.getElementById("previewStage");
  const thumbs = document.getElementById("galleryThumbs");
  const hintBar = document.getElementById("previewHintBar");
  stage.innerHTML = "";
  thumbs.innerHTML = "";
  thumbs.style.display = "none";
  hintBar.style.display = "none";
  stopHomePreviewAudio();
  document.getElementById("btnPreviewLoop").style.display = "none";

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
    img.onerror = () => {
      if (state.currentInfo === info && img.parentNode === stage) {
        setStageNote(fallbackText);
      }
    };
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
    video.addEventListener("wheel", e => {
      if (document.fullscreenElement === video) stepPreviewWheel(e);
    }, { passive: false });
    stage.appendChild(video);
    document.getElementById("btnPreviewLoop").style.display = "inline-block";
    applyVideoLoopUi();
    loadHomePreviewVideo(video, res.recommended_preview || opts[0], res.cover_proxy);
    let selection = 0;
    sel.onchange = async () => {
      const request = ++selection;
      const idx = Number(sel.value);
      const raw = opts[idx];
      sel.title = sel.selectedOptions[0]?.textContent || "";
      if (raw) setFpsBadge(fpsBadge, raw.label);
      try {
        const rec = await rpc("preview.select", { info, quality_index: idx });
        if (state.currentInfo === info && request === selection) loadHomePreviewVideo(video, rec, res.cover_proxy);
      } catch {
        if (raw && state.currentInfo === info && request === selection) loadHomePreviewVideo(video, raw, res.cover_proxy);
      }
    };
  } else if (res.cover_proxy) {
    showStageImage(res.cover_proxy, "封面加载失败");
  } else {
    setStageNote("暂无可视化预览（可直接下载）");
  }
}

document.getElementById("btnParse").onclick = () => doParse();
function resetHomePreview() {
  state.currentInfo = null;
  state.previewOptions = [];
  document.querySelector("#previewStage video")?.pause();
  document.getElementById("resultPanel").style.display = "none";
  const sb = document.getElementById("homeStandby");
  if (sb) sb.style.display = "block";
  stopHomePreviewAudio();
}

document.getElementById("btnClearInput").onclick = () => {
  homeParseRequest = null;
  resetHomePreview();
  document.getElementById("shareInput").value = "";
  setParseStatus("就绪，等待输入", "idle");
};
const shareInput = document.getElementById("shareInput");
shareInput.addEventListener("input", () => {
  const text = shareInput.value.trim();
  if (homeParseRequest?.text === text) return;
  homeParseRequest = null;
  const mode = document.getElementById("parseStatus").dataset.mode;
  if (mode === "busy" || mode === "error") {
    setParseStatus("就绪，等待输入", "idle");
  }
});
shareInput.addEventListener("keydown", e => {
  if (e.key !== "Enter" || e.repeat || e.isComposing) return;
  doParse();
});
function useClipboardInput(raw) {
  shareInput.value = raw;
  return doParse(raw);
}

document.getElementById("btnPasteParse").onclick = async () => {
  const clip = (await readClipboardSafe()).trim();
  if (!clip) return toast("剪贴板为空或读取失败，请直接 Ctrl+V 粘贴");
  useClipboardInput(clip);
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
    useClipboardInput(raw);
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
  const info = state.currentInfo;
  if (!info) return;
  const idx = Number(document.getElementById("qualitySelect").value || 0);
  const live_as_gif = document.getElementById("chkLiveGif").checked;
  try {
    const res = await rpc("download.enqueue", { info, quality_index: idx, live_as_gif });
    toast(`已加入下载队列 (${res.tasks.length} 项)`);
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
  const idx = Number(document.getElementById("qualitySelect").value || 0);
  const selected = state.currentInfo.quality_options?.[idx]?.[1] || state.currentInfo.play_url;
  suppressSelfCopy(selected);
  await navigator.clipboard.writeText(selected);
  toast("已复制直链地址");
};
document.getElementById("btnAuthorBatch").onclick = () => {
  if (!state.currentInfo?.sec_uid) return;
  document.getElementById("batchUserInput").value = `https://www.douyin.com/user/${state.currentInfo.sec_uid}`;
  switchPage("batch");
  document.getElementById("btnBatchFetch").click();
};
