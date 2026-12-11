//! 持久化 Python Sidecar 守护桥接（零多次冷启动开销，覆盖 yt-dlp、禁漫反混淆下载、Edge 登录、抖音作者全量批量抓取、动态 WebP 合成）。
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use vdl_core::models::VideoInfo;
use vdl_core::paths::discover_runtime_paths;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

pub fn find_sidecar_python(_hint: &Path) -> Option<(PathBuf, PathBuf)> {
    let rt = discover_runtime_paths();
    match (rt.sidecar_python, rt.sidecar_root) {
        (Some(py), Some(root)) => Some((py, root)),
        _ => None,
    }
}

/// 解析内核热更覆盖目录：与 config.json 同级，随应用数据一起迁移，删掉即回滚。
pub fn core_override_dir() -> PathBuf {
    let rt = discover_runtime_paths();
    rt.config_path
        .parent()
        .map(|p| p.join("core_override"))
        .unwrap_or_else(|| PathBuf::from("core_override"))
}

/// 驻留式 JSON-Lines Python Sidecar 脚本：启动一次常驻内存，逐行接收请求并返回结果。
const RESIDENT_BRIDGE_PY: &str = r##"
import dataclasses, hashlib, json, logging, os, sys, tempfile, traceback

sys.stdout.reconfigure(encoding="utf-8", line_buffering=True)
sys.stdin.reconfigure(encoding="utf-8")

# —— 解析内核热更新：把覆盖目录里的包插到 sys.path 最前，优先于内置版本 ——
def _install_core_override():
    base = (os.environ.get("VDL_CORE_OVERRIDE") or "").strip()
    if not base or not os.path.isdir(base):
        return
    for entry in sorted(os.listdir(base)):
        full = os.path.join(base, entry)
        if os.path.isdir(full) and full not in sys.path:
            sys.path.insert(0, full)

_install_core_override()

_PY_LOGS = []
class _BufLogHandler(logging.Handler):
    def emit(self, record):
        try:
            lvl = "ERROR" if record.levelno >= logging.ERROR else ("WARNING" if record.levelno >= logging.WARNING else "INFO")
            _PY_LOGS.append([lvl, record.name, self.format(record)])
        except Exception:
            pass

_vdl_logger = logging.getLogger("vdl")
_vdl_logger.setLevel(logging.INFO)
_vdl_handler = _BufLogHandler()
_vdl_handler.setFormatter(logging.Formatter("%(message)s"))
_vdl_logger.addHandler(_vdl_handler)

from app.core.site_ctx import SiteContext
from app.core.sites import parse_share
from app.core.parser import DouyinParser
from app.core import browser_bridge, proxy as core_proxy

_JM_PREVIEWS = {}

def _make_ctx(p):
    return SiteContext(
        cookie=p.get("cookie", ""),
        x_cookie=p.get("x_cookie", ""),
        ins_cookie=p.get("ins_cookie", ""),
        bili_cookie=p.get("bili_cookie", ""),
        xhs_cookie=p.get("xhs_cookie", ""),
        jm_cookie=p.get("jm_cookie", ""),
        yt_cookie=p.get("yt_cookie", ""),
        base_dir=p.get("base_dir", ""),
        dy_profile_dir=p.get("dy_profile_dir", ""),
        x_profile_dir=p.get("x_profile_dir", ""),
        ins_profile_dir=p.get("ins_profile_dir", ""),
        xhs_profile_dir=p.get("xhs_profile_dir", ""),
        jm_profile_dir=p.get("jm_profile_dir", ""),
        yt_profile_dir=p.get("yt_profile_dir", ""),
    )

_LAST_PROXY_CFG = None

