# Windows WebP 转 MP4

该功能已整合到原生「媒体工具」。操作说明、尺寸限制和时间轴规则见[桌面媒体处理](desktop-features.md#webp-转-mp4)。

Rust 读取 RIFF 头并逐帧解码、叠加透明背景，Windows Media Foundation 写入 H.264 视频轨。合并输出使用统一的偶数画布，视频末帧结束时间与源帧总时长对账后才会提交。

运行 `cargo test --locked -p vdl-core` 可检查原生媒体处理和异常保护。
