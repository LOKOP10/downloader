# -*- coding: utf-8 -*-
"""解析内核热更新：从 PyPI 拉取 yt-dlp / yt-dlp-ejs 新版本，装到独立覆盖目录，下次启动生效。

设计边界：
- 只更新纯 Python 包（yt-dlp、yt-dlp-ejs）；Rust 原生解析器仍随版本发布，不在热更范围内。
- 覆盖目录不碰安装目录：删掉即回滚，失败不影响内置版本。
- 下载后按 PyPI 返回的 sha256 校验，不通过直接丢弃。
- 官方源失败自动回退清华 TUNA 镜像。
- 校验 requires_python：解释器版本不够就不装，避免装上一个 import 即崩的包。
"""

import hashlib
import importlib.metadata as importlib_metadata
import json
import os
import shutil
import sys
import tempfile
import urllib.request
import zipfile

# 热更覆盖的包（PyPI 名 → 可接受的 wheel 标签）
CORE_PACKAGES = ("yt-dlp", "yt-dlp-ejs")

# 官方源在前，国内镜像兜底
INDEX_BASES = (
    "https://pypi.org",
    "https://pypi.tuna.tsinghua.edu.cn",
)

REQUEST_TIMEOUT = 25


def override_dir() -> str:
    """覆盖目录：由 Rust 侧通过 VDL_CORE_OVERRIDE 注入，缺省回退到 %APPDATA%/VDL/core_override。"""
    env = (os.environ.get("VDL_CORE_OVERRIDE") or "").strip()
    if env:
        return env
    appdata = (os.environ.get("APPDATA") or "").strip()
    if appdata:
        return os.path.join(appdata, "VDL", "core_override")
    return os.path.join(tempfile.gettempdir(), "vdl_core_override")


def _installed_version(name: str):
    try:
        return importlib_metadata.version(name)
    except Exception:
        return None


def _parse_version(text: str):
    """把 2026.12.6 这类版本号拆成可比较的整数元组，非数字段落按 0 处理。"""
    parts = []
    for seg in str(text).replace("-", ".").split("."):
        digits = "".join(ch for ch in seg if ch.isdigit())
        parts.append(int(digits) if digits else 0)
    return tuple(parts)


def _version_newer(latest: str, current) -> bool:
    if not current:
        return True
    try:
        return _parse_version(latest) > _parse_version(current)
    except Exception:
        return latest != current


def _python_ok(requires_python: str) -> bool:
    """粗略校验 requires_python（只处理 >=3.x 形式），避免装上不兼容的包。"""
    spec = (requires_python or "").strip()
    if not spec.startswith(">="):
        return True
    try:
        need = tuple(int(x) for x in spec[2:].split(".")[:2])
    except Exception:
        return True
    return sys.version_info[:2] >= need


def _http_get(url: str, timeout: int = REQUEST_TIMEOUT) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": "vdl-core-updater/1.0"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return resp.read()


def _release_meta(name: str):
    """返回 (version, requires_python, wheel_url, sha256, index_base)，按 INDEX_BASES 顺序尝试。"""
    last_err = None
    for base in INDEX_BASES:
        try:
            raw = _http_get(f"{base}/pypi/{name}/json")
            data = json.loads(raw.decode("utf-8"))
            version = data["info"]["version"]
            requires = data["info"].get("requires_python") or ""
            files = data.get("releases", {}).get(version) or []
            wheel = next((f for f in files if f.get("filename", "").endswith("-py3-none-any.whl")), None)
            if not wheel:
                wheel = next((f for f in files if f.get("filename", "").endswith(".whl")), None)
            if not wheel:
                last_err = f"{name} {version} 没有可用的 wheel"
                continue
            sha = (wheel.get("digests") or {}).get("sha256") or ""
            return version, requires, wheel["url"], sha, base
        except Exception as exc:  # noqa: BLE001 - 换下一个源
            last_err = f"{base}: {exc}"
            continue
    raise RuntimeError(f"查询 {name} 版本失败：{last_err}")