def _apply_proxy(p):
    global _LAST_PROXY_CFG
    mode = p.get("proxy_mode")
    val = p.get("proxy_value", "")
    if mode:
        cfg = (mode, val)
        if cfg != _LAST_PROXY_CFG:
            core_proxy.configure(mode, val)
            _LAST_PROXY_CFG = cfg
        core_proxy.install()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    req_id = 0
    _PY_LOGS.clear()
    try:
        req = json.loads(line)
        req_id = req.get("id", 0)
        cmd = req.get("cmd", "")
        p = req.get("params") or {}
        _apply_proxy(p)

        if cmd == "ping":
            res = {"pong": True}
        elif cmd == "core_update_status":
            from app.core import core_update as _cu
            res = _cu.status()
        elif cmd == "core_update_check":
            from app.core import core_update as _cu
            res = _cu.check()
        elif cmd == "core_update_install":
            from app.core import core_update as _cu
            res = _cu.install()
        elif cmd == "core_update_rollback":
            from app.core import core_update as _cu
            res = _cu.rollback()
        elif cmd == "parse_share":
            ctx = _make_ctx(p)
            inp_text = p.get("input", "")
            info = parse_share(inp_text, ctx)
            res = dataclasses.asdict(info)
        elif cmd == "resolve_user":
            parser = DouyinParser(p.get("cookie", ""), profile_dir=p.get("dy_profile_dir", ""))
            sec_uid, resolved = parser.resolve_user(p.get("input", ""))
            res = {"sec_uid": sec_uid, "resolved_url": resolved}
        elif cmd == "fetch_user_posts":
            from app.core.dyapi import fetch_user_posts_http
            sec_uid = p.get("sec_uid", "")
            cookie = p.get("cookie", "")
            prof = p.get("dy_profile_dir", "")
            max_cursor = int(p.get("max_cursor", 0) or 0)
            http_res = None
            if max_cursor == 0:
                try:
                    http_res = fetch_user_posts_http(sec_uid, cookie, profile_dir=prof)
                except Exception:
                    http_res = None
            if http_res is not None:
                raw_items, nick, limited, _exp = http_res
                dp = DouyinParser(cookie, profile_dir=prof)
                infos = []
                for it in raw_items:
                    try:
                        infos.append(dataclasses.asdict(dp._build_info(it)))
                    except Exception:
                        pass
                res = {"items": infos, "next_cursor": 0, "has_more": False, "nickname": nick, "limited": limited}
            else:
                raw_items, nick, limited, _expected = browser_bridge.fetch_user_posts(
                    sec_uid, profile_dir=prof or None, max_cursor=max_cursor
                )
                dp = DouyinParser(cookie, profile_dir=prof)
                infos = []
                for it in raw_items:
                    try:
                        infos.append(dataclasses.asdict(dp._build_info(it)))
                    except Exception:
                        pass
                res = {"items": infos, "next_cursor": 0, "has_more": False, "nickname": nick, "limited": limited}
        elif cmd == "jm_preview_open":
            from app.core.jmcomic_bridge import JmPreview
            spec = p.get("spec", "")
            cookie = p.get("jm_cookie", "")
            if not spec.startswith("jmcomic://"):
                kind = p.get("kind", "album") or "album"
                spec = f"jmcomic://{kind}/{spec}"
            sess = JmPreview(spec, cookie=cookie)
            sid = hashlib.sha1(f"{spec}:{len(_JM_PREVIEWS)}".encode("utf-8")).hexdigest()[:12]
            if len(_JM_PREVIEWS) >= 3:
                _JM_PREVIEWS.pop(next(iter(_JM_PREVIEWS)))
            _JM_PREVIEWS[sid] = sess
            chapters = [{"index": i, "title": sess.chapter_title(i)} for i in range(sess.chapter_count)]
            first_pages = sess.page_count(0) if sess.chapter_count > 0 else 0
            res = {
                "session_id": sid,
                "chapter_count": sess.chapter_count,
                "chapters": chapters,
                "first_chapter_pages": first_pages,
            }
        elif cmd == "jm_preview_page":
            sid = p.get("session_id", "")
            sess = _JM_PREVIEWS.get(sid)
            if sess is None:
                raise ValueError("预览会话已过期，请重新打开预览")
            chapter = int(p.get("chapter", 0) or 0)
            page = int(p.get("page", 0) or 0)
            cache_dir = p.get("cache_dir") or tempfile.gettempdir()
            os.makedirs(cache_dir, exist_ok=True)
            total_pages = sess.page_count(chapter)
            out_path = os.path.join(cache_dir, f"jm_prev_{sid}_c{chapter}_p{page}.png")
            if not os.path.isfile(out_path) or os.path.getsize(out_path) == 0:
                png_bytes = sess.page_bytes(chapter, page)
                with open(out_path, "wb") as f:
                    f.write(png_bytes)
            res = {
                "path": out_path,
                "chapter": chapter,
                "page": page,
                "page_count": total_pages,
                "chapter_title": sess.chapter_title(chapter),
            }
        elif cmd == "jm_fetch_cover":
            from app.core.jmcomic_bridge import fetch_cover_bytes
            album_id = "".join(ch for ch in str(p.get("album_id", "")) if ch.isdigit())
            cache_dir = p.get("cache_dir") or tempfile.gettempdir()
            os.makedirs(cache_dir, exist_ok=True)
            out_path = os.path.join(cache_dir, f"jm_cover_{album_id}.jpg") if album_id else ""
            if out_path and (not os.path.isfile(out_path) or os.path.getsize(out_path) == 0):
                raw_bytes = fetch_cover_bytes(album_id, cookie=p.get("jm_cookie", ""))
                if raw_bytes:
                    tmp_path = out_path + ".tmp"
                    with open(tmp_path, "wb") as f:
                        f.write(raw_bytes)
                    os.replace(tmp_path, out_path)
            res = {"path": out_path if out_path and os.path.isfile(out_path) and os.path.getsize(out_path) > 0 else ""}
        elif cmd == "download_jmcomic":
            from app.core.jmcomic_bridge import download_jmcomic
            spec = p.get("spec") or ""
            if not spec:
                kind = p.get("kind", "album") or "album"
                jid = p.get("id_or_url", "")
                spec = f"jmcomic://{kind}/{jid}"
            save_dir = p.get("save_dir") or p.get("save_root", "")
            out_dir = download_jmcomic(spec, save_dir, cookie=p.get("jm_cookie", ""))
            res = {"folder": out_dir}
        elif cmd == "login_site":
            plat = p.get("platform", "douyin")
            prof = p.get("profile_dir", "")
            fn_map = {
                "douyin": browser_bridge.login,
                "x": browser_bridge.login_x,
                "instagram": browser_bridge.login_instagram,
                "bilibili": browser_bridge.login_bilibili,
                "xiaohongshu": browser_bridge.login_xiaohongshu,
                "jmcomic": browser_bridge.login_jmcomic,
                "youtube": browser_bridge.login_youtube,
            }
            fn = fn_map.get(plat)
            if not fn:
                raise ValueError(f"不支持登录平台: {plat}")
            ok, msg = fn(prof)
            res = {"ok": bool(ok), "cookie_or_msg": msg}
        elif cmd == "convert_webp":
            from app.core.webp_converter import merge_webps
            out = merge_webps(
                p.get("sources", []),
                p.get("destination", ""),
                background=p.get("background", "#ffffff"),
                crf=int(p.get("crf", 18)),
                overwrite=bool(p.get("overwrite", True)),
                ffmpeg=p.get("ffmpeg") or None,
            )
            res = out
        else:
            raise ValueError(f"未知命令: {cmd}")
        logs_out = _PY_LOGS[:]
        _PY_LOGS.clear()
        print(json.dumps({"id": req_id, "ok": True, "data": res, "logs": logs_out}, ensure_ascii=False), flush=True)
    except Exception as e:
        logs_out = _PY_LOGS[:]
        _PY_LOGS.clear()
        print(json.dumps({"id": req_id, "ok": False, "error": f"{type(e).__name__}: {e}", "logs": logs_out}, ensure_ascii=False), flush=True)
