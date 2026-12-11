//! vdl-core: 原生高性能视频与漫画下载核心引擎
pub mod applog;
pub mod clipboard;
pub mod config;
pub mod domain;
pub mod download_plan;
pub mod downloader;
pub mod http_pool;
pub mod library;
pub mod media_proxy;
pub mod media_tools;
pub mod models;
pub mod paths;
pub mod proxy;
pub mod transport;

pub fn core_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
