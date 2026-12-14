// ==================== 3. 下载任务（阅读漫画直达 + 应用内确认删源文件） ====================
const cancellingTaskStatuses = new Set(["正在取消", "取消中", "Cancelling"]);
const activeTaskStatuses = new Set(["等待中", "下载中", "合并中", ...cancellingTaskStatuses]);
const failedTaskStatuses = new Set(["失败", "已取消"]);
const taskPage = document.getElementById("page-tasks");
const taskList = document.getElementById("taskList");
const taskEmptyState = taskList.firstElementChild;
const taskRows = new Map();
const changedTaskIds = new Set();
let activeTaskCount = 0;
let taskFrameQueued = false;
let taskListNeedsReconcile = true;
let taskSnapshotVersion = 0;
let pendingTaskClear = null;

function matchesTaskFilter(t) {
  if (state.taskFilter === "active") return activeTaskStatuses.has(t.status);
  if (state.taskFilter === "done") return t.status === "已完成";
  if (state.taskFilter === "failed") return failedTaskStatuses.has(t.status);
  return true;
}

function updateTaskBadge() {
  const badge = document.getElementById("taskBadge");
  badge.style.display = activeTaskCount > 0 ? "inline-block" : "none";
  badge.textContent = activeTaskCount;
  document.getElementById("statusLeft").textContent = activeTaskCount > 0 ? `正在下载 ${activeTaskCount} 个任务` : "就绪";
  document.getElementById("statusLed")?.classList.add("live");
}

function queueTaskRender() {
  if (taskFrameQueued || !taskPage.classList.contains("active")) return;
  taskFrameQueued = true;
  requestAnimationFrame(() => {
    taskFrameQueued = false;
    flushTaskUpdates();
  });
}

function markTaskChanged(id, task) {
  changedTaskIds.add(id);
  if (taskRows.has(id) !== (task !== undefined && matchesTaskFilter(task))) taskListNeedsReconcile = true;
  queueTaskRender();
}

function replaceTasks(tasks, updates) {
  const next = new Map();
  // Map 按旧到新保存，任务页仍将新任务显示在最上方。
  for (const t of tasks.slice().reverse()) {
    if (t?.task_id && !state.removedTaskIds.has(t.task_id)) next.set(t.task_id, t);
  }
  if (updates) {
    for (const [id, t] of updates) {
      if (!state.removedTaskIds.has(id)) next.set(id, t);
    }
  }
  state.tasks = next;
  activeTaskCount = 0;
  changedTaskIds.clear();
  for (const [id, t] of next) {
    changedTaskIds.add(id);
    if (activeTaskStatuses.has(t.status)) activeTaskCount++;
    if (t.status === "已完成") state.completedToastSeen.add(id);
  }
  taskListNeedsReconcile = true;
  updateTaskBadge();
  queueTaskRender();
}

function onTaskSnapshotEvent(tasks) {
  if (!Array.isArray(tasks)) return;
  if (batchRun) tasks.forEach(observeBatchTask);
  taskSnapshotVersion++;
  pendingTaskClear?.clear();
  replaceTasks(tasks);
}

function onTaskUpdateEvent(t) {
  if (!t?.task_id || state.removedTaskIds.has(t.task_id)) return;
  observeBatchTask(t);
  const id = t.task_id;
  const wasActive = activeTaskStatuses.has(state.tasks.get(id)?.status);
  const isActive = activeTaskStatuses.has(t.status);
  state.tasks.set(id, t);
  pendingTaskClear?.set(id, t);
  if (wasActive !== isActive) {
    activeTaskCount += isActive ? 1 : -1;
    updateTaskBadge();
  }
  if (t.status === "已完成" && !state.completedToastSeen.has(id)) {
    state.completedToastSeen.add(id);
    if (state.config.auto_copy_file && /\.(mp4|mkv|webm|mov|gif)$/i.test(t.save_path || "")) {
      toast(`下载完成并已复制到剪贴板：${t.name}`);
    }
  }
  markTaskChanged(id, t);
}

