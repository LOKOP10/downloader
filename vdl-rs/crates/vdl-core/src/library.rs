//! 本地视频库与漫画书架（100% 兼容 `video_library.json` 与 `manga_library.json`）。
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::cmp::Ordering;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "m4v", "avi", "flv", "ts", "mpg", "mpeg", "wmv", "3gp",
];

pub const COVER_DIR: &str = "video_covers";

pub fn cover_cache_file(app_base_dir: &Path, video_path: &str) -> PathBuf {
    let mut h: u64 = 14695981039346656037;
    for b in video_path.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    app_base_dir.join(COVER_DIR).join(format!("{h:x}.jpg"))
}

/// 查找下载时与视频同目录的 `<同名>_cover.{jpg,jpeg,png}` 封面图。
pub fn find_downloaded_cover(video_path: &Path) -> Option<PathBuf> {
    let parent = video_path.parent()?;
    let stem = video_path.file_stem()?.to_str()?;
    for ext in ["jpg", "jpeg", "png"] {
        let cand = parent.join(format!("{stem}_cover.{ext}"));
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// 收集某入库视频在磁盘上的全部关联封面（同名 `_cover.*`、`entry.cover` 及 `video_covers/` 截帧缓存），去重并排除主文件自身。
pub fn collect_video_extras(app_base_dir: &Path, video_path: &Path, entry_cover: &str) -> Vec<PathBuf> {
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(c) = find_downloaded_cover(video_path) {
        cands.push(c);
    }
    if !entry_cover.trim().is_empty() {
        let p = PathBuf::from(entry_cover);
        cands.push(if p.is_absolute() { p } else { app_base_dir.join(p) });
    }
    cands.push(cover_cache_file(app_base_dir, &video_path.to_string_lossy()));

    let main_key = video_path.to_string_lossy().to_ascii_lowercase();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for c in cands {
        let key = c.to_string_lossy().to_ascii_lowercase();
        if key != main_key && seen.insert(key) && c.is_file() {
            out.push(c);
        }
    }
    out
}

/// 手动添加与体检会先复用已下载或已缓存的封面，再按需抽帧。
pub fn get_or_create_video_cover(
    app_base_dir: &Path,
    video_path: &Path,
) -> Option<PathBuf> {
    if let Some(cover) = existing_video_cover(app_base_dir, video_path, "") {
        return Some(cover);
    }
    let cache = cover_cache_file(app_base_dir, &video_path.to_string_lossy());
    render_video_cover(video_path, &cache)?.publish(&cache).ok()?;
    Some(cache)
}

/// 为已入库视频补齐缓存。抽帧在锁外进行，发布前重新校验记录与原文件。
pub fn ensure_library_video_cover(
    lib_path: &Path,
    app_base_dir: &Path,
    path: &str,
) -> Result<Option<PathBuf>, String> {
    let doc: VideoLibraryDoc = load_library_json(lib_path)?;
    let entry = stored_video(&doc, path)?;
    let video = Path::new(&entry.path);
    if !video.is_file() {
        return Ok(None);
    }
    if let Some(cover) = existing_video_cover(app_base_dir, video, &entry.cover) {
        return Ok(Some(cover));
    }
    let cache = cover_cache_file(app_base_dir, &entry.path);
    let Some(pending) = render_video_cover(video, &cache) else {
        return Ok(None);
    };

    update_videos(lib_path, |doc| {
        let current = stored_video(doc, path)?;
        if !video.is_file() {
            return Ok((None, false));
        }
        if let Some(cover) = existing_video_cover(app_base_dir, video, &current.cover) {
            return Ok((Some(cover), false));
        }
        pending.publish(&cache).map_err(|e| format!("保存视频封面失败：{e}"))?;
        Ok((Some(cache), false))
    })
}

fn stored_video<'a>(doc: &'a VideoLibraryDoc, path: &str) -> Result<&'a VideoEntry, String> {
    doc.videos
        .iter()
        .find(|entry| entry.path == path)
        .ok_or_else(|| "视频未入库".into())
}

fn existing_video_cover(app_base_dir: &Path, video: &Path, saved: &str) -> Option<PathBuf> {
    collect_video_extras(app_base_dir, video, saved).into_iter().next()
}

