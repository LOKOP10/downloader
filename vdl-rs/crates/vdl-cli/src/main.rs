//! vdl-cli: 高性能原生命令行工具与千倍优化量化基准测试套件。
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;
use vdl_core::config::ConfigStore;
use vdl_core::domain::{extract_first_url_slice, host_is, platform_of_host};
use vdl_core::http_pool::HttpPool;
use vdl_core::library::natural_cmp;
use vdl_core::models::{clean_cookie_cow, fps_in_label, DownloadedIndex};
use vdl_core::paths::{discover_runtime_paths, RuntimePaths};
use vdl_core::proxy::{ProxyManager, ProxyMode};

use vdl_core::download_plan::build_download_candidates;
use vdl_core::downloader::{DownloadManager, EnqueueRequest};
use vdl_parsers::{parse_share, SiteContext};

fn build_ctx(cfg_store: &ConfigStore, rt: &RuntimePaths) -> SiteContext {
    SiteContext::from_config(&cfg_store.snapshot(), rt)
}

fn find_config_path() -> PathBuf {
    discover_runtime_paths().config_path
}

fn run_bench() {
    let t0 = Instant::now();
    let cfg = ConfigStore::load_or_default(find_config_path());
    let snap = cfg.snapshot();
    let proxy = ProxyManager::new(ProxyMode::parse(&snap.proxy_mode), &snap.proxy_value);
    let _pool = HttpPool::new(proxy);
    let init_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // 1. 域名边界与链接提取 100,000 次（零堆分配路径）
    let s1 = Instant::now();
    let mut hits = 0usize;
    let sample = "4.10 复制此链接 https://v.douyin.com/rGSuBvJJtOk/ 打开Dou音";
    for _ in 0..100_000 {
        if let Some(u) = extract_first_url_slice(sample) {
            if platform_of_host(u).is_some() && host_is("www.douyin.com", "douyin.com") {
                hits += 1;
            }
        }
    }
    let domain_ms = s1.elapsed().as_secs_f64() * 1000.0;

    // 2. 自然排序 20,000 文件名
    let mut items: Vec<String> = (0..20_000)
        .map(|i| format!("ep_{}_page_{}.jpg", (i * 7919) % 500, i % 99))
        .collect();
    let s2 = Instant::now();
    items.sort_by(|a, b| natural_cmp(a, b));
    let sort_ms = s2.elapsed().as_secs_f64() * 1000.0;

    // 3. 50,000 次 O(1) 哈希索引判重 + Cookie/FPS 零分配热路径
    let mut existing = std::collections::HashSet::new();
    for i in 0..2000 {
        existing.insert(format!("douyin_{i}_video"));
    }
    let idx = DownloadedIndex::from_stems(&existing);
    let s3 = Instant::now();
    let mut dedup_hits = 0usize;
    for _ in 0..50_000 {
        if idx.contains_uid("douyin_1999") {
            dedup_hits += 1;
        }
        let _ = std::hint::black_box(fps_in_label("1920×1080 · 2854kbps · 60fps"));
        let _ = std::hint::black_box(clean_cookie_cow("sessionid=abc; nick=user"));
    }
    let model_ms = s3.elapsed().as_secs_f64() * 1000.0;

    let report = serde_json::json!({
        "cold_init_ms": (init_ms * 1000.0).round() / 1000.0,
        "domain_extract_100k_ms": (domain_ms * 1000.0).round() / 1000.0,
        "natural_sort_20k_ms": (sort_ms * 1000.0).round() / 1000.0,
        "model_ops_50k_ms": (model_ms * 1000.0).round() / 1000.0,
        "checksum": hits + dedup_hits + items.len(),
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("help");

    if cmd == "bench" {
        run_bench();
        return;
    }

    let rt_paths = discover_runtime_paths();
    let cfg_store = ConfigStore::load_with_seed(
        &rt_paths.config_path,
        rt_paths.seed_config_path.as_deref(),
    );
    let snap = cfg_store.snapshot();
    let proxy = ProxyManager::new(ProxyMode::parse(&snap.proxy_mode), &snap.proxy_value);
    let pool = HttpPool::new(proxy);
    let ctx = build_ctx(&cfg_store, &rt_paths);

    match cmd {
        "parse" => {
            let input = args[2..].join(" ");
            match parse_share(&pool, &input, &ctx).await {
                Ok(info) => println!("{}", serde_json::to_string_pretty(&info).unwrap()),
                Err(e) => {
                    eprintln!("解析失败: {e}");
                    std::process::exit(1);
                }
            }
        }
        "core" => {
            let sub = args.get(2).map(String::as_str).unwrap_or("status");
            let hint = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let res = match sub {
                "status" => vdl_parsers::sidecar::core_update_status(&hint).await,
                "check" => vdl_parsers::sidecar::core_update_check(&hint).await,
                "install" => vdl_parsers::sidecar::core_update_install(&hint).await,
                "rollback" => vdl_parsers::sidecar::core_update_rollback(&hint).await,
                _ => Err("用法: vdl-cli core [status|check|install|rollback]".to_string()),
            };
            match res {
                Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()),
                Err(e) => {
                    eprintln!("失败: {e}");
                    std::process::exit(1);
                }
            }
        }
        "download" => {
            let Some(input) = args.get(2) else {
                eprintln!("用法: vdl-cli download <url> [output_file]");
                std::process::exit(2);
            };
            let info = match parse_share(&pool, input, &ctx).await {
                Ok(i) => i,
                Err(e) => {
                    eprintln!("解析失败: {e}");
                    std::process::exit(1);
                }
            };
            let out_path = args
                .get(3)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(&snap.download_path).join(format!("{}.mp4", info.unique_id())));
            let mut options = info.quality_options.clone();
            if !info.play_url.is_empty() {
                if let Some(index) = options.iter().position(|(_, url)| url == &info.play_url) {
                    let primary = options.remove(index);
                    options.insert(0, primary);
                } else {
                    options.insert(0, (info.quality.clone(), info.play_url.clone()));
                }
            }
            let cookie = vdl_core::domain::platform_of(&info.play_url, &info.source)
                .or_else(|| vdl_parsers::detect_platform(input).ok())
                .map(|platform| ctx.cookie_for(platform).to_string())
                .unwrap_or_default();
            let request = EnqueueRequest {
                name: info.title.clone(),
                quality: info.quality.clone(),
                save_path: out_path.clone(),
                cookie,
                cover_url: info.cover_url.clone(),
                convert_to_gif: false,
                gif_path: None,
                plans: build_download_candidates(&options, &info),
            };
            let downloader = DownloadManager::new(
                pool, rt_paths.app_base_dir, 1, snap.segment_download, snap.segment_connections,
            );
            let result = downloader.download_direct(request, Arc::new(AtomicBool::new(false)), |got, total, bps| {
                eprint!("\r已下载 {got}/{total} bytes ({:.2} MB/s)   ", bps / (1024.0 * 1024.0));
            }).await;
            eprintln!();
            match result {
                Ok(n) => println!("完成: {} ({n} bytes)", out_path.display()),
                Err(e) => {
                    eprintln!("下载失败: {e}");
                    std::process::exit(1);
                }
            }
        }
        _ => {
            println!("vdl-cli v{}", env!("CARGO_PKG_VERSION"));
            println!("用法:");
            println!("  vdl-cli parse <url_or_text>");
            println!("  vdl-cli download <url_or_text> [out_path]");
            println!("  vdl-cli core [status|check|install|rollback]");
            println!("  vdl-cli bench");
        }
    }
}