function removeTaskFromList(id) {
  state.removedTaskIds.add(id);
  const task = state.tasks.get(id);
  if (!state.tasks.delete(id)) return;
  if (activeTaskStatuses.has(task.status)) {
    activeTaskCount--;
    updateTaskBadge();
  }
  markTaskChanged(id);
}

document.querySelectorAll("#taskFilterTabs .seg-tab").forEach(btn => {
  btn.onclick = () => {
    state.taskFilter = btn.dataset.filter;
    document.querySelectorAll("#taskFilterTabs .seg-tab").forEach(b => b.classList.toggle("active", b === btn));
    taskListNeedsReconcile = true;
    flushTaskUpdates();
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
  if (activeTaskStatuses.has(t.status)) {
    const cancelling = cancellingTaskStatuses.has(t.status);
    const btnCancel = addOp(cancelling ? "取消中…" : "取消", async () => {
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
    btnCancel.disabled = cancelling;
  }
  if (failedTaskStatuses.has(t.status)) {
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
      const confirmDesc = isJm
        ? `确定彻底删除本地文件夹及全部图片，并同步清理书架记录吗？（此操作不可撤销）\n${t.save_path}`
        : isImgGallery
          ? `确定删除此图片及同名关联封面吗？不会删除整个文件夹。\n${t.save_path}`
        : `确定删除本地文件及关联封面吗？（此操作不可撤销）\n${t.save_path}`;
      const ok = await openConfirm("删除磁盘源文件", confirmDesc, "删除源文件");
      if (!ok) return;
      try {
        if (isJm) releaseMangaReaderIfOpen(t.save_path);
        await rpc("download.delete_file", { task_id: t.task_id, path: t.save_path });
        removeTaskFromList(t.task_id);
        toast(isJm ? "已从磁盘删除本子目录及关联记录" : "已从磁盘删除源文件");
      } catch (e) { toast(e.message); }
    }, "btn-danger");
  }
  const btnRemove = addOp("移除", () => {
    removeTaskFromList(t.task_id);
    rpc("download.remove", { task_id: t.task_id }).catch(() => {});
  });
  btnRemove.title = "仅从下载任务列表移除记录（不删除已下载源文件）";
}

function patchTaskRow(row, t) {
  const pct = t.total > 0 ? Math.min(100, Math.round((t.downloaded * 100) / t.total)) : (t.status === "已完成" ? 100 : 0);
  const isDone = t.status === "已完成";
  const isErr = failedTaskStatuses.has(t.status);
  const isRun = activeTaskStatuses.has(t.status);
  row.className = "task-row " + (isDone ? "is-done" : (isErr ? "is-err" : (isRun ? "is-run" : "")));
  row.querySelector(".task-pill").textContent = t.status;
  const title = row.querySelector(".task-title-txt");
  title.textContent = t.name;
  title.title = t.name;
  row.querySelector(".task-quality").textContent = t.quality || "";
  const isJm = (t.url || "").startsWith("jmcomic://");
  const progressUnit = isJm && t.total > 0 ? `${t.downloaded}/${t.total} 页` : `${fmtBytes(t.downloaded)} / ${fmtBytes(t.total)}`;
  const speedText = t.speed > 0 ? ` · ${fmtBytes(t.speed)}/s` : "";
  const errText = t.error ? ` · ${t.error}` : "";
  row.querySelector(".task-sub").textContent = `${pct}% · ${progressUnit}${speedText}${errText}`;
  row.querySelector(".progress-fill").style.width = `${pct}%`;

  const isImgGallery = /\.(jpg|jpeg|png|webp|gif)$/i.test(t.save_path || "") && !String(t.quality).includes("封面");
  const btnSig = `${t.status}|${isJm ? 1 : 0}|${isImgGallery ? 1 : 0}|${t.save_path ? 1 : 0}`;
  if (row.dataset.btnSig !== btnSig) {
    row.dataset.btnSig = btnSig;
    buildTaskActionButtons(row.querySelector(".row"), t, isJm, isImgGallery);
  }
}

function reconcileTaskRows() {
  for (const [id, row] of taskRows) {
    const t = state.tasks.get(id);
    if (!t || !matchesTaskFilter(t)) {
      row.remove();
      taskRows.delete(id);
    }
  }

  let index = 0;
  for (const t of [...state.tasks.values()].reverse()) {
    if (!matchesTaskFilter(t)) continue;
    if (index === 0) taskEmptyState.remove();
    let row = taskRows.get(t.task_id);
    if (!row) {
      row = document.createElement("div");
      row.dataset.taskId = t.task_id;
      row.innerHTML = `<div style="min-width:0"><div class="task-name"><span class="task-pill"></span><span class="task-title-txt"></span><span class="task-quality"></span></div><div class="task-sub"></div><div class="progress-track"><div class="progress-fill" style="width:0%"></div></div></div><div class="row"></div>`;
      taskRows.set(t.task_id, row);
      patchTaskRow(row, t);
    } else if (changedTaskIds.has(t.task_id)) {
      patchTaskRow(row, t);
    }
    const current = taskList.children[index++];
    if (current !== row) taskList.insertBefore(row, current || null);
  }
  document.getElementById("taskCountSummary").textContent = `${index} 项`;
  if (index === 0) {
    taskEmptyState.lastElementChild.textContent = state.taskFilter === "all" ? "暂无下载任务" : "此筛选条件下没有任务";
    if (!taskEmptyState.isConnected) taskList.appendChild(taskEmptyState);
  }
}

function flushTaskUpdates() {
  if (!taskPage.classList.contains("active")) return;
  if (taskListNeedsReconcile) {
    reconcileTaskRows();
    taskListNeedsReconcile = false;
  } else {
    for (const id of changedTaskIds) {
      const row = taskRows.get(id);
      if (row) patchTaskRow(row, state.tasks.get(id));
    }
  }
  changedTaskIds.clear();
}

document.getElementById("btnRetryAllFailed").onclick = async () => { const r = await rpc("download.retry_failed"); toast(`已重试 ${r.retried} 个失败任务`); };
document.getElementById("btnClearFinished").onclick = async (event) => {
  const btn = event.currentTarget;
  const finishedCount = [...state.tasks.values()].filter(t => ["已完成", "已取消"].includes(t.status)).length;
  if (!finishedCount) return toast("暂无已结束任务");
  const ok = await openConfirm("清理已结束列表", `仅从当前任务列表中移除 ${finishedCount} 条已完成/已取消记录（不删除磁盘文件）`, "清理列表");
  if (!ok || pendingTaskClear) return;
  btn.disabled = true;
  const before = [...state.tasks.keys()];
  const snapshotVersion = taskSnapshotVersion;
  const updates = new Map();
  pendingTaskClear = updates;
  try {
    const { tasks } = await rpc("download.clear_finished");
    const remaining = new Set(tasks.map(t => t.task_id));
    for (const id of before) {
      if (!remaining.has(id)) state.removedTaskIds.add(id);
    }
    const snapshot = snapshotVersion === taskSnapshotVersion ? tasks : [...state.tasks.values()].reverse();
    replaceTasks(snapshot, updates);
  } catch (e) {
    toast(e.message);
  } finally {
    pendingTaskClear = null;
    btn.disabled = false;
  }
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
  return /\[(tools|media|library[.]video)\]/i.test(item.text || "");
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
  const pg = currentPageName();
  const needPoll = (pg === "tasks" && isLogDrawerOpen("logDrawer"))
    || (pg === "settings" && isLogDrawerOpen("ffmpegLogDrawer"));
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
