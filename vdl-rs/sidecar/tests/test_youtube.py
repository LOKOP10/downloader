# -*- coding: utf-8 -*-
"""YouTube 解析器日志诊断与异常处理回归测试。"""
import sys
import types
from pathlib import Path

import pytest

SIDECAR_ROOT = Path(__file__).resolve().parents[1]
if str(SIDECAR_ROOT) not in sys.path:
    sys.path.insert(0, str(SIDECAR_ROOT))

from app.core import youtube
from app.core.parser import ParseError


def test_friendly_error_prefers_solver_and_bot_logs_over_generic_error():
    exc = RuntimeError("ERROR: [youtube] bMBGCPSEZX8: Requested format is not available.")
    # 前置 webpage 429 与真实 EJS addOnDisposeCallback 失败同时存在时，优先提示签名组件问题
    logs = [
        "WARNING: [youtube] bMBGCPSEZX8: Unable to download webpage: HTTP Error 429: Too Many Requests",
        "WARNING: [youtube] [jsc] TypeError: a.addOnDisposeCallback is not a function",
        "WARNING: [youtube] bMBGCPSEZX8: n challenge solving failed: Some formats may be missing.",
    ]
    assert "yt-dlp" in youtube._friendly_error(exc, logs)

    # 即使异常文本不含人机验证关键词，也能从日志提取人机验证提示
    bot_logs = ["WARNING: [youtube] Sign in to confirm you\u2019re not a bot."]
    assert "人机验证" in youtube._friendly_error(exc, bot_logs)


def test_parse_youtube_surfaces_logger_cause_when_only_storyboards_remain(monkeypatch):
    class FakeDownloadError(Exception):
        pass

    class FakeYoutubeDL:
        def __init__(self, opts):
            self.logger = opts["logger"]

        def __enter__(self):
            return self

        def __exit__(self, *args):
            return False

        def extract_info(self, url, download=False):
            self.logger.warning("WARNING: [youtube] Sign in to confirm you're not a bot.")
            return {
                "id": "bMBGCPSEZX8",
                "title": "Test",
                "formats": [{"ext": "mhtml", "vcodec": "none", "acodec": "none", "url": "https://i.ytimg.com/sb.jpg"}],
            }

    fake_ytdlp = types.ModuleType("yt_dlp")
    fake_ytdlp.YoutubeDL = FakeYoutubeDL
    fake_utils = types.ModuleType("yt_dlp.utils")
    fake_utils.DownloadError = FakeDownloadError
    monkeypatch.setitem(sys.modules, "yt_dlp", fake_ytdlp)
    monkeypatch.setitem(sys.modules, "yt_dlp.utils", fake_utils)
    monkeypatch.setattr(youtube, "_install_player_js_disk_cache", lambda: None)
    monkeypatch.setattr(youtube, "_prepare_cookie_file", lambda c, p: None)

    with pytest.raises(ParseError, match="人机验证"):
        youtube.parse_youtube("https://youtu.be/bMBGCPSEZX8")


def test_parse_youtube_keeps_mp4_hint_when_no_diagnostic_warning(monkeypatch):
    class FakeDownloadError(Exception):
        pass

    class FakeYoutubeDL:
        def __init__(self, opts):
            self.logger = opts["logger"]

        def __enter__(self):
            return self

        def __exit__(self, *args):
            return False

        def extract_info(self, url, download=False):
            return {
                "id": "abc",
                "title": "WebM Only",
                "formats": [{"ext": "webm", "vcodec": "vp9", "acodec": "opus", "height": 1080, "url": "https://cdn.example/v.webm"}],
            }

    fake_ytdlp = types.ModuleType("yt_dlp")
    fake_ytdlp.YoutubeDL = FakeYoutubeDL
    fake_utils = types.ModuleType("yt_dlp.utils")
    fake_utils.DownloadError = FakeDownloadError
    monkeypatch.setitem(sys.modules, "yt_dlp", fake_ytdlp)
    monkeypatch.setitem(sys.modules, "yt_dlp.utils", fake_utils)
    monkeypatch.setattr(youtube, "_install_player_js_disk_cache", lambda: None)
    monkeypatch.setattr(youtube, "_prepare_cookie_file", lambda c, p: None)

    with pytest.raises(ParseError, match="没有可直接下载的 MP4"):
        youtube.parse_youtube("https://www.youtube.com/watch?v=abc")