"##;

/// 短命流式任务脚本（用于 WebP 转换、禁漫下载等长耗时/可取消/需逐帧或逐页报进度的任务）。
const STREAM_JOB_PY: &str = r##"
import json, logging, sys

sys.stdout.reconfigure(encoding="utf-8", line_buffering=True)
sys.stdin.reconfigure(encoding="utf-8")

def _emit(obj):
    print(json.dumps(obj, ensure_ascii=False), flush=True)

class _StreamLogHandler(logging.Handler):
    def emit(self, record):
        try:
            lvl = "ERROR" if record.levelno >= logging.ERROR else ("WARNING" if record.levelno >= logging.WARNING else "INFO")
            _emit({"type": "log", "level": lvl, "module": record.name, "message": self.format(record)})
        except Exception:
            pass

_sl = logging.getLogger("vdl")
_sl.setLevel(logging.INFO)
_sh = _StreamLogHandler()
_sh.setFormatter(logging.Formatter("%(message)s"))
_sl.addHandler(_sh)

from app.core import browser_bridge, proxy as core_proxy

try:
    req = json.loads(sys.stdin.readline())
    cmd = req.get("cmd", "")
    p = req.get("params") or {}
    mode = p.get("proxy_mode")
    if mode:
        core_proxy.configure(mode, p.get("proxy_value", ""))
        core_proxy.install()

    def _on_progress(done, total, msg=""):
        _emit({"type": "progress", "done": int(done), "total": int(total), "message": str(msg)})

    if cmd == "convert_webp":
        from app.core.webp_converter import merge_webps
        out = merge_webps(
            p.get("sources", []),
            p.get("destination", ""),
            background=p.get("background", "#ffffff"),
            crf=int(p.get("crf", 18)),
            overwrite=bool(p.get("overwrite", False)),
            progress_cb=_on_progress,
            ffmpeg=p.get("ffmpeg") or None,
        )
        _emit({"type": "result", "ok": True, "data": out})
    elif cmd == "download_jmcomic":
        from app.core.jmcomic_bridge import download_jmcomic
        spec = p.get("spec") or f"jmcomic://{p.get('kind', 'album')}/{p.get('id_or_url', '')}"
        save_dir = p.get("save_dir") or p.get("save_root", "")
        out_dir = download_jmcomic(
            spec,
            save_dir,
            cookie=p.get("jm_cookie", ""),
            progress_cb=lambda d, t: _on_progress(d, t, f"第 {d}/{t or '?'} 页"),
        )
        _emit({"type": "result", "ok": True, "data": {"folder": out_dir}})
    elif cmd == "login_site":
        plat = p.get("platform", "douyin")
        prof = p.get("profile_dir", "")
        fn_map = {
            "douyin": browser_bridge.login,
            "x": browser_bridge.login_x,
            "instagram": browser_bridge.login_instagram,
            "bilibili": browser_bridge.login_bilibili,
            "xiaohongshu": browser_bridge.login_xiaohongshu,
            "jmcomic": browser_bridge.login_jmcomic,
            "youtube": browser_bridge.login_youtube,
        }
        fn = fn_map.get(plat)
        if not fn:
            raise ValueError(f"不支持登录平台: {plat}")
        ok, msg = fn(prof)
        _emit({"type": "result", "ok": True, "data": {"ok": bool(ok), "cookie_or_msg": msg}})
    else:
        raise ValueError(f"未知流式任务命令: {cmd}")