fn render_video_cover(video: &Path, cache: &Path) -> Option<PendingFile> {
    let (pending, file) = PendingFile::create(cache, ".jpg").ok()?;
    drop(file);
    crate::media_tools::extract_cover_frame(video, &pending.path).ok()?;
    (fs::metadata(&pending.path).ok()?.len() > 0).then_some(pending)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RemoveVideoOutcome {
    pub deleted_disk: bool,
    pub removed_extras: usize,
    pub cover_warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RemoveMangaOutcome {
    pub deleted_disk: bool,
    pub removed_record: bool,
}

/// 安全删除漫画/本子或图集目录（拦截盘符根目录及下载总目录自身误删）。
pub fn safe_remove_manga_dir(dir: &Path, download_root: Option<&Path>) -> Result<bool, String> {
    if !dir.exists() {
        return Ok(false);
    }
    let key = norm_path_key(dir);
    if key.is_empty() || dir.parent().is_none() || (key.len() <= 2 && key.ends_with(':')) {
        return Err("拒绝删除根目录或非法路径".into());
    }
    if let Some(root) = download_root {
        if !root.as_os_str().is_empty() && key == norm_path_key(root) {
            return Err("拒绝删除下载根目录本身".into());
        }
    }
    if dir.is_dir() {
        fs::remove_dir_all(dir)
            .map_err(|e| format!("删除漫画目录失败（可能正被占用）: {e}"))?;
        return Ok(true);
    }
    if dir.is_file() {
        fs::remove_file(dir).map_err(|e| format!("删除源文件失败: {e}"))?;
        return Ok(true);
    }
    Ok(false)
}

/// 从漫画书架移除指定本子；当 `delete_disk = true` 时同时安全删除其本地目录及全部图片页。
pub fn remove_manga_entry(
    lib_path: &Path,
    download_root: Option<&Path>,
    folder: &str,
    delete_disk: bool,
) -> Result<RemoveMangaOutcome, String> {
    update_manga(lib_path, |doc| {
        let mut outcome = RemoveMangaOutcome::default();
        let target_key = norm_path_key(Path::new(folder));
        if delete_disk && !folder.trim().is_empty() {
            let recorded = doc
                .books
                .iter()
                .any(|book| norm_path_key(Path::new(&book.folder)) == target_key);
            if !recorded {
                return Err("拒绝删除未登记的漫画目录".into());
            }
            outcome.deleted_disk = safe_remove_manga_dir(Path::new(folder), download_root)?;
        }

        let before = doc.books.len();
        doc.books.retain(|b| {
            if target_key.is_empty() {
                b.folder != folder
            } else {
                norm_path_key(Path::new(&b.folder)) != target_key
            }
        });
        if doc.books.len() != before {
            outcome.removed_record = true;
        }
        let changed = outcome.removed_record;
        Ok((outcome, changed))
    })
}

/// 从本地视频库移除视频：当 `delete_disk = true` 时先删除主视频文件（失败则保留记录并返回错误），
/// 主文件删除成功后一并清理同目录 `_cover` 与截帧缓存图并更新 `video_library.json`。
pub fn remove_video_entry(
    lib_path: &Path,
    app_base_dir: &Path,
    path: &str,
    delete_disk: bool,
) -> Result<RemoveVideoOutcome, String> {
    update_videos(lib_path, |doc| {
        let path_key = norm_path_key(Path::new(path));
        let recorded = doc
            .videos
            .iter()
            .any(|video| norm_path_key(Path::new(&video.path)) == path_key);
        if delete_disk && !recorded {
            return Err("拒绝删除未登记的本地视频".into());
        }
        let entry_cover = doc
            .videos
            .iter()
            .find(|v| v.path == path)
            .map(|v| v.cover.clone())
            .unwrap_or_default();

        let mut outcome = RemoveVideoOutcome::default();
        if delete_disk && !path.trim().is_empty() {
            let vp = Path::new(path);
            let extras = collect_video_extras(app_base_dir, vp, &entry_cover);
            if vp.is_file() {
                fs::remove_file(vp)
                    .map_err(|e| format!("删除源文件失败（文件可能正被占用）: {e}"))?;
                outcome.deleted_disk = true;
            }
            for ex in extras {
                match fs::remove_file(&ex) {
                    Ok(()) => outcome.removed_extras += 1,
                    Err(e) => outcome
                        .cover_warnings
                        .push(format!("{}: {e}", ex.file_name().and_then(|n| n.to_str()).unwrap_or("cover"))),
                }
            }
        }

        doc.videos.retain(|v| v.path != path);
        Ok((outcome, true))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NatPart {
    Num(u64, usize),
    Text(String),
}

/// 自然排序键（`ep2` < `ep10`）。
pub fn natural_key(value: &str) -> Vec<NatPart> {
    let mut parts = Vec::new();
    let mut idx = 0;
    let bytes = value.as_bytes();
    while idx < bytes.len() {
        if bytes[idx].is_ascii_digit() {
            let start = idx;
            while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                idx += 1;
            }
            let slice = &value[start..idx];
            let num = slice.parse::<u64>().unwrap_or(u64::MAX);
            parts.push(NatPart::Num(num, slice.len()));
        } else {
            let start = idx;
            while idx < bytes.len() && !bytes[idx].is_ascii_digit() {
                // 前进到下一个 UTF-8 字符边界
                let ch_len = value[idx..]
                    .chars()
                    .next()
                    .map(char::len_utf8)
                    .unwrap_or(1);
                idx += ch_len;
            }
            parts.push(NatPart::Text(value[start..idx].to_lowercase()));
        }
    }
    parts
}

/// 零堆分配自然排序比较器（`ep2` < `ep10`）。
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let (mut ia, mut ib) = (0usize, 0usize);
    while ia < ab.len() && ib < bb.len() {
        let a_dig = ab[ia].is_ascii_digit();
        let b_dig = bb[ib].is_ascii_digit();
        match (a_dig, b_dig) {
            (true, true) => {
                let sa = ia;
                while ia < ab.len() && ab[ia].is_ascii_digit() {
                    ia += 1;
                }
                let sb = ib;
                while ib < bb.len() && bb[ib].is_ascii_digit() {
                    ib += 1;
                }
                let slice_a = &ab[sa..ia];
                let slice_b = &bb[sb..ib];
                let ta = strip_leading_zeros(slice_a);
                let tb = strip_leading_zeros(slice_b);
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != Ordering::Equal {
                    return ord;
                }
                let len_ord = slice_a.len().cmp(&slice_b.len());
                if len_ord != Ordering::Equal {
                    return len_ord;
                }
            }
            (false, true) => return Ordering::Less,
            (true, false) => return Ordering::Greater,
            (false, false) => {
                let ca = a[ia..].chars().next().unwrap();
                let cb = b[ib..].chars().next().unwrap();
                ia += ca.len_utf8();
                ib += cb.len_utf8();
                let la = ca.to_ascii_lowercase();
                let lb = cb.to_ascii_lowercase();
                let ord = la.cmp(&lb);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
    ab.len().cmp(&bb.len())
}

#[inline]
fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < bytes.len() && bytes[i] == b'0' {
        i += 1;
    }
    &bytes[i..]
}

pub fn is_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

pub fn is_video_file_entry(path: &Path, name: &str) -> bool {
    if !is_video_path(path) || name == "封面" {
        return false;
    }
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    !stem.ends_with("_cover")
}

pub fn scan_videos(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !folder.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("文件夹不存在：{}", folder.display()),
        ));
    }
    let mut videos = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && is_video_path(&entry.path()) {
            videos.push(entry.path());
        }
    }
    videos.sort_by(|a, b| {
        let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        natural_cmp(na, nb)
    });
    Ok(videos)
}

pub fn is_page_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "webp"))
}

