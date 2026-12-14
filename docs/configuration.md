# 配置与运行说明

Windows 默认值见 `vdl-rs/crates/vdl-core/src/config.rs` 中的 `AppConfig::default`。配置保存在程序目录的 `config.json`，它可能包含个人站点设置，不应上传或打包。

## 主要配置

```jsonc
{
  "download_path": "",              // 留空则用 <用户目录>/Downloads/DouyinDownloader
  "cookie": "",                     // 抖音 Cookie
  "x_cookie": "",                   // X(Twitter)
  "ins_cookie": "",                 // Instagram
  "bili_cookie": "",                // Bilibili
  "xhs_cookie": "",                 // 小红书
  "clipboard_sniff": true,
  "naming_rule": "unique_id",       // unique_id / timestamp / author_title / title / id_title
  "max_concurrent": 3,              // 同时下载数
  "theme": "dark",                  // dark / light / auto
  "accent_color": "deepsea",
  "create_author_folder": true,     // 按作者建子目录
  "download_cover": false,          // 同时下载封面
  "auto_copy_file": true,           // 下载完成后复制文件到剪贴板
  "mica_effect": false,             // Win11 云母特效（会降低滚动流畅度）
  "reduce_motion": false,           // 关闭界面动效
  "timeout": 15,
  "segment_download": true,         // 多连接分段下载（IDM 式加速）
  "segment_connections": 8,
  "proxy_mode": "system",
  "proxy_value": ""
}
```

设置页提供直连、系统和手动三种代理选择。站点配置仅供已有解析功能使用。浏览器登录数据不会传给独立内核。安卓设置与 Windows 独立，仍由安卓应用管理。