except Exception as e:
    _emit({"type": "result", "ok": False, "error": f"{type(e).__name__}: {e}"})
"##;

struct WorkerProc {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

static WORKER: OnceLock<Arc<Mutex<Option<WorkerProc>>>> = OnceLock::new();
static WORKER_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn worker_slot() -> &'static Arc<Mutex<Option<WorkerProc>>> {
    WORKER.get_or_init(|| Arc::new(Mutex::new(None)))
}

/// 窗口退出前无锁快速清理常驻 Sidecar 子进程，避免关窗后后台残留 `python.exe`。
pub fn shutdown_worker_best_effort() {
    let pid = WORKER_PID.swap(0, std::sync::atomic::Ordering::SeqCst);
    if let Ok(mut guard) = worker_slot().try_lock() {
        if let Some(mut w) = guard.take() {
            let _ = w.child.start_kill();
        }
    }
    if pid != 0 {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut killer = std::process::Command::new("taskkill");
            killer.creation_flags(CREATE_NO_WINDOW);
            let _ = killer.args(["/F", "/T", "/PID", &pid.to_string()]).output();
        }
    }
}

async fn ensure_worker(hint: &Path) -> Result<(), String> {
    let mut guard = worker_slot().lock().await;
    if let Some(ref mut w) = *guard {
        if w.child.try_wait().ok().flatten().is_none() {
            return Ok(());
        }
    }
    let (py, proj_root) = find_sidecar_python(hint)
        .ok_or_else(|| "未找到 Python Sidecar (.venv) 环境".to_string())?;
    let mut cmd = Command::new(&py);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.current_dir(&proj_root)
        .env("PYTHONUTF8", "1")
        .env("VDL_CORE_OVERRIDE", core_override_dir())
        .arg("-u")
        .arg("-c")
        .arg(RESIDENT_BRIDGE_PY)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| format!("启动 Sidecar 失败: {e}"))?;
    WORKER_PID.store(child.id().unwrap_or(0), std::sync::atomic::Ordering::SeqCst);
    let stdin = child.stdin.take().ok_or("Sidecar stdin missing")?;
    let stdout = child.stdout.take().ok_or("Sidecar stdout missing")?;
    *guard = Some(WorkerProc {
        child,
        stdin: BufWriter::new(stdin),
        stdout: BufReader::new(stdout),
        next_id: 1,
    });
    Ok(())
}

