# 视频下载器

个人自用的多站点视频 / 漫画下载与处理工具。Windows 桌面端已全面重构升级为原生 **Rust + WebView2 (`vdl-rs/`)**，Android 端位于 `flutter_app/`；两者解析与下载链路独立。

仅供个人学习与备份使用。

## 目录结构

```
.
├── vdl-rs/                  # Windows 原生桌面端（Rust + WebView2 + Tokio）与 CLI
│   ├── crates/
│   │   ├── vdl-core/        # 配置、分片下载引擎、媒体代理、本地库、FFmpeg 工具封装
│   │   ├── vdl-parsers/     # 9 大站点原生 HTTP/2 解析 + 精简 Python Sidecar 桥接
│   │   ├── vdl-app/         # Win32 无边框窗口 + 工业控制面板前端 (ui/)
│   │   └── vdl-cli/         # 命令行工具与基准测试
│   └── sidecar/             # 轻量化风控/登录/禁漫/WebP 合成 Python 运行时（无 GUI）
├── flutter_app/             # Android 端（Flutter + 原生合成桥）
├── docs/                    # 设计与功能文档
├── release-notes/           # 各版本发布说明
└── website/                 # 静态下载展示页
```

## 快速开始

### Windows 桌面端 (`vdl-rs`)

环境要求：Windows 10 / 11（带 WebView2）、Rust 1.90+、MSVC 工具链、本机 Microsoft Edge；如需使用风控过盾、Edge 网页登录、禁漫与 WebP 合成 Sidecar 能力，需为 `vdl-rs/sidecar/` 配置 Python 3.10+ 虚拟环境。

```powershell
# 1. 可选：准备 Sidecar 运行时依赖
cd vdl-rs/sidecar
python -m venv .venv
.\.venv\Scripts\pip install -r requirements.txt

# 2. 编译与运行
cd ..
cargo test --workspace
cargo build --release -p vdl-app -p vdl-cli
.\target\release\vdl-app.exe
```

- 音视频合并、MP4 转 GIF 与导出原始帧依赖 `ffmpeg.exe` / `ffprobe.exe`（可置于 `vdl-rs/tools/` 或在应用「账号与设置」页一键下载）。
- `config.json`、`logs/`、`tools/`、`.venv/`、本地媒体库与 `target/` 均已通过 `.gitignore` 排除。

### Android 端 (`flutter_app`)

环境：Flutter 3.47（Dart 3.13）、Android SDK 34（`minSdk` 24）、JDK 17+。

```bash
cd flutter_app
flutter pub get
flutter build apk --release
flutter test
```

## 支持的站点

| 站点 | 能力 | 两端 |
|---|---|---|
| 抖音 | 去水印、作者主页批量、Live 动图转 GIF | 桌面 ✅ / 安卓 ✅ |
| B 站 | DASH 音视频合并、流畅预览自动降级 | 桌面 ✅ / 安卓 ✅ |
| 小红书 | App 分享链接解析（含实况图文） | 两端 ✅ |
| X (Twitter) | 敏感内容支持（Cookie / 登录） | 两端 ✅ |
| Instagram | 需登录内容与图集支持 | 仅桌面 |
| YouTube | 高画质音视频分离与后台登录 | 仅桌面 |
| Pornhub / hanime1 | 解析与 HLS/TLS 直链支持 | 桌面 ✅ / 安卓 ✅ |
| 禁漫天堂 | 在线章节预览、切片解码与漫画书架阅读器 | 两端 ✅ |

## 第三方代码与许可

本仓库**未声明许可证**（个人自用项目，保留所有权利）。未授权任何人使用、复制、修改或分发。

| 位置 | 来源 | 许可证 | 参与构建 |
|---|---|---|---|
| `vdl-rs/sidecar/app/core/xhsapi/` | [cv-cat/Spider_XHS](https://github.com/cv-cat/Spider_XHS)（派生裁剪） | **上游未声明** | Sidecar 运行时 |

## 免责

个人学习与备份用途，解析能力来自公开网页接口。下载、存储、传播内容的责任由使用者自负。
