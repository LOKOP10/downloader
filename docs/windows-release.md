# Windows 发布与打包

## 选择分发形式

桌面端面向 Windows 10 / 11 x64，需要 Microsoft Edge WebView2 Runtime。网页登录与风控增强通过 Playwright 驱动本机 Microsoft Edge。

| 分发形式 | 文件 | 使用方式 |
| --- | --- | --- |
| 单文件直跑版 | `vdl-app-<版本>-windows-x64.exe` | 直接运行，首次启动时将内置 FFmpeg 与 FFprobe 释出到同级 `tools/`。轻量构建名为 `vdl-app-<版本>-windows-x64-lite.exe`，可将媒体工具放进同级 `tools/`，或从应用设置下载。需要 Sidecar 的功能需另配环境。 |
| 完整绿色便携包 | `VideoDownloader-<版本>-portable.zip` | 解压整个目录后运行 `vdl-app.exe`。随包已带 `vdl-cli.exe`、`tools/` 中的 FFmpeg 和 FFprobe，以及 `sidecar/` 中的可移动 Python、Python 依赖、Playwright 驱动和 Node.js。解压后可直接使用随包环境。 |
| NSIS 安装包 | `*-setup.exe` | 沿用手工制作和安装流程，具体组件以对应版本的发布说明为准。 |

## 本地组装

以下命令从仓库的 `vdl-rs/` 目录执行。先准备 Windows SDK（包括 `rc.exe`）、x64 MSVC Rust 1.88.0 或更高版本及 `Cargo.lock` 所需的本地缓存。脚本使用 PowerShell 5.1 或更新版本。完整包还需要 Git 工作副本、两份可直接运行的 Windows x64 媒体工具和已备好的可移动 Python。

### 轻量单文件

```powershell
$env:VDL_EMBED_FFMPEG = '0'
cargo build --release --locked --offline --target x86_64-pc-windows-msvc --target-dir target/release-lite -p vdl-app -p vdl-cli
if ($LASTEXITCODE -ne 0) { throw 'Cargo build failed' }
$liteBin = 'target/release-lite/x86_64-pc-windows-msvc/release'
./package-windows.ps1 -Variant Lite -BinDir $liteBin
```

### 内置 FFmpeg 的单文件

先将 `ffmpeg.exe` 和 `ffprobe.exe` 放入 `vdl-rs/tools/`。打包器会读取 EXE 的版本资源并检查内嵌归档里的两项媒体工具。更新发行版本时，同步 `vdl-rs/Cargo.toml` 与 `vdl-rs/assets/app.rc`。

```powershell
$env:VDL_EMBED_FFMPEG = '1'
cargo build --release --locked --offline --target x86_64-pc-windows-msvc --target-dir target/release-standalone -p vdl-app
if ($LASTEXITCODE -ne 0) { throw 'Cargo build failed' }
./package-windows.ps1 -Variant Standalone -BinDir target/release-standalone/x86_64-pc-windows-msvc/release
```

### 完整绿色便携包

使用轻量构建步骤得到的两个 EXE，媒体工具作为包内 `tools/` 文件提供。准备一份干净的 Windows x64 embeddable Python 发行包。其 `pythonXY._pth` 需包含标准库 ZIP、`.`、`Lib/site-packages` 和 `import site` 四行有效配置。发布用 Python 环境需要能随目录移动，直接复制开发机的 `venv` 会引用本机的 Python 安装路径。

用与该 embeddable Python 相同版本和架构的普通 Python，把本地 wheelhouse 中的依赖安装到其 `Lib/site-packages`。以下以 Python 3.12 x64 为例。保留用于装配的 Python、wheel 集合和媒体工具以复用相同输入。

```powershell
$pythonRuntime = 'C:/release-inputs/python-embed-win64'
$wheelhouse = 'C:/release-inputs/wheels'
py -3.12 -m pip --disable-pip-version-check install --no-index --find-links $wheelhouse --only-binary=:all: --no-compile --target "$pythonRuntime/Lib/site-packages" -r sidecar/requirements.txt
if ($LASTEXITCODE -ne 0) { throw 'Offline Sidecar dependency installation failed' }
./package-windows.ps1 -Variant Portable -BinDir $liteBin -MediaToolsDir ./tools -PythonRuntimeDir $pythonRuntime
```

完整包使用 Playwright wheel 随附的 Node.js 20 或更新版本，并将同一 Node.js 放进 `sidecar/app/`，供小红书签名代码发现。Playwright 驱动本机安装的 Microsoft Edge。

### 校验发布文件

脚本只读取预先准备的组件，按 Cargo 中的版本写入仓库根目录的 `dist/<版本>/`。同名产物会使脚本退出。每种 `-Variant` 生成各自的 `manifest-<variant>.json` 和 `SHA256SUMS-<variant>.txt`，其中 `<variant>` 为 `lite`、`standalone` 或 `portable`。清单记录目标、版本、锁文件与发布文件的 SHA256，以及对应的包内组件哈希。ZIP 条目按相对路径排序并使用固定时间戳。现有手工 NSIS 安装包可按其原有流程单独校验。

```powershell
Get-FileHash -Algorithm SHA256 ../dist/2.2.0/VideoDownloader-2.2.0-portable.zip
```

将计算结果与同行文件名对应的 SHA256 比对。发布前在独立 Windows 目录解压或启动所选形态，核对应用版本、`vdl-cli.exe`（便携包）和媒体工具。完整包还需核对不依赖系统 Python / Node.js 的 Sidecar 启动与本机 Edge 登录。历史变更和当时发布文件的大小与哈希见 [Windows v2.2.0 发布说明](../release-notes/v2.2.0.md)。