def check(names=CORE_PACKAGES) -> dict:
    """比对本地已装版本与 PyPI 最新版，不下载任何东西。"""
    rows = []
    for name in names:
        row = {"name": name, "installed": _installed_version(name), "latest": None,
               "update_available": False, "error": None}
        try:
            version, requires, _url, _sha, _base = _release_meta(name)
            row["latest"] = version
            if not _python_ok(requires):
                row["error"] = f"需要 Python {requires}，当前 {sys.version.split()[0]}"
            else:
                row["update_available"] = _version_newer(version, row["installed"])
        except Exception as exc:  # noqa: BLE001
            row["error"] = str(exc)
        rows.append(row)
    return {"override_dir": override_dir(), "python": sys.version.split()[0], "packages": rows}


def _sha256_of(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for block in iter(lambda: fh.read(1024 * 256), b""):
            h.update(block)
    return h.hexdigest()


def _download(url: str, dest: str) -> None:
    req = urllib.request.Request(url, headers={"User-Agent": "vdl-core-updater/1.0"})
    with urllib.request.urlopen(req, timeout=REQUEST_TIMEOUT) as resp, open(dest, "wb") as fh:
        shutil.copyfileobj(resp, fh)


def _prune_old(root: str, name: str, keep: str) -> None:
    """删掉同名包的旧版本目录，保证 sys.path 里只留一个版本。"""
    prefix = name.replace("-", "_") + "-"
    for entry in os.listdir(root):
        full = os.path.join(root, entry)
        if not os.path.isdir(full) or entry == keep:
            continue
        if entry.startswith(prefix) or entry.startswith(name + "-"):
            shutil.rmtree(full, ignore_errors=True)


def install(names=CORE_PACKAGES) -> dict:
    """下载并安装最新版到覆盖目录；返回每个包的结果，需重启 sidecar 才生效。"""
    root = override_dir()
    os.makedirs(root, exist_ok=True)
    updated, skipped, errors = [], [], []
    for name in names:
        try:
            version, requires, url, sha, _base = _release_meta(name)
            current = _installed_version(name)
            if not _version_newer(version, current):
                skipped.append({"name": name, "version": current, "reason": "已是最新"})
                continue
            if not _python_ok(requires):
                errors.append({"name": name, "error": f"需要 Python {requires}，当前 {sys.version.split()[0]}"})
                continue
            tmpdir = tempfile.mkdtemp(prefix=f"vdl_upd_{name}_")
            try:
                wheel_path = os.path.join(tmpdir, "pkg.whl")
                _download(url, wheel_path)
                actual = _sha256_of(wheel_path)
                if sha and actual != sha:
                    errors.append({"name": name, "error": "sha256 校验失败，已丢弃"})
                    continue
                stage = os.path.join(tmpdir, "stage")
                os.makedirs(stage, exist_ok=True)
                with zipfile.ZipFile(wheel_path) as zf:
                    zf.extractall(stage)
                target = os.path.join(root, f"{name}-{version}")
                if os.path.isdir(target):
                    shutil.rmtree(target, ignore_errors=True)
                shutil.move(stage, target)
                _prune_old(root, name, os.path.basename(target))
                updated.append({"name": name, "from": current, "to": version})
            finally:
                shutil.rmtree(tmpdir, ignore_errors=True)
        except Exception as exc:  # noqa: BLE001
            errors.append({"name": name, "error": str(exc)})
    return {
        "override_dir": root,
        "updated": updated,
        "skipped": skipped,
        "errors": errors,
        "restart_required": bool(updated),
    }


def rollback() -> dict:
    """删除覆盖目录下的全部热更包，回到随版本发布的内置版本。"""
    root = override_dir()
    removed = []
    if os.path.isdir(root):
        for entry in os.listdir(root):
            full = os.path.join(root, entry)
            if os.path.isdir(full):
                shutil.rmtree(full, ignore_errors=True)
                removed.append(entry)
    return {"override_dir": root, "removed": removed, "restart_required": bool(removed)}


def status() -> dict:
    """当前生效版本与覆盖目录状态。"""
    root = override_dir()
    return {
        "override_dir": root,
        "override_exists": os.path.isdir(root),
        "python": sys.version.split()[0],
        "packages": [{"name": n, "installed": _installed_version(n)} for n in CORE_PACKAGES],
        "overrides": sorted(os.listdir(root)) if os.path.isdir(root) else [],
    }