pub async fn call_sidecar(
    hint: &Path,
    cmd_name: &str,
    params: Value,
    timeout_secs: u64,
) -> Result<Value, String> {
    ensure_worker(hint).await?;
    let mut guard = worker_slot().lock().await;
    let w = guard.as_mut().ok_or("Sidecar 未初始化")?;
    let req_id = w.next_id;
    w.next_id += 1;

    let line = json!({ "id": req_id, "cmd": cmd_name, "params": params }).to_string();
    w.stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| format!("Sidecar 写入失败: {e}"))?;
    w.stdin
        .write_all(b"\n")
        .await
        .map_err(|e| format!("Sidecar 换行失败: {e}"))?;
    w.stdin
        .flush()
        .await
        .map_err(|e| format!("Sidecar flush 失败: {e}"))?;

    let mut resp_line = String::new();
    let read_res = tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        w.stdout.read_line(&mut resp_line),
    )
    .await;

    match read_res {
        Ok(Ok(n)) if n > 0 => {
            let v: Value = serde_json::from_str(&resp_line)
                .map_err(|e| format!("Sidecar 返回非 JSON: {e} ({resp_line})"))?;
            if let Some(arr) = v["logs"].as_array() {
                for entry in arr {
                    if let Some(items) = entry.as_array() {
                        let lvl = items.first().and_then(|x| x.as_str()).unwrap_or("INFO");
                        let mod_name = items.get(1).and_then(|x| x.as_str()).unwrap_or("sidecar");
                        let msg = items.get(2).and_then(|x| x.as_str()).unwrap_or("");
                        if !msg.is_empty() {
                            vdl_core::applog::append(lvl, mod_name, msg);
                        }
                    }
                }
            }
            if v["ok"].as_bool() == Some(true) {
                Ok(v["data"].clone())
            } else {
                Err(v["error"]
                    .as_str()
                    .unwrap_or("Sidecar 执行失败")
                    .to_string())
            }
        }
        _ => {
            // 超时或 EOF：清理已损坏的子进程以备下次重建
            WORKER_PID.store(0, std::sync::atomic::Ordering::SeqCst);
            let _ = w.child.kill().await;
            *guard = None;
            Err(format!("Sidecar 命令 `{cmd_name}` 超时或异常退出"))
        }
    }
}

/// 热更状态：当前生效版本与覆盖目录（不联网）。
pub async fn core_update_status(hint: &Path) -> Result<Value, String> {
    call_sidecar(hint, "core_update_status", json!({}), 20).await
}

/// 检查 PyPI 是否有新版解析内核（联网，只查不下载）。
pub async fn core_update_check(hint: &Path) -> Result<Value, String> {
    call_sidecar(hint, "core_update_check", json!({}), 90).await
}

/// 下载并安装新版解析内核；装完调用 `restart_sidecar` 让新版本生效。
pub async fn core_update_install(hint: &Path) -> Result<Value, String> {
    call_sidecar(hint, "core_update_install", json!({}), 240).await
}

/// 回滚到随版本发布的内置内核（删除覆盖目录内容）。
pub async fn core_update_rollback(hint: &Path) -> Result<Value, String> {
    call_sidecar(hint, "core_update_rollback", json!({}), 30).await
}

/// 重启常驻 Sidecar，让刚装上的覆盖版本生效（下次调用会自动重新拉起）。
pub fn restart_sidecar() {
    shutdown_worker_best_effort();
}

pub async fn warmup_worker(
    hint: &Path,
    proxy_mode: &str,
    proxy_value: &str,
) -> Result<(), String> {
    let params = json!({
        "proxy_mode": proxy_mode,
        "proxy_value": proxy_value,
    });
    let _ = call_sidecar(hint, "ping", params, 15).await?;
    Ok(())
}

