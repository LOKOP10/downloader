# Windows 构建和分发

使用 MSVC Rust 工具链与 Windows SDK。桌面程序依赖 Microsoft Edge WebView2 Runtime 和系统媒体组件。构建时将HTML、CSS、JavaScript、通信站插画、图标及版本信息内嵌进可执行文件，不需要单独复制前端目录。

## 从源码构建

```powershell
Set-Location vdl-rs
cargo test --locked --workspace
cargo build --release --locked -p vdl-app -p vdl-cli
cargo build --release --locked -p vdl-cli --example package_vdl
./target/release/vdl-app.exe --smoke-test
./target/release/vdl-cli.exe media --help
```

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
| `VDL_UI_EXTENDED=1` | 使用隔离数据验证批量勾选、任务筛选、库搜索、工具文件区和菜单。深浅两种主题共生成 32 张截图。 |

## 获取内核

可以在应用设置页安装，也可以执行 `./target/release/vdl-cli.exe core install`。程序仅在自身目录及其 `tools` 子目录查找 Windows 独立版本，不使用系统 PATH 中的小型启动器。独立版包含上游运行所需的解释器，不需要安装系统 Python。

## 打包

下面的示例固定使用 [2026.12.12 官方发布](https://github.com/yt-dlp/yt-dlp/releases/tag/2026.12.12) 中的 `yt-dlp.exe`。如果换用其他版本，请从对应官方发布信息取得该版本的 SHA256。

```powershell
$sha = '4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6'
./target/release/examples/package_vdl.exe ./target/release ./target/release/yt-dlp.exe $sha ./dist/2.2.1/VideoDownloader-2.2.1-portable
```

打包工具只允许 `vdl-app.exe`、`vdl-cli.exe`、`yt-dlp.exe` 三个文件进入新目录。目标已存在时拒绝覆盖。打包前后逐文件核对摘要，发布前还应在干净目录运行桌面自检与 `vdl-cli.exe core status`。

首次运行会在当前程序目录建立本地数据。不要分发使用过的运行目录。更新时请保留个人配置、日志与书架，按需手动迁移到新版。