/// 递归收集漫画页（跳过 symlink / junction，按相对路径自然排序）。
pub fn scan_pages(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut pages = Vec::new();
    walk_pages(folder, |page| pages.push(page))?;
    pages.sort_by(|a, b| compare_pages(folder, a, b));
    Ok(pages)
}

/// 只取与自然排序后的第一张相同的页面，避免分配整册页表。
pub fn first_manga_page(folder: &Path) -> io::Result<Option<PathBuf>> {
    let mut first: Option<PathBuf> = None;
    walk_pages(folder, |page| {
        if first.as_ref().is_none_or(|best| compare_pages(folder, &page, best).is_lt()) {
            first = Some(page);
        }
    })?;
    Ok(first)
}

fn compare_pages(folder: &Path, a: &Path, b: &Path) -> Ordering {
    let a = a.strip_prefix(folder).unwrap_or(a).to_string_lossy();
    let b = b.strip_prefix(folder).unwrap_or(b).to_string_lossy();
    natural_cmp(&a, &b)
}

fn walk_pages(folder: &Path, mut visit: impl FnMut(PathBuf)) -> io::Result<()> {
    if !folder.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("漫画文件夹不存在：{}", folder.display()),
        ));
    }
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() && is_page_path(&path) {
                visit(path);
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct VideoEntry {
    pub path: String,
    pub title: String,
    pub folder: String,
    pub duration_ms: u64,
    pub position_ms: u64,
    pub cover: String,
    pub last_played: String,
    pub favorite: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct VideoLibraryDoc {
    pub revision: u64,
    pub folders: Vec<String>,
    pub videos: Vec<VideoEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct MangaBook {
    pub folder: String,
    pub title: String,
    pub page_index: usize,
    pub page_count: usize,
    pub last_page: String,
    pub last_read: String,
    pub favorite: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MangaPreferences {
    pub fit: String,
    pub rtl: bool,
    pub paper: bool,
}

impl Default for MangaPreferences {
    fn default() -> Self {
        Self {
            fit: "page".into(),
            rtl: false,
            paper: false,
        }
    }
}

impl MangaPreferences {
    pub fn sanitize(&mut self) {
        if !matches!(self.fit.as_str(), "page" | "width" | "actual") {
            self.fit = "page".into();
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct MangaLibraryDoc {
    pub revision: u64,
    pub books: Vec<MangaBook>,
    pub preferences: MangaPreferences,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct VideoCheckReport {
    pub added: usize,
    pub removed: usize,
    pub offline: usize,
    pub updated_covers: usize,
    pub total: usize,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct MangaCheckReport {
    pub refreshed: usize,
    pub unavailable: usize,
    pub total: usize,
}

pub fn norm_path_key(path: &Path) -> String {
    let mut key = path.to_string_lossy().replace('/', "\\");
    key.truncate(key.trim_end_matches('\\').len());
    key.make_ascii_lowercase();
    key
}

fn root_drive_accessible(path: &Path) -> bool {
    let s = path.to_string_lossy();
    if let Some(first) = s.chars().next() {
        if s.chars().nth(1) == Some(':') {
            let root = format!("{}:\\", first);
            return Path::new(&root).is_dir();
        }
    }
    path.parent().is_some_and(|p| p.exists())
}

/// 扫描漫画书或漫画根目录下的各子文件夹为多本书。
pub fn discover_books(folder: &Path, library_root: bool) -> std::io::Result<Vec<(PathBuf, Vec<PathBuf>)>> {
    discover_with(folder, library_root, |dir| {
        let pages = scan_pages(dir)?;
        Ok((!pages.is_empty()).then_some(pages))
    })
}

/// 入库只需要页数，无需保留每一页的路径或排序。
pub fn count_manga_pages(folder: &Path) -> io::Result<usize> {
    let mut count = 0;
    walk_pages(folder, |_| count += 1)?;
    Ok(count)
}

pub fn discover_book_counts(folder: &Path, library_root: bool) -> io::Result<Vec<(PathBuf, usize)>> {
    discover_with(folder, library_root, |dir| {
        let count = count_manga_pages(dir)?;
        Ok((count > 0).then_some(count))
    })
}

fn discover_with<T>(
    folder: &Path,
    library_root: bool,
    scan: impl Fn(&Path) -> io::Result<Option<T>>,
) -> io::Result<Vec<(PathBuf, T)>> {
    if !library_root {
        return Ok(scan(folder)?.map(|pages| (folder.to_owned(), pages)).into_iter().collect());
    }
    if !folder.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("目录不存在：{}", folder.display()),
        ));
    }
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type().is_ok_and(|kind| !kind.is_symlink() && kind.is_dir()) {
            children.push(entry.path());
        }
    }
    children.sort_by(|a, b| {
        let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        natural_cmp(na, nb)
    });
    let mut out = Vec::new();
    for child in children {
        if let Ok(Some(pages)) = scan(&child) {
            out.push((child, pages));
        }
    }
    Ok(out)
}

/// 同步本地视频库，新增视频、清理已删除记录、保留离线外接盘记录并补齐封面。
pub fn check_videos_health(
    lib_path: &Path,
    app_base_dir: &Path,
    scan_folder: Option<&Path>,
) -> Result<VideoCheckReport, String> {
    update_videos(lib_path, |doc| {
        let mut report = VideoCheckReport::default();
        let mut kept = Vec::with_capacity(doc.videos.len());
        let mut seen = std::collections::HashSet::new();
        for mut v in std::mem::take(&mut doc.videos) {
            let vp = Path::new(&v.path);
            if !seen.insert(norm_path_key(vp)) {
                continue;
            }
            if vp.is_file() {
                let saved = !v.cover.trim().is_empty() && app_base_dir.join(&v.cover).is_file();
                if !saved {
                    if let Some(cover) = get_or_create_video_cover(app_base_dir, vp) {
                        v.cover = cover.to_string_lossy().into_owned();
                        report.updated_covers += 1;
                    }
                }
                kept.push(v);
            } else if !root_drive_accessible(vp) {
                report.offline += 1;
                kept.push(v);
            } else {
                report.removed += 1;
            }
        }

        if let Some(folder) = scan_folder.filter(|p| p.is_dir()) {
            if let Ok(found) = scan_videos(folder) {
                for p in found {
                    if !is_video_file_entry(&p, "") || !seen.insert(norm_path_key(&p)) {
                        continue;
                    }
                    let title = p.file_stem().and_then(|s| s.to_str()).unwrap_or("视频");
                    let cover = get_or_create_video_cover(app_base_dir, &p)
                        .map(|path| path.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if !cover.is_empty() {
                        report.updated_covers += 1;
                    }
                    kept.push(VideoEntry {
                        path: p.to_string_lossy().into_owned(),
                        title: title.into(),
                        folder: folder.to_string_lossy().into_owned(),
                        cover,
                        ..Default::default()
                    });
                    report.added += 1;
                }
            }
        }

        report.total = kept.len();
        doc.videos = kept;
        Ok((report, true))
    })
}

/// 刷新书架中每本书的页数并恢复有效页位置（离线目录保留原记录不丢失）。
pub fn check_manga_books(lib_path: &Path) -> Result<MangaCheckReport, String> {
    update_manga(lib_path, |doc| {
        doc.preferences.sanitize();
        let mut report = MangaCheckReport::default();
        for book in &mut doc.books {
            let dir = PathBuf::from(&book.folder);
            match scan_pages(&dir) {
                Ok(pages) if !pages.is_empty() => {
                    book.page_count = pages.len();
                    if !book.last_page.trim().is_empty() {
                        let target = norm_path_key(&dir.join(&book.last_page));
                        if let Some(pos) = pages.iter().position(|p| norm_path_key(p) == target) {
                            book.page_index = pos;
                        }
                    }
                    book.page_index = book.page_index.min(pages.len().saturating_sub(1));
                    report.refreshed += 1;
                }
                _ => {
                    report.unavailable += 1;
                }
            }
        }
        report.total = doc.books.len();
        Ok((report, true))
    })
}

/// 从独立「页间阅读器」的 `library.json` 导入书籍，保留现有记录。
pub fn import_yiejian_json(lib_path: &Path, yiejian_path: &Path) -> Result<(usize, MangaLibraryDoc), String> {
    let raw = fs::read_to_string(yiejian_path).map_err(|e| format!("读取文件失败: {e}"))?;
    let trimmed = raw.trim_start_matches('\u{feff}');
    let v: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| format!("JSON 解析失败: {e}"))?;
    let entries = v
        .get("Books")
        .and_then(|b| b.as_array())
        .ok_or_else(|| "这不是页间阅读器的书架文件（缺少 Books 列表）".to_string())?;

    update_library(lib_path, |doc: &mut MangaLibraryDoc| &mut doc.revision, |doc| {
        let mut seen: std::collections::HashSet<String> = doc
            .books
            .iter()
            .map(|b| norm_path_key(Path::new(&b.folder)))
            .collect();
        let mut added = 0usize;
        for entry in entries {
            let Some(folder_raw) = entry.get("Folder").and_then(|s| s.as_str()) else {
                return Err("页间漫画记录格式无效".into());
            };
            if folder_raw.trim().is_empty() {
                return Err("页间漫画路径为空".into());
            }
            let folder = PathBuf::from(folder_raw.trim());
            let key = norm_path_key(&folder);
            if !seen.insert(key) {
                continue;
            }
            let title = entry
                .get("Title")
                .and_then(|s| s.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    folder
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("漫画")
                        .to_string()
                });
            let mut last_page = entry
                .get("LastPage")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            if !last_page.is_empty() && Path::new(&last_page).is_absolute() {
                if let Ok(rel) = Path::new(&last_page).strip_prefix(&folder) {
                    last_page = rel.to_string_lossy().into_owned();
                }
            }
            let page_index = entry.get("PageIndex").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            let page_count = entry.get("PageCount").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            let last_read = entry
                .get("LastRead")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            let favorite = entry
                .get("Favorite")
                .and_then(|b| b.as_bool())
                .unwrap_or(false);
            doc.books.push(MangaBook {
                folder: folder.to_string_lossy().into_owned(),
                title,
                page_index,
                page_count,
                last_page,
                last_read,
                favorite,
            });
            added += 1;
        }
        Ok((added, true))
    })
}

pub fn load_json_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    let Ok(raw) = fs::read_to_string(path) else {
        return T::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// 只在清单不存在时返回默认值，读取或解析失败直接反馈。
pub fn load_library_json<T: DeserializeOwned + Default>(path: &Path) -> Result<T, String> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
        Err(e) => return Err(format!("读取清单失败 [{}]：{e}", path.display())),
    };
    let json = raw.trim_start_matches('\u{feff}');
    if !json.trim_start().starts_with('{') {
        return Err(format!("清单格式无效 [{}]：根节点必须是 JSON 对象", path.display()));
    }
    serde_json::from_str(json).map_err(|e| format!("解析清单失败 [{}]：{e}", path.display()))
}

/// 以最新清单执行视频库读改写。闭包返回 `(结果, 是否提交)`，提交时统一递增修订号。
pub fn update_videos<R>(
    path: &Path,
    edit: impl FnOnce(&mut VideoLibraryDoc) -> Result<(R, bool), String>,
) -> Result<R, String> {
    update_library(path, |doc| &mut doc.revision, edit).map(|(result, _)| result)
}

/// 以最新清单执行书架读改写。闭包返回 `(结果, 是否提交)`，提交时统一递增修订号。
pub fn update_manga<R>(
    path: &Path,
    edit: impl FnOnce(&mut MangaLibraryDoc) -> Result<(R, bool), String>,
) -> Result<R, String> {
    update_library(path, |doc| &mut doc.revision, edit).map(|(result, _)| result)
}

/// 向漫画书架按路径去重插入或更新单本漫画；返回是否新插入记录。
pub fn upsert_manga_book(
    doc: &mut MangaLibraryDoc,
    book_dir: &Path,
    page_count: usize,
    title_hint: Option<&str>,
    fallback_title: &str,
    update_existing: bool,
) -> bool {
    let key = norm_path_key(book_dir);
    let hint = title_hint.map(str::trim).filter(|s| !s.is_empty());
    if let Some(book) = doc
        .books
        .iter_mut()
        .find(|b| norm_path_key(Path::new(&b.folder)) == key)
    {
        if update_existing {
            refresh_manga_book(book, page_count, hint);
        }
        return false;
    }
    doc.books.insert(0, new_manga_book(book_dir, page_count, hint, fallback_title));
    true
}

fn refresh_manga_book(book: &mut MangaBook, page_count: usize, hint: Option<&str>) {
    book.page_count = page_count;
    if let Some(title) = hint.filter(|_| book.title.trim().is_empty()) {
        book.title = title.to_owned();
    }
}

fn new_manga_book(dir: &Path, page_count: usize, hint: Option<&str>, fallback: &str) -> MangaBook {
    let title = hint.or_else(|| dir.file_name()?.to_str()).unwrap_or(fallback);
    MangaBook {
        folder: dir.to_string_lossy().into_owned(),
        title: title.to_owned(),
        page_count,
        ..Default::default()
    }
}

/// 按发现顺序合并目录，效果与依次调用 upsert_manga_book 更新并头插相同。
pub fn merge_manga_books(
    doc: &mut MangaLibraryDoc,
    books: &[(PathBuf, usize)],
    title_hint: Option<&str>,
) -> usize {
    use std::collections::{hash_map::Entry, HashMap};

    match books {
        [] => return 0,
        [(dir, count)] => {
            return usize::from(upsert_manga_book(doc, dir, *count, title_hint, "漫画", true));
        }
        _ => {}
    }
    let hint = title_hint.map(str::trim).filter(|s| !s.is_empty());
    let original = doc.books.len();
    let mut positions = HashMap::with_capacity(original + books.len());
    for (index, book) in doc.books.iter().enumerate() {
        // 兼容已有重复记录的旧书架，只更新最先匹配的一本。
        positions.entry(norm_path_key(Path::new(&book.folder))).or_insert(index);
    }
    for (dir, count) in books {
        match positions.entry(norm_path_key(dir)) {
            Entry::Occupied(entry) => refresh_manga_book(&mut doc.books[*entry.get()], *count, hint),
            Entry::Vacant(entry) => {
                entry.insert(doc.books.len());
                doc.books.push(new_manga_book(dir, *count, hint, "漫画"));
            }
        }
    }
    let added = doc.books.len() - original;
    doc.books[original..].reverse();
    doc.books.rotate_right(added);
    added
}

fn update_library<T, R>(
    path: &Path,
    revision: impl Fn(&mut T) -> &mut u64,
    edit: impl FnOnce(&mut T) -> Result<(R, bool), String>,
) -> Result<(R, T), String>
where
    T: DeserializeOwned + Default + Serialize,
{
    let _lock = lock_library(path).map_err(|e| format!("锁定清单失败 [{}]：{e}", path.display()))?;
    let mut doc = load_library_json(path)?;
    let next_revision = revision(&mut doc)
        .checked_add(1)
        .ok_or_else(|| format!("清单修订号超出范围 [{}]", path.display()))?;
    let (result, changed) = edit(&mut doc)?;
    if changed {
        *revision(&mut doc) = next_revision;
        save_json_atomic(path, &doc).map_err(|e| format!("保存清单失败 [{}]：{e}", path.display()))?;
    }
    Ok((result, doc))
}

fn create_parent_dir(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn lock_library(path: &Path) -> io::Result<File> {
    create_parent_dir(path)?;
    // 锁文件留在原位，原子替换清单时所有写入仍锁定同一个文件。
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    open_exclusive(&lock_path, &mut options)
}

#[cfg(windows)]
fn open_exclusive(path: &std::ffi::OsStr, options: &mut OpenOptions) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;

    options.share_mode(0);
    loop {
        match options.open(path) {
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

#[cfg(unix)]
fn open_exclusive(path: &std::ffi::OsStr, options: &mut OpenOptions) -> io::Result<File> {
    use std::os::fd::AsRawFd;

    unsafe extern "C" {
        fn flock(fd: std::os::raw::c_int, operation: std::os::raw::c_int) -> std::os::raw::c_int;
    }
    const LOCK_EX: std::os::raw::c_int = 2;
    let file = options.open(path)?;
    loop {
        // file 持有有效描述符，关闭时系统释放锁。
        if unsafe { flock(file.as_raw_fd(), LOCK_EX) } == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

struct PendingFile {
    path: PathBuf,
}

impl PendingFile {
    fn create(target: &Path, suffix: &str) -> io::Result<(Self, File)> {
        static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

        create_parent_dir(target)?;
        let target_name = target.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "目标缺少文件名")
        })?;
        let pid = std::process::id();
        loop {
            let id = NEXT_TEMP_FILE.fetch_add(1, AtomicOrdering::Relaxed);
            let mut name = target_name.to_os_string();
            name.push(format!(".{pid}.{id}.tmp{suffix}"));
            let path = target.with_file_name(name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((Self { path }, file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn publish(mut self, target: &Path) -> io::Result<()> {
        fs::rename(&self.path, target)?;
        self.path.clear();
        Ok(())
    }
}

impl Drop for PendingFile {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub fn save_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let (pending, mut file) = PendingFile::create(path, "")?;
    let written = file.write_all(&json).and_then(|()| file.sync_all());
    drop(file);
    written?;
    pending.publish(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let id = NEXT.fetch_add(1, AtomicOrdering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "_tmp_vdl_library_{}_{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("无法创建测试目录：{e}"),
                }
            }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn video_library_serializes_writes_from_two_processes() {
        use std::process::Command;
        use std::time::{Duration, Instant};

        const CHILD_ENV: &str = "VDL_TEST_VIDEO_LIBRARY_DIR";
        if let Some(dir) = std::env::var_os(CHILD_ENV) {
            let dir = PathBuf::from(dir);
            fs::write(dir.join("child-ready"), b"").unwrap();
            update_videos(&dir.join("video_library.json"), |doc| {
                assert!(doc.videos[0].favorite);
                doc.videos[0].position_ms = 500;
                Ok(((), true))
            })
            .unwrap();
            return;
        }

        let dir = TestDir::new();
        let path = dir.0.join("video_library.json");
        update_videos(&path, |doc| {
            doc.videos.push(VideoEntry { path: "clip.mp4".into(), ..Default::default() });
            Ok(((), true))
        })
        .unwrap();
        let mut child = update_videos(&path, |doc| {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "library::tests::video_library_serializes_writes_from_two_processes"])
                .env(CHILD_ENV, &dir.0)
                .spawn()
                .unwrap();
            let ready = dir.0.join("child-ready");
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready.is_file() {
                assert!(child.try_wait().unwrap().is_none(), "子进程没有进入测试");
                assert!(Instant::now() < deadline, "等待子进程进入测试超时");
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(50));
            doc.videos[0].favorite = true;
            Ok((child, true))
        })
        .unwrap();
        assert!(child.wait().unwrap().success());
        let doc: VideoLibraryDoc = load_library_json(&path).unwrap();
        assert_eq!(doc.revision, 3);
        assert!(doc.videos[0].favorite);
        assert_eq!(doc.videos[0].position_ms, 500);
    }

    #[test]
    fn manga_concurrent_import_remove_and_progress_preserve_each_change() {
        use std::sync::Barrier;

        let dir = TestDir::new();
        let path = dir.0.join("manga_library.json");
        let imported = dir.0.join("import.json");
        fs::write(&imported, br#"{"Books":[{"Folder":"new","Title":"Imported"}]}"#).unwrap();
        update_manga(&path, |doc| {
            for folder in ["keep", "remove"] {
                doc.books.push(MangaBook { folder: folder.into(), ..Default::default() });
            }
            Ok(((), true))
        })
        .unwrap();
        let start = Barrier::new(3);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                assert_eq!(import_yiejian_json(&path, &imported).unwrap().0, 1);
            });
            scope.spawn(|| {
                start.wait();
                assert!(remove_manga_entry(&path, None, "remove", false).unwrap().removed_record);
            });
            start.wait();
            for _ in 0..8 {
                update_manga(&path, |doc| {
                    let book = doc.books.iter_mut().find(|book| book.folder == "keep").unwrap();
                    book.page_index += 1;
                    Ok(((), true))
                })
                .unwrap();
            }
        });
        let doc: MangaLibraryDoc = load_library_json(&path).unwrap();
        assert_eq!(doc.revision, 11);
        assert_eq!(doc.books.len(), 2);
        assert_eq!(doc.books[0].folder, "keep");
        assert_eq!(doc.books[0].page_index, 8);
        assert_eq!(doc.books[1].title, "Imported");
    }

    #[test]
    fn malformed_manifests_block_disk_deletion_and_preserve_original_bytes() {
        let dir = TestDir::new();
        let video_lib = dir.0.join("video_library.json");
        let manga_lib = dir.0.join("manga_library.json");
        let video = dir.0.join("clip.mp4");
        let book = dir.0.join("book");
        fs::write(&video, b"video").unwrap();
        fs::create_dir(&book).unwrap();
        fs::write(&video_lib, br#"{"videos":["#).unwrap();
        fs::write(&manga_lib, b"[]").unwrap();

        assert!(remove_video_entry(&video_lib, &dir.0, &video.to_string_lossy(), true).is_err());
        assert!(remove_manga_entry(&manga_lib, None, &book.to_string_lossy(), true).is_err());
        assert!(video.is_file());
        assert!(book.is_dir());
        assert_eq!(fs::read(&video_lib).unwrap(), br#"{"videos":["#);
        assert_eq!(fs::read(&manga_lib).unwrap(), b"[]");
    }

    #[test]
    fn video_cover_reuses_cache_for_legacy_entry_and_rejects_unlisted_video() {
        let dir = TestDir::new();
        let lib = dir.0.join("video_library.json");
        let video = dir.0.join("clip.mp4");
        fs::write(&video, b"video").unwrap();
        let path = video.to_string_lossy();
        let json = serde_json::json!({ "videos": [{ "path": path, "title": "旧记录" }] });
        fs::write(&lib, format!("\u{feff}{json}")).unwrap();
        let cover = cover_cache_file(&dir.0, &path);
        fs::create_dir_all(cover.parent().unwrap()).unwrap();
        fs::write(&cover, b"cached").unwrap();
        assert_eq!(ensure_library_video_cover(&lib, &dir.0, &path).unwrap(), Some(cover));
        assert!(ensure_library_video_cover(&lib, &dir.0, "unknown.mp4").is_err());
        assert_eq!(load_library_json::<VideoLibraryDoc>(&lib).unwrap().revision, 0);
    }

    #[test]
    fn first_manga_page_matches_recursive_natural_sort() {
        let dir = TestDir::new();
        assert_eq!(first_manga_page(&dir.0).unwrap(), None);
        for chapter in ["ch10", "ch2"] {
            fs::create_dir(dir.0.join(chapter)).unwrap();
            for page in ["p10.jpg", "p2.webp", "p1.txt"] {
                fs::write(dir.0.join(chapter).join(page), b"img").unwrap();
            }
        }
        let first = first_manga_page(&dir.0).unwrap();
        assert_eq!(first, scan_pages(&dir.0).unwrap().into_iter().next());
        assert_eq!(first, Some(dir.0.join("ch2").join("p2.webp")));
    }

    #[test]
    fn natural_sort_handles_episode_numbers() {
        let mut items = ["ch10.jpg", "ch2.jpg", "ch1.jpg", "ch100.jpg"];
        items.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(items, ["ch1.jpg", "ch2.jpg", "ch10.jpg", "ch100.jpg"]);
    }

    #[test]
    fn remove_video_entry_deletes_source_and_covers_or_keeps_on_record_only() {
        let base = std::env::temp_dir().join(format!("vdl_lib_del_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join(COVER_DIR)).unwrap();

        let v1 = base.join("clip1.mp4");
        let v1_cover = base.join("clip1_cover.jpg");
        let v1_cache = cover_cache_file(&base, &v1.to_string_lossy());
        let v2 = base.join("clip2.mp4");
        fs::write(&v1, b"mp4_data_1").unwrap();
        fs::write(&v1_cover, b"cover_1").unwrap();
        fs::write(&v1_cache, b"cache_1").unwrap();
        fs::write(&v2, b"mp4_data_2").unwrap();

        assert_eq!(find_downloaded_cover(&v1), Some(v1_cover.clone()));

        let lib_path = base.join("video_library.json");
        let doc = VideoLibraryDoc {
            revision: 1,
            folders: vec![base.to_string_lossy().into_owned()],
            videos: vec![
                VideoEntry {
                    path: v1.to_string_lossy().into_owned(),
                    title: "clip1".into(),
                    ..Default::default()
                },
                VideoEntry {
                    path: v2.to_string_lossy().into_owned(),
                    title: "clip2".into(),
                    ..Default::default()
                },
            ],
        };
        save_json_atomic(&lib_path, &doc).unwrap();

        // 1. 仅移除记录：源文件必须保留
        let r_rec = remove_video_entry(&lib_path, &base, &v2.to_string_lossy(), false).unwrap();
        assert!(!r_rec.deleted_disk);
        assert!(v2.is_file());

        // 2. 删除记录和源文件：主视频 + 同目录 _cover.jpg + 截帧缓存一并删除
        let r_disk = remove_video_entry(&lib_path, &base, &v1.to_string_lossy(), true).unwrap();
        assert!(r_disk.deleted_disk);
        assert_eq!(r_disk.removed_extras, 2);
        assert!(!v1.exists() && !v1_cover.exists() && !v1_cache.exists());

        let after: VideoLibraryDoc = load_json_or_default(&lib_path);
        assert!(after.videos.is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn check_videos_health_protects_offline_drive_and_discovers_top_level() {
        let base = std::env::temp_dir().join(format!("vdl_vid_check_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("sub")).unwrap();

        let existing = base.join("a.mp4");
        let ignored_cover = base.join("a_cover.jpg");
        let sub_vid = base.join("sub").join("nested.mp4");
        fs::write(&existing, b"v").unwrap();
        fs::write(&ignored_cover, b"c").unwrap();
        fs::write(&sub_vid, b"n").unwrap();

        let missing_local = base.join("deleted_locally.mp4");
        let offline_drive = PathBuf::from("Q:\\offline_drive_video_xyz\\ep1.mp4");

        let lib_path = base.join("video_library.json");
        let doc = VideoLibraryDoc {
            revision: 1,
            folders: vec![],
            videos: vec![
                VideoEntry {
                    path: missing_local.to_string_lossy().into_owned(),
                    title: "deleted".into(),
                    ..Default::default()
                },
                VideoEntry {
                    path: offline_drive.to_string_lossy().into_owned(),
                    title: "offline".into(),
                    ..Default::default()
                },
            ],
        };
        save_json_atomic(&lib_path, &doc).unwrap();

        let rep = check_videos_health(&lib_path, &base, Some(&base)).unwrap();
        assert_eq!(rep.added, 1);
        assert_eq!(rep.removed, 1);
        assert_eq!(rep.offline, 1);
        assert_eq!(rep.total, 2);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn batch_merge_matches_single_inserts_and_updates() {
        let existing = MangaBook {
            folder: "D:/Shelf/Vol1".into(),
            title: "自定标题".into(),
            page_index: 7,
            favorite: true,
            last_read: "2026-12-01".into(),
            ..Default::default()
        };
        let original = MangaLibraryDoc {
            revision: 3,
            books: vec![
                existing.clone(),
                MangaBook { title: "旧重复项".into(), ..existing },
                MangaBook { folder: "D:/Shelf/Vol2".into(), ..Default::default() },
            ],
            ..Default::default()
        };
        let batch = vec![
            (PathBuf::from("D:/Shelf/Vol3"), 10),
            (PathBuf::from("d:/shelf/VOL1/"), 20),
            (PathBuf::from("D:/Shelf/Vol4"), 30),
            (PathBuf::from(r"d:\Shelf\vol3"), 40),
            (PathBuf::from("D:/Shelf/Vol2"), 50),
        ];
        for entries in [&batch[..0], &batch[..1], &batch[..], &batch[1..2]] {
            for hint in [None, Some("  补标题  ")] {
                let mut expected = original.clone();
                let mut actual = original.clone();
                for _ in 0..2 {
                    let mut added = 0;
                    for (dir, count) in entries {
                        added += usize::from(upsert_manga_book(&mut expected, dir, *count, hint, "漫画", true));
                    }
                    assert_eq!(merge_manga_books(&mut actual, entries, hint), added);
                    assert_eq!(serde_json::to_value(&actual).unwrap(), serde_json::to_value(&expected).unwrap());
                }
            }
        }
    }

    #[test]
    fn count_only_discovery_keeps_page_and_folder_rules() {
        let temp = TestDir::new();
        let root = &temp.0;
        for dir in ["卷10/章节", "卷2", "空目录"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in ["卷10/章节/a.JPG", "卷10/2.webp", "卷2/页.png", "空目录/1.txt", "封面.jpeg"] {
            fs::write(root.join(file), b"x").unwrap();
        }
        for as_root in [false, true] {
            let scanned = discover_books(root, as_root).unwrap();
            let expected: Vec<_> = scanned.into_iter().map(|(dir, pages)| (dir, pages.len())).collect();
            assert_eq!(discover_book_counts(root, as_root).unwrap(), expected);
        }
        assert_eq!(count_manga_pages(root).unwrap(), 4);
        assert_eq!(discover_book_counts(root, true).unwrap(), vec![(root.join("卷2"), 1), (root.join("卷10"), 2)]);
        assert!(discover_book_counts(&root.join("空目录"), false).unwrap().is_empty());
        assert!(discover_book_counts(&root.join("不存在"), false).is_err());
    }

    #[test]
    fn discover_books_and_import_yiejian_preserves_existing() {
        let base = std::env::temp_dir().join(format!("vdl_manga_yiejian_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let book1 = base.join("book1");
        let book2 = base.join("book2");
        fs::create_dir_all(&book1).unwrap();
        fs::create_dir_all(&book2).unwrap();
        fs::write(book1.join("1.jpg"), b"x").unwrap();
        fs::write(book2.join("01.jpg"), b"x").unwrap();
        fs::write(book2.join("02.jpg"), b"x").unwrap();

        let discovered = discover_books(&base, true).unwrap();
        assert_eq!(discovered.len(), 2);

        let lib_path = base.join("manga_library.json");
        let existing_doc = MangaLibraryDoc {
            revision: 1,
            books: vec![MangaBook {
                folder: book1.to_string_lossy().into_owned(),
                title: "KeepExistingTitle".into(),
                page_index: 0,
                page_count: 1,
                favorite: true,
                ..Default::default()
            }],
            preferences: MangaPreferences::default(),
        };
        save_json_atomic(&lib_path, &existing_doc).unwrap();

        let yj_path = base.join("yiejian.json");
        let yj_json = serde_json::json!({
            "Books": [
                {
                    "Folder": book1.to_string_lossy(),
                    "Title": "OverwriteAttempt",
                    "PageIndex": 0,
                    "PageCount": 1,
                    "LastPage": book1.join("1.jpg").to_string_lossy(),
                    "Favorite": false
                },
                {
                    "Folder": book2.to_string_lossy(),
                    "Title": "BookTwo",
                    "PageIndex": 1,
                    "PageCount": 2,
                    "LastPage": book2.join("02.jpg").to_string_lossy(),
                    "LastRead": "2026-12-08T10:00:00",
                    "Favorite": true
                }
            ]
        });
        fs::write(&yj_path, serde_json::to_string(&yj_json).unwrap()).unwrap();

        let (added, after) = import_yiejian_json(&lib_path, &yj_path).unwrap();
        assert_eq!(added, 1);
        assert_eq!(after.books.len(), 2);
        assert_eq!(after.books[0].title, "KeepExistingTitle");
        assert_eq!(after.books[1].title, "BookTwo");
        assert_eq!(after.books[1].last_page, "02.jpg");
        assert!(after.books[1].favorite);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn remove_manga_entry_deletes_dir_or_keeps_on_record_only() {
        let base = std::env::temp_dir().join(format!("vdl_manga_del_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("downloads");
        let b1 = root.join("20261209_115848");
        let b2 = root.join("20261209_115900");
        fs::create_dir_all(b1.join("ch1")).unwrap();
        fs::create_dir_all(&b2).unwrap();
        fs::write(b1.join("ch1").join("001.jpg"), b"img1").unwrap();
        fs::write(b2.join("001.jpg"), b"img2").unwrap();

        let lib_path = base.join("manga_library.json");
        let doc = MangaLibraryDoc {
            revision: 1,
            books: vec![
                MangaBook {
                    folder: b1.to_string_lossy().replace('\\', "/"),
                    title: "BookOne".into(),
                    page_count: 1,
                    ..Default::default()
                },
                MangaBook {
                    folder: b2.to_string_lossy().into_owned(),
                    title: "BookTwo".into(),
                    page_count: 1,
                    ..Default::default()
                },
            ],
            preferences: MangaPreferences::default(),
        };
        save_json_atomic(&lib_path, &doc).unwrap();

        // 1. 仅移除记录：目录保留
        let r_rec = remove_manga_entry(&lib_path, Some(&root), &b2.to_string_lossy(), false).unwrap();
        assert!(!r_rec.deleted_disk);
        assert!(r_rec.removed_record);
        assert!(b2.is_dir());

        // 2. 连带磁盘删除：即使斜杠格式不同也能匹配并彻底清理目录
        let r_disk = remove_manga_entry(&lib_path, Some(&root), &b1.to_string_lossy(), true).unwrap();
        assert!(r_disk.deleted_disk);
        assert!(r_disk.removed_record);
        assert!(!b1.exists());

        let after: MangaLibraryDoc = load_json_or_default(&lib_path);
        assert!(after.books.is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn remove_manga_entry_refuses_to_delete_download_root() {
        let base = std::env::temp_dir().join(format!("vdl_manga_guard_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let lib_path = base.join("manga_library.json");

        let err = remove_manga_entry(&lib_path, Some(&base), &base.to_string_lossy(), true).unwrap_err();
        assert!(err.contains("拒绝删除"));
        assert!(base.is_dir());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn remove_manga_entry_refuses_unregistered_directory() {
        let base = std::env::temp_dir().join(format!("vdl_manga_unreg_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let book = base.join("book");
        fs::create_dir_all(&book).unwrap();
        fs::write(book.join("001.jpg"), b"page").unwrap();
        let lib_path = base.join("manga_library.json");
        let err = remove_manga_entry(&lib_path, Some(&base), &book.to_string_lossy(), true)
            .unwrap_err();
        assert!(err.contains("未登记"));
        assert!(book.is_dir());
        let _ = fs::remove_dir_all(&base);
    }
}
