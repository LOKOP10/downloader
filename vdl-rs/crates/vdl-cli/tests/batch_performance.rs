//! 离线批量操作，计时不含夹具生成、联网或文件扫描。
//! cargo test --release --locked -p vdl-cli --test batch_performance -- --ignored --nocapture --test-threads=1
use std::hint::black_box;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use vdl_core::downloader::DownloadManager;
use vdl_core::http_pool::HttpPool;
use vdl_core::library::{merge_manga_books, MangaBook, MangaLibraryDoc};
use vdl_core::proxy::{ProxyManager, ProxyMode};
use vdl_parsers::douyin::parse_douyin_ids;
use vdl_parsers::x::extract_tweet_id;

fn report(label: &str, n: usize, mut samples: Vec<Duration>) {
    samples.sort_unstable();
    println!(
        "{label} n={n} median={:?} samples={samples:?}",
        samples[samples.len() / 2]
    );
}

fn links(n: usize) {
    let inputs: Vec<_> = (0..n)
        .map(|i| {
            let id = (7_400_000_000_000_000_000u64 + i as u64).to_string();
            let (url, kind) = match i % 5 {
                0 => (format!("https://www.douyin.com/video/{id}"), "video"),
                1 => (
                    format!("https://www.douyin.com/note/{id}?from=share"),
                    "note",
                ),
                2 => (
                    format!("https://www.iesdouyin.com/share/video/{id}/"),
                    "video",
                ),
                3 => (
                    format!("https://www.douyin.com/user/test?modal_id={id}"),
                    "video",
                ),
                _ => (format!("https://www.douyin.com/share/note/{id}"), "note"),
            };
            (
                url,
                kind,
                format!("https://x.com/example/status/{id}?s=20"),
                id,
            )
        })
        .collect();
    let mut dy = Vec::new();
    let mut x = Vec::new();
    for _ in 0..5 {
        let start = Instant::now();
        let ids: Vec<_> = inputs
            .iter()
            .map(|v| parse_douyin_ids(black_box(&v.0)))
            .collect();
        dy.push(start.elapsed());
        let start = Instant::now();
        let tweets: Vec<_> = inputs
            .iter()
            .map(|v| extract_tweet_id(black_box(&v.2)))
            .collect();
        x.push(start.elapsed());
        for (i, (_, kind, _, id)) in inputs.iter().enumerate() {
            assert_eq!(ids[i].as_ref(), Some(&(*kind, id.clone())));
            assert_eq!(tweets[i].as_ref(), Some(id));
        }
    }
    report("douyin", n, dy);
    report("x", n, x);
}

fn books(n: usize) {
    let folder = |i| format!("D:/Library/卷_{i:06}");
    let original = MangaLibraryDoc {
        books: (0..n)
            .map(|i| MangaBook {
                folder: folder(i),
                title: format!("作品 {i}"),
                page_index: 7,
                page_count: 80,
                favorite: true,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let batch: Vec<_> = (n / 2..n + n / 2)
        .map(|i| (PathBuf::from(folder(i)), 90 + i % 50))
        .collect();
    let mut times = Vec::new();
    for _ in 0..5 {
        let mut doc = original.clone();
        let start = Instant::now();
        let added = merge_manga_books(&mut doc, &batch, None);
        times.push(start.elapsed());
        assert_eq!(added, n / 2);
        assert_eq!(doc.books.len(), n + added);
        for (pos, book) in doc.books.iter().enumerate() {
            let i = if pos < added {
                n + added - pos - 1
            } else {
                pos - added
            };
            assert_eq!(book.folder, folder(i));
            assert_eq!(book.page_count, if i < n / 2 { 80 } else { 90 + i % 50 });
            assert_eq!(book.favorite, i < n);
            assert_eq!(book.page_index, if i < n { 7 } else { 0 });
        }
    }
    report("books", n, times);
}

async fn queue(n: usize) {
    let mut enqueue = Vec::new();
    let mut progress = Vec::new();
    let mut clear = Vec::new();
    for _ in 0..5 {
        let pool = HttpPool::new(ProxyManager::new(ProxyMode::Off, ""));
        let dm = DownloadManager::new(pool, 8, false, 1);
        let mut running = Vec::new();
        // 单线程运行时在首次 await 前不会执行下载任务。
        let start = Instant::now();
        for i in 0..n {
            let task =
                dm.enqueue_external("样本", "1080p", "", |_, _| async { Ok(String::new()) });
            if i < 8 {
                running.push(task.task_id);
            }
        }
        enqueue.push(start.elapsed());
        let start = Instant::now();
        for i in 0..1024 {
            dm.update_external_progress(&running[i % 8], i as u64, 1024);
        }
        progress.push(start.elapsed());
        let tasks = dm.all_tasks();
        assert_eq!(tasks.len(), n);
        for i in 0..8 {
            assert_eq!(tasks[n - i - 1].task_id, running[i]);
            assert_eq!(tasks[n - i - 1].downloaded, 1016 + i as u64);
        }
        dm.cancel_all();
        let start = Instant::now();
        dm.clear_finished();
        let remaining = dm.all_tasks();
        clear.push(start.elapsed());
        assert!(remaining.is_empty());
        dm.wait_idle().await;
    }
    report("enqueue", n, enqueue);
    report("progress_1024", n, progress);
    report("clear", n, clear);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "仅手动运行 Release 性能对照"]
async fn batch_operations() {
    links(100);
    books(100);
    queue(100).await;
    links(1_000);
    books(6_000);
    queue(10_000).await;
}
