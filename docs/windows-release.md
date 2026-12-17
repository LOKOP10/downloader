# Windows 构建和分发

使用 MSVC Rust 工具链与 Windows SDK。桌面程序依赖 Microsoft Edge WebView2 Runtime 和系统媒体组件。构建时将 HTML、CSS、JavaScript、通信站插画、图标及版本信息内嵌进可执行文件，不需要单独复制前端目录。

## 从源码构建

```powershell
Set-Location vdl-rs
cargo test --locked --workspace
cargo build --release --locked -p vdl-app
cargo build --release --locked -p vdl-cli --example package_vdl
./target/release/vdl-app.exe --smoke-test
```

`package_vdl` 是构建时使用的打包工具。桌面便携包只分发 `vdl-app.exe` 和 `yt-dlp.exe`。命令行程序可另行编译。

`--smoke-test` 检查内嵌启动资源和本地服务。要在独立数据目录中实际渲染深浅两个主题并检查批量停止，可在支持 WebView2 的 Windows 桌面会话中运行以下测试。

```powershell
$env:VDL_UI_TEST_DIR = Join-Path $env:TEMP ('_tmp_vdl_webview_' + [guid]::NewGuid().ToString('N'))
cargo test --locked -p vdl-app webview_renders_original_pages -- --ignored --test-threads=1
```

该测试使用隐藏窗口。截图和 WebView2 测试数据保存在指定的新目录。默认生成 18 张截图。

可在运行测试命令前设置以下环境变量。每次请使用新的测试目录。

| 变量 | 用途 |
| --- | --- |
| `VDL_UI_TEST_WIDTH` 和 `VDL_UI_TEST_HEIGHT` | 默认 1180 × 780，最小为 880 × 580，单位为逻辑像素。 |
| `VDL_UI_STRICT=1` | 检查页面和预览的横向溢出、侧栏与首页待机区的纵向溢出，以及弹出菜单是否越界。 |
| `VDL_UI_EXTENDED=1` | 使用隔离数据验证批量勾选、任务筛选、视频库和本地书架搜索、工具文件区、站点账号及菜单。深浅两种主题共生成 34 张截图。 |

- 测试使用合成的 4K 选档和本地视频样本，核对实际预览时画面与独立音轨的时间推进、暂停和切换作品后的释放。模拟站点拒绝时单独检查原因与官网入口。
- 需要手动验证公开单视频时，可设置 `VDL_PUBLIC_TEST_URL` 和新的 `VDL_UI_TEST_DIR`，运行 `cargo test --locked -p vdl-app public_video_from_home -- --ignored --nocapture --test-threads=1`。仅使用可公开访问的小红书或 YouTube 视频。测试不会读取原有站点配置，解析受限和播放器失败会分别报告。

## 获取内核

可在应用设置页安装内核，或从官方发行页取得独立版本。应用在自身目录及其 `tools` 子目录查找 `yt-dlp.exe`，不使用系统 PATH 中的小型启动器。独立版包含上游运行所需的解释器，无需安装系统 Python。

## 打包

下面的示例固定使用 [2026.12.12 官方发布](https://github.com/yt-dlp/yt-dlp/releases/tag/2026.12.12) 中的 `yt-dlp.exe`。如果换用其他版本，请从对应官方发布信息取得该版本的 SHA256。

```powershell
$sha = '4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6'
./target/release/examples/package_vdl.exe ./target/release ./target/release/yt-dlp.exe $sha ./dist/2.2.1/VideoDownloader-2.2.1-portable
```

打包工具逐文件校验摘要，目标目录已存在时拒绝覆盖。即使编译目录中还有命令行程序、配置或日志，输出也只包含桌面主程序和独立内核。

将输出目录压缩为 ZIP，再解压到新的临时目录。核对文件清单后运行其中的 `vdl-app.exe --smoke-test`，确认 `ok` 与 `kernel_ready` 均为 `true`。为最终 ZIP 生成 `SHA256SUMS.txt`，两者一并发布。

首次运行会在当前程序目录建立本地数据。不要分发使用过的运行目录。更新时请保留个人配置、日志与书架，按需手动迁移到新版。
