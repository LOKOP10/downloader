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
  document.getElementById("btnBatchAll").disabled = !state.batchItems.length;
  document.getElementById("btnBatchNone").disabled = !state.batchItems.length;
  document.getElementById("btnBatchDownloadSel").disabled = !cnt && !batchRun;
}

function renderBatchList() {
  const wrap = document.getElementById("batchTableWrap");
  const empty = document.getElementById("batchEmptyState");
  const tbody = document.getElementById("batchTableBody");
  const dedup = document.getElementById("chkBatchDedup").checked;
  tbody.replaceChildren();
  if (!state.batchItems.length) {
    wrap.style.display = "none";
    empty.style.display = "flex";
    updateBatchSelCount();
    return;
  }
  wrap.style.display = "block";
  empty.style.display = "none";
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
    qualTd.title = [qRaw, row.info.extra?.quality_notice].filter(Boolean).join(" · ");
    qSpan.textContent = fps ? qRaw.replace(new RegExp(`\\s*·?\\s*${fps}fps`, "i"), "") + " " : qRaw;
    qualTd.appendChild(qSpan);
    if (qHtmlFps) qualTd.insertAdjacentHTML("beforeend", qHtmlFps);
    tr.querySelector(".c-digg").textContent = fmtCount(row.info.digg_count);
    tr.querySelector(".c-comm").textContent = fmtCount(row.info.comment_count);

    const chk = tr.querySelector(".bchk");
    chk.setAttribute("aria-label", `选择作品 ${row.info.title || idx + 1}`);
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

let batchPageBusy = false;
async function fetchBatchPage(cursor, firstPage = null) {
  if (batchPageBusy) return;
  batchPageBusy = true;
  const more = document.getElementById("btnBatchMore");
  more.disabled = true;
  const st = document.getElementById("batchUserStatus");
  st.textContent = "正在读取作者公开作品...";
  try {
    const r = firstPage ?? await rpc("batch.fetch_posts", { sec_uid: state.batchSecUid, max_cursor: cursor });
    const seen = new Set(cursor ? state.batchItems.map(x => x.info.aweme_id) : []);
    const rows = (r.items || []).filter(x => {
      const id = x.info?.aweme_id;
      if (!id || seen.has(id)) return false;
      seen.add(id);
      return true;
    }).map(x => ({ info: x.info, downloaded: x.downloaded, checked: !x.downloaded }));
    state.batchItems = cursor === 0 ? rows : state.batchItems.concat(rows);
    state.batchNickname = r.nickname || state.batchNickname || "";
    state.batchCursor = r.next_cursor || 0;
    state.batchHasMore = !!r.has_more && !r.limited && !!state.batchCursor && state.batchCursor !== cursor && rows.length > 0;
    more.style.display = state.batchHasMore ? "inline-block" : "none";
    st.textContent = `作者「${r.nickname || "-"}」已加载 ${state.batchItems.length} 个作品` + (r.limited ? "（只显示已取得的作品，已停止继续请求）" : "");
    renderBatchList();
  } catch (e) {
    st.textContent = `读取失败 · ${e.message}`;
    more.style.display = "none";
    toast(e.message);
  } finally {
    batchPageBusy = false;
    more.disabled = false;
  }
}

document.getElementById("btnBatchFetch").onclick = async ({currentTarget: btn}) => {
  if (batchPageBusy) return;
  const raw = document.getElementById("batchUserInput").value.trim();
  if (!raw) return toast("请输入作者主页链接");
  btn.disabled = true;
  document.getElementById("btnBatchMore").style.display = "none";
  state.batchItems = [];
  renderBatchList();
  try {
    const r = await rpc("batch.resolve_user", { text: raw });
    state.batchSecUid = r.sec_uid;
    state.batchNickname = "";
    await fetchBatchPage(0, r.first_page);
  } catch (e) {
    document.getElementById("batchUserStatus").textContent = e.message;
    toast(e.message);
  } finally { btn.disabled = false; }
};
document.getElementById("btnBatchMore").onclick = () => fetchBatchPage(state.batchCursor);
document.getElementById("chkBatchDedup").onchange = renderBatchList;
document.getElementById("btnBatchAll").onclick = () => { state.batchItems.forEach(x => { if (!x.downloaded) x.checked = true; }); renderBatchList(); };
document.getElementById("btnBatchNone").onclick = () => { state.batchItems.forEach(x => { x.checked = false; }); renderBatchList(); };
// 串行提交，收到明确访问限制或用户停止后不再启动下一项。
let batchRun = null;
function isRestricted(message) {
  return /^\[(rate_limited|verification_required|login_required|access_denied)\]|\b(401|403|407|429)\b|rate[ _-]*limit|too many requests|captcha|人机验证|安全验证|验证码|拒绝访问|要求登录|限流|访问频繁|请求(?:过于|太)?频繁/i.test(message || "");
}

function observeBatchTask(task) {
  if (batchRun?.ids.has(task.task_id) && isRestricted(task.error)) batchRun.stop = task.error;
}

async function submitBatch(button, items, prepare, log, suffix = "") {
  if (batchRun) {
    if (button === batchRun.button) batchRun.stop = "手动停止";
    else toast("请先停止正在提交的批次");
    return;
  }
  const label = button.textContent;
  const run = batchRun = { button, ids: new Set(), stop: "" };
  button.textContent = "停止提交";
  let ok = 0, failed = 0, last = "";
  try {
    for (const item of items) {
      if (run.stop) break;
      log.textContent = `已提交 ${ok} 项，失败 ${failed} 项，共 ${items.length} 项${suffix}`;
      try {
        const args = await prepare(item);
        if (run.stop) break;
        const data = await rpc("download.enqueue", args);
        if (!data.tasks?.length) throw new Error("没有可入队的下载任务");
        for (const task of data.tasks) {
          run.ids.add(task.task_id);
          observeBatchTask(state.tasks.get(task.task_id) || task);
        }
        ok++;
      } catch (e) {
        failed++;
        last = e.message;
        if (isRestricted(last)) run.stop = last;
      }
    }
    const summary = `成功入队 ${ok} 项，失败 ${failed} 项${suffix}`;
    log.textContent = run.stop ? `已停止：${summary}，未提交 ${items.length - ok - failed} 项。${run.stop}`
      : `${summary}${last ? `。最近一次错误：${last}` : ""}`;
    toast(run.stop ? "批量提交已停止" : summary);
  } finally {
    button.textContent = label;
    batchRun = null;
    updateBatchSelCount();
  }
}

document.getElementById("btnBatchDownloadSel").onclick = async ({currentTarget: btn}) => {
  const dedup = document.getElementById("chkBatchDedup").checked;
  const picked = state.batchItems.filter(x => x.checked && !(dedup && x.downloaded));
  if (!picked.length && !batchRun) return toast("未选中可下载项");
  const author = state.batchNickname;
  await submitBatch(btn, picked, row => ({
    info: row.info, quality_index: 0, is_batch: true, batch_author: author || row.info.author || ""
  }), document.getElementById("batchUserStatus"));
};
document.getElementById("btnBatchLogin").onclick = () => {
  switchPage("settings");
  document.getElementById("accountRows").scrollIntoView({block:"center"});
};

document.getElementById("btnBatchRunLinks").onclick = async (event) => {
  const btn = event.currentTarget;
  const pasted = document.getElementById("batchInput").value.split(/\r?\n/).map(s => s.trim()).filter(Boolean);
  const unique = new Map();
  for (const line of pasted) {
    const url = line.match(/https?:\/\/[^\s，。"']+/i)?.[0].replace(/[.,;]+$/, "");
    const key = url || line;
    if (!unique.has(key)) unique.set(key, line);
  }
  const lines = [...unique.values()];
  if (!lines.length && !batchRun) return toast("请输入至少一条链接");
  const logEl = document.getElementById("batchLinksLog");
  const duplicates = pasted.length - lines.length;
  const duplicateNote = duplicates ? `，去重 ${duplicates} 条` : "";
  await submitBatch(btn, lines, async line => {
    const r = await rpc("parse.share", { text: line, prepare_preview: false });
    return { info: r.info, quality_index: 0 };
  }, logEl, duplicateNote);
};