pub async fn parse_via_python_sidecar(
    base_dir: &Path,
    input_text: &str,
    mut ctx_json: Value,
) -> Result<VideoInfo, String> {
    if let Some(obj) = ctx_json.as_object_mut() {
        obj.insert("input".into(), Value::String(input_text.to_string()));
    }
    let data = call_sidecar(base_dir, "parse_share", ctx_json, 90).await?;
    serde_json::from_value::<VideoInfo>(data)
        .map_err(|e| format!("Sidecar VideoInfo 反序列化失败: {e}"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserPostsPage {
    pub items: Vec<VideoInfo>,
    pub next_cursor: i64,
    pub has_more: bool,
    pub nickname: String,
    pub limited: bool,
}

/// 异步流式执行 Sidecar 重任务（不阻塞常驻解析通道，支持逐帧/逐页进度与即时 kill 取消）。
pub async fn call_sidecar_streaming<F>(
    hint: &Path,
    cmd_name: &str,
    params: Value,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    mut on_progress: F,
) -> Result<Value, String>
where
    F: FnMut(u64, u64, String),
{
    use std::sync::atomic::Ordering;

    let (py, proj_root) = find_sidecar_python(hint)
        .ok_or_else(|| "未找到 Python Sidecar (.venv) 环境".to_string())?;
    let mut cmd = Command::new(&py);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.current_dir(&proj_root)
        .env("PYTHONUTF8", "1")
        .env("VDL_CORE_OVERRIDE", core_override_dir())
        .arg("-u")
        .arg("-c")
        .arg(STREAM_JOB_PY)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| format!("启动 Sidecar 任务失败: {e}"))?;
    let mut stdin = BufWriter::new(child.stdin.take().ok_or("Sidecar stdin missing")?);
    let mut stdout = BufReader::new(child.stdout.take().ok_or("Sidecar stdout missing")?);

    let line = json!({ "cmd": cmd_name, "params": params }).to_string();
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| format!("写入 Sidecar 失败: {e}"))?;
    stdin.write_all(b"\n").await.map_err(|e| format!("写入换行失败: {e}"))?;
    stdin.flush().await.map_err(|e| format!("flush 失败: {e}"))?;
    drop(stdin);

    let mut line_buf = String::new();
    loop {
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err("已取消".into());
        }
        line_buf.clear();
        let read_fut = stdout.read_line(&mut line_buf);
        let n = tokio::select! {
            res = read_fut => res.map_err(|e| format!("读取 Sidecar 输出失败: {e}"))?,
            _ = async {
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                    if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                        break;
                    }
                }
            } => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err("已取消".into());
            }
        };
        if n == 0 {
            let _ = child.wait().await;
            return Err(format!("Sidecar 任务 `{cmd_name}` 意外提前退出"));
        }
        if let Ok(v) = serde_json::from_str::<Value>(line_buf.trim()) {
            match v["type"].as_str().unwrap_or("") {
                "log" => {
                    let lvl = v["level"].as_str().unwrap_or("INFO");
                    let mod_name = v["module"].as_str().unwrap_or("sidecar");
                    let msg = v["message"].as_str().unwrap_or("");
                    if !msg.is_empty() {
                        vdl_core::applog::append(lvl, mod_name, msg);
                    }
                }
                "progress" => {
                    let done = v["done"].as_u64().unwrap_or(0);
                    let total = v["total"].as_u64().unwrap_or(0);
                    let msg = v["message"].as_str().unwrap_or("").to_string();
                    on_progress(done, total, msg);
                }
                "result" => {
                    let _ = child.wait().await;
                    if v["ok"].as_bool() == Some(true) {
                        return Ok(v["data"].clone());
                    } else {
                        return Err(v["error"].as_str().unwrap_or("任务执行失败").to_string());
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RESIDENT_BRIDGE_PY;

    #[test]
    fn resident_bridge_preserves_youtube_parse_errors_without_bare_fallback() {
        let parse_block = RESIDENT_BRIDGE_PY
            .split("elif cmd == \"parse_share\":")
            .nth(1)
            .and_then(|s| s.split("elif cmd == \"resolve_user\":").next())
            .expect("parse_share handler missing in RESIDENT_BRIDGE_PY");
        assert!(parse_block.contains("info = parse_share(inp_text, ctx)"));
        assert!(!parse_block.contains("except Exception as yt_err:"));
    }
}
