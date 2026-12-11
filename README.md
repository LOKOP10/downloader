<p align="center">
  <img src="vdl-rs/assets/app.png" width="124" height="124" alt="VDL MK.II 图标" />
</p>

<h1 align="center">VDL MK.II — 精密多平台媒体工作站</h1>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-1.88%2B-orange?style=flat-square&logo=rust" alt="Rust 1.88+" />
  <img src="https://img.shields.io/badge/Windows-Win32_%2B_WebView2-0078D4?style=flat-square&logo=windows" alt="Windows Win32 + WebView2" />
  <img src="https://img.shields.io/badge/Engine-Tokio_%2B_HTTP%2F2-2B7AE4?style=flat-square" alt="Tokio + HTTP/2" />
  <img src="https://img.shields.io/badge/Android-Flutter_3.47-02569B?style=flat-square&logo=flutter" alt="Flutter 3.47" />
  <img src="https://img.shields.io/badge/Platforms-9_Sites-0E8A58?style=flat-square" alt="9 Platforms" />
  <img src="https://img.shields.io/badge/Version-v2.2.0-141820?style=flat-square" alt="v2.2.0" />
  <img src="https://img.shields.io/badge/License-GPL--3.0-3B4F66?style=flat-square" alt="GPL-3.0 License" />
</p>

---

## 界面一览

> **Gunmetal Dark 工业暗黑主控制台** · 无边框 Win11 Mica 窗口 · 单文件直跑版（首次运行自动释出内置 FFmpeg） · 首页就绪后显示启动用时

![VDL MK.II 首页解析控制台](docs/assets/shot-home.png)

| 下载任务总线与队列管理 | 媒体处理工具箱（WebP → MP4 / MP4 → GIF） |
| :---: | :---: |
| ![下载任务总线与队列管理](docs/assets/shot-tasks.png) | ![媒体处理工具箱](docs/assets/shot-tools.png) |
| **精密时间轴 · 无损原始帧截取 (`Raw Frame Scrubber`)** | **Braun 银灰陶瓷浅色主题 · 作者主页批量抓拍** |
| ![精密时间轴原始帧截取](docs/assets/shot-frames.png) | ![Braun 陶瓷浅色批量抓拍](docs/assets/shot-batch-light.png) |

---

## 架构与核心特性

桌面端优先使用 **原生 Rust** 解析和下载。YouTube、禁漫、Edge 网页登录及部分媒体处理能力按需启动 Python Sidecar。批量解析限制并发，检测到明确限流、登录要求或安全验证时暂停后续提交。

```mermaid
flowchart LR
    UI["WebView2 工业控制前端 · vdl-app/ui"] -->|JSON-RPC IPC| CORE["vdl-app + vdl-core · Tokio 调度与本地库"]
    CORE --> PARSER["vdl-parsers · 原生 HTTP/2 极速解析"]
    PARSER -->|常规链路| DL["分段并发下载引擎 · Overlapped I/O"]
    PARSER -->|JS 挑战 / Edge 登录 / 禁漫| SIDECAR["vdl-rs/sidecar · 常驻 JSON-Lines 桥接"]
    CORE --> PROXY["Hyper 本地媒体代理 · 自动降级预览"]
    CORE --> FF["FFmpeg / FFprobe · 合流与离线工坊"]
```

- **双模高速解析引擎**：原生 Rust 覆盖抖音、Bilibili、X、Instagram、小红书、Pornhub、Hanime1 快路径；抖音低画质兜底与 YouTube / 禁漫自动无缝切入常驻 Sidecar。
- **Overlapped 无锁并发落盘与 PCDN 躲避**：大文件自动多线程分片并发下载并按字节偏移原位写入，支持断点续传重连、B 站 CDN 质量优选（优先 UPOS / 自动躲避问题 PCDN）、下载完成自动写系统剪贴板（`CF_HDROP`）。
- **全局剪贴板链接嗅探**：Win32 原生低开销监控剪贴板序列号，自动识别 9 大平台分享文案、直链与禁漫车号（过滤 CDN 直链与纯数字噪音），并带自复制抑制与悬浮快捷解析条。
- **内置本地视频库与沉浸式播放器**：自动收录已下载媒体与扫描导入目录，支持封面提取、续播进度保存、单曲循环、倍速/全屏播放，以及 WebView2 流畅预览自动画质降级策略。
- **漫画书架与离线媒体工坊**：支持禁漫下载完成自动入库阅读、全本地化的 **WebP → MP4**、**两遍调色板 MP4 → GIF** 与 **毫秒级起止点逐帧导图**，底层直接复用同一套 `ffmpeg.exe` / `ffprobe.exe`。
- **双色工业交互体系**：内建 Gunmetal Dark 深色工作台与 Braun 银灰陶瓷浅色主题，支持 Win11 Mica 材质、10 套强调色与动画减弱模式，所有设置即时生效。

---

## 支持的站点

