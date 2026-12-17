# VDL MK.II · 本地媒体工作站

[下载 Windows x64 便携版 v2.2.1 修复版](https://github.com/LOKOP10/downloader/releases/download/v2.2.1-local-fix/VideoDownloader-2.2.1-portable-fix.zip) · [查看发布说明和校验值](https://github.com/LOKOP10/downloader/releases/tag/v2.2.1-local-fix)

便携版只包含 `vdl-app.exe` 和 `yt-dlp.exe`。将两者解压到同一可写目录，双击 `vdl-app.exe`。无需另装 Python、Node.js 或 FFmpeg。

## 桌面界面

首页支持直接粘贴和剪贴板解析。解析完成后，预览画面取代待机插画，画质选择与下载操作位于右侧。

![深色主题下的解析首页](docs/assets/vdl-receiver.png)

| 浅色主题 | 视频预览与分轨音量 |
| --- | --- |
| ![浅色主题下的解析首页](docs/assets/vdl-day.png) | ![画面上方的音量、静音与循环控件](docs/assets/vdl-preview.png) |
| **下载任务** | **媒体工具** |
| ![队列中的进度、速度和可用操作](docs/assets/vdl-queue.png) | ![WebP 文件选择和输出设置](docs/assets/vdl-tools.png) |
| **作者主页与批量勾选** | **原始帧导出与时间轴** |
| ![批量下载](docs/assets/vdl-batch.png) | ![原始帧导出](docs/assets/vdl-frames.png) |

截图来自 Windows WebView2，视频、作者和任务均使用本地演示数据。点击图片可查看原图。

## Windows 快速开始

单条解析支持粘贴分享链接、选择画质并加入队列。批量列表可以按作品去重，任务页显示进度、错误和日志。视频库、漫画书架和媒体工具可以离线使用。

- 支持 Windows 10/11 x64，需要 Microsoft Edge WebView2 Runtime 和 Windows 媒体组件。界面和插画已内嵌，独立解析内核使用官方 [yt-dlp Windows x64 发行版](https://github.com/yt-dlp/yt-dlp/releases)。
- 抖音、Bilibili、X、Instagram、小红书、Pornhub 和 Hanime1 由 Rust 解析。已知站点解析失败不会跨引擎重试，遇到明确的限流、拒绝、登录要求或验证时停止。作者主页只能读取公开作品。漫画书架可导入本地图片目录离线阅读。
- YouTube 和通用公开网页通过独立 yt-dlp 读取媒体信息。禁用用户脚本、插件、外部 JavaScript 运行时与自动重试。仅接收可直接传输的媒体地址，实际下载、合流和保存由 Rust 执行。需要登录、脚本求解或特殊清单的链接可能无法处理。
- 本地配置、日志和媒体库保存在程序目录，移动版本前请保留它们。发布工具不会打包个人配置或本地媒体。

详见 [桌面操作指南](docs/desktop-features.md)、[配置说明](docs/configuration.md) 和 [Windows 构建与分发](docs/windows-release.md)。

## 源码构建

桌面端使用 Rust 1.88+ 的 MSVC 工具链、Visual Studio Build Tools 和 Windows SDK。依赖由 Cargo 锁定。首次构建需联网下载依赖，已有缓存时可以加 `--offline`。

```powershell
Set-Location vdl-rs
cargo test --workspace --locked
cargo build --release --locked -p vdl-app
./target/release/vdl-app.exe
```

从源码构建后，可在「账号与设置」的「解析内核」中安装 `yt-dlp.exe`，用于 YouTube 和通用公开网页。也可以从官方发行页下载独立版本，放在主程序旁。

## 可选命令行工具

`vdl-cli.exe` 供终端和脚本使用，默认便携包不附带。需要时在 `vdl-rs` 目录单独编译。

```powershell
cargo build --release --locked -p vdl-cli
./target/release/vdl-cli.exe core status
./target/release/vdl-cli.exe media --help
./target/release/vdl-cli.exe media probe clip.mp4
./target/release/vdl-cli.exe media mux video.m4s audio.m4s joined.mp4
./target/release/vdl-cli.exe media cover clip.mp4 cover.jpg
./target/release/vdl-cli.exe media frames clip.mp4 frames 0.12 0.32
./target/release/vdl-cli.exe media gif clip.mp4 clip.gif 0.12 0.64
./target/release/vdl-cli.exe media webp joined-webp.mp4 first.webp second.webp
```

合流输入需为带初始化信息的独立轨道文件。`frames` 的末尾两个参数是开始和结束秒数，`gif` 的可选参数是开始秒数和持续秒数。H.264 编码质量使用系统编码器的质量档位。支持的解码格式和最大尺寸取决于 Windows 已安装的媒体组件。

## 目录

- `vdl-rs/crates/vdl-app` 包含无边框桌面窗口、内嵌前端 `ui/`、系统对话框和任务调度。
- `vdl-rs/crates/vdl-core` 包含网络传输、原生媒体处理、配置和媒体库。
- `vdl-rs/crates/vdl-parsers` 包含公开页面解析、独立内核适配和更新。
- `vdl-rs/crates/vdl-cli` 包含命令行程序和白名单打包工具。
- `flutter_app` 是独立的安卓项目，`website` 是静态下载站点。

## 其他平台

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

独立内核及其内置依赖按 [yt-dlp 发行许可](https://github.com/yt-dlp/yt-dlp#license) 分发。请在再分发前核对对应版本的授权和源码义务。

## 免责声明

本项目解析能力来自各平台公开网页接口；请遵守目标平台服务条款与内容版权，下载、存储与传播内容的责任均由使用者自负。