| 站点 | 解析链路（桌面端） | 核心能力 | 两端支持 |
| :--- | :--- | :--- | :---: |
| **抖音** | Rust 原生 + Sidecar 增强 | 无水印解析、多画质补全、作者主页批量、Live 动图转 GIF | 桌面 ✅ / 安卓 ✅ |
| **Bilibili** | Rust 原生 HTTP/2 | DASH 高码率音视频无损合流、UPOS CDN 优选、流畅降级预览 | 桌面 ✅ / 安卓 ✅ |
| **小红书** | Rust 原生 + Sidecar 兜底 | App 分享短链与网页解析（含实况图文） | 两端 ✅ |
| **X (Twitter)** | Rust 原生 + Sidecar 兜底 | 多清晰度视频与图集，支持 Cookie / Edge 登录态敏感内容 | 两端 ✅ |
| **Instagram** | Rust 原生 + Sidecar 兜底 | Reels / 帖子 / 多图集与登录态读取 | 仅桌面 |
| **YouTube** | Sidecar (`yt-dlp` + Node) | 高画质音视频分离合流与后台网页登录 | 仅桌面 |
| **Pornhub / Hanime1** | Rust 原生 HTTP/2 | 视频信息解析与 HLS / TLS 直链下载 | 桌面 ✅ / 安卓 ✅ |
| **禁漫天堂** | Sidecar (`jmcomic`) | 车号与链接直达、分章逐页解密预览、漫画书架阅读器 | 两端 ✅ |

---

## 工程结构

```text
.
├── vdl-rs/                  # Windows 原生桌面端（Rust + WebView2 + Tokio）与 CLI
│   ├── assets/              # 高折射单色水晶品牌图标资产 (.png / .ico / .svg / .rgba / .rc)
│   ├── crates/
│   │   ├── vdl-core/        # 配置、分片下载引擎、媒体代理、本地库、FFmpeg 封装
│   │   ├── vdl-parsers/     # 多平台原生解析与持久化 Sidecar JSON-Lines 桥接
│   │   ├── vdl-app/         # Win32 无边框窗口 + VDL MK.II 工业控制界面 (ui/)
│   │   └── vdl-cli/         # 命令行解析、下载与基准测试工具
│   └── sidecar/             # 轻量化风控/登录/禁漫/WebP 合成 Python 运行时（无 GUI）
├── flutter_app/             # Android 端（Flutter + 原生媒体合成桥）
├── docs/                    # 设计规格、功能细节与 README 界面截图 (docs/assets/)
├── release-notes/           # 各版本发布说明
└── website/                 # 静态下载展示页
```

---

## 快速开始

### Windows 桌面端 (`vdl-rs`)

源码构建需要 Windows 10 / 11 x64、WebView2 Runtime、Rust 1.88.0 或更高的 MSVC 工具链，以及带 Windows SDK 的 Visual Studio Build Tools。网页登录和风控增强会使用本机 Microsoft Edge。

```powershell
Set-Location vdl-rs
cargo test --workspace --locked
cargo build --release --locked -p vdl-app -p vdl-cli
./target/release/vdl-app.exe
```

从源码使用风控增强、Edge 网页登录、YouTube、禁漫或动态 WebP 合成时，在 `vdl-rs/` 下用 Python 3.10+ 初始化 Sidecar。YouTube JS 挑战使用 Playwright 随附的 Node.js（至少 20）。

```powershell
python -m venv ./sidecar/.venv
./sidecar/.venv/Scripts/python.exe -m pip install -r ./sidecar/requirements.txt
```

Windows 提供单文件直跑版（可选轻量构建）、完整绿色便携包和手工 NSIS 安装包。完整绿色便携包已带 FFmpeg、FFprobe、CLI、Python、Playwright 和 Node.js。分发内容、离线组装和 SHA256 校验见 [Windows 发布与打包](docs/windows-release.md)。

- **媒体合并组件**：音视频合流、MP4 转 GIF 与导出原始帧依赖 `ffmpeg.exe` 与 `ffprobe.exe`（可置于 `vdl-rs/tools/` 或在应用「账号与设置」页内一键在线下载）。
- **本地运行时目录**：`config.json`、`logs/`、`profiles/`、`tools/`、`.venv/`、本地媒体库记录与 `target/` 均已通过 `.gitignore` 排除，不会泄露个人登录凭据。

### Android 端 (`flutter_app`)

环境要求：Flutter 3.47（Dart 3.13+）、Android SDK 34（`minSdk` 24）、JDK 17+。

```bash
cd flutter_app
flutter pub get
flutter build apk --release
flutter test
```

---

## 开源许可与第三方代码

本项目主体代码依据 [GNU 通用公共许可证第 3 版（GPL-3.0）](LICENSE) 开源发布：可自由使用、修改、再分发，但分发修改版时必须同样以 GPL-3.0 公开完整源代码并保留原作者署名。

| 位置 | 来源 | 许可证 | 用途 |
| :--- | :--- | :--- | :--- |
| `vdl-rs/sidecar/app/core/xhsapi/` | [cv-cat/Spider_XHS](https://github.com/cv-cat/Spider_XHS)（派生裁剪） | **上游未声明** | Sidecar 小红书签名运行时 |

---

## 免责声明

本项目解析能力来自各平台公开网页接口；请遵守目标平台服务条款与内容版权，下载、存储与传播内容的责任均由使用者自负。
