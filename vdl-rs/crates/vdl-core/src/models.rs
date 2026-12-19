//! 媒体数据模型、判重与格式化辅助函数。
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QualityOption {
    pub label: String,
    pub url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub audio_url: String,
    #[serde(default)]
    pub backup_urls: Vec<String>,
    #[serde(default)]
    pub audio_backups: Vec<String>,
    #[serde(default)]
    pub fps: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VideoInfo {
    #[serde(default)]
    pub aweme_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub author_uid: String,
    #[serde(default)]
    pub sec_uid: String,
    #[serde(default)]
    pub cover_url: String,
    #[serde(default)]
    pub play_url: String,
    #[serde(default)]
    pub play_url_candidates: Vec<String>,
    /// 画质选项按 `(label, url)` 序列化。
    #[serde(default)]
    pub quality_options: Vec<(String, String)>,
    /// 多视频帖的分组编号。只有同一段视频的不同码率可以互作预览。
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub clip_groups: HashMap<String, usize>,
    #[serde(default)]
    pub quality_sizes: HashMap<String, u64>,
    #[serde(default)]
    pub audio_map: HashMap<String, String>,
    #[serde(default)]
    pub audio_upgrade_map: HashMap<String, String>,
    #[serde(default)]
    pub url_backups: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub audio_backups: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub raw_play_url: String,
    #[serde(default)]
    pub quality: String,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default)]
    pub duration: u64, // ms
    #[serde(default)]
    pub digg_count: u64,
    #[serde(default)]
    pub comment_count: u64,
    #[serde(default)]
    pub share_count: u64,
    #[serde(default)]
    pub create_time: u64,
    #[serde(default)]
    pub is_image: bool,
    #[serde(default)]
    pub image_urls: Vec<String>,
    #[serde(default)]
    pub image_live_url_groups: Vec<Vec<String>>,
    #[serde(default)]
    pub music_title: String,
    #[serde(default)]
    pub extra: HashMap<String, String>,
}

fn default_source() -> String {
    "douyin".to_string()
}

/// 连续的 Windows 非法文件名字符合并为一个下划线，按字符数截断。
pub fn sanitize_filename_part(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut prev_bad = false;
    let mut count = 0usize;
    for ch in raw.chars() {
        let is_bad = ch.is_control()
            || matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|');
        if is_bad {
            if !prev_bad {
                out.push('_');
                count += 1;
                prev_bad = true;
            }
        } else {
            out.push(ch);
            count += 1;
            prev_bad = false;
        }
        if count >= max_chars {
            break;
        }
    }
    while out.ends_with([' ', '.']) {
        out.pop();
    }
    let stem = out.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
            | "CONIN$"
            | "CONOUT$"
    );
    if reserved {
        out.insert(0, '_');
        if out.chars().count() > max_chars {
            out = out.chars().take(max_chars).collect();
        }
    }
    out
}

impl VideoInfo {
    pub fn duration_text(&self) -> String {
        let sec = self.duration / 1000;
        if sec == 0 {
            "--:--".to_string()
        } else {
            format!("{:02}:{:02}", sec / 60, sec % 60)
        }
    }

    pub fn type_text(&self) -> &'static str {
        if self.is_image {
            "图集"
        } else {
            "视频"
        }
    }

    pub fn safe_title(&self, max_len: usize) -> String {
        let raw = if self.title.trim().is_empty() {
            self.aweme_id.trim()
        } else {
            self.title.trim()
        };
        let cleaned = sanitize_filename_part(raw, max_len);
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            self.aweme_id.clone()
        } else {
            trimmed.to_string()
        }
    }

    pub fn unique_id(&self) -> String {
        let aid = self.aweme_id.trim();
        if !aid.is_empty() {
            format!("{}_{}", self.source, aid)
        } else {
            format!("{}_{}", self.source, self.safe_title(40))
        }
    }

    pub fn size_of(&self, url: &str) -> u64 {
        self.quality_sizes.get(url).copied().unwrap_or(0)
    }

    pub fn backups_of(&self, url: &str) -> Vec<String> {
        self.url_backups
            .get(url)
            .map(|v| v.iter().filter(|u| !u.is_empty()).cloned().collect())
            .unwrap_or_default()
    }

    pub fn audio_backups_of(&self, url: &str) -> Vec<String> {
        self.audio_backups
            .get(url)
            .map(|v| v.iter().filter(|u| !u.is_empty()).cloned().collect())
            .unwrap_or_default()
    }

    pub fn quality_label(&self, index: usize, with_size: bool) -> String {
        let Some((label, url)) = self.quality_options.get(index) else {
            return String::new();
        };
        if with_size {
            let sz = self.size_of(url);
            if sz > 0 {
                return format!("{label} · {}", fmt_size(sz as f64));
            }
        }
        label.clone()
    }

    pub fn fps_at(&self, index: usize) -> u32 {
        self.quality_options
            .get(index)
            .map(|(label, _)| fps_in_label(label))
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum TaskStatus {
    #[serde(rename = "等待中")]
    Waiting,
    #[serde(rename = "下载中")]
    Downloading,
    #[serde(rename = "合并中")]
    Merging,
    #[serde(rename = "已完成")]
    Completed,
    #[serde(rename = "失败")]
    Failed,
    #[serde(rename = "已取消")]
    Cancelled,
}

impl Default for TaskStatus {
    fn default() -> Self {
        Self::Waiting
    }
}

impl TaskStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Waiting => "等待中",
            Self::Downloading => "下载中",
            Self::Merging => "合并中",
            Self::Completed => "已完成",
            Self::Failed => "失败",
            Self::Cancelled => "已取消",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadTaskInfo {
    pub task_id: String,
    pub url: String,
    pub save_path: String,
    pub name: String,
    pub quality: String,
    pub total: u64,
    pub downloaded: u64,
    pub speed: f64,
    pub status: TaskStatus,
    pub error: String,
    pub cover_url: String,
    pub convert_to_gif: bool,
    pub gif_path: String,
}

impl DownloadTaskInfo {
    pub fn percent(&self) -> u8 {
        if self.total == 0 {
            return 0;
        }
        ((self.downloaded.saturating_mul(100)) / self.total).min(100) as u8
    }
}

/// 扫描下载目录及一层作者子目录，收集已提交视频的文件名（供增量去重）。
pub fn scan_downloaded_ids(base_dir: &Path, source: &str) -> HashSet<String> {
    scan_download_entries(base_dir, source).0
}

fn scan_download_entries(base_dir: &Path, source: &str) -> (HashSet<String>, HashMap<String, Vec<PathBuf>>) {
    let mut found = HashSet::new();
    let mut galleries: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let prefix = (!source.is_empty()).then(|| format!("{source}_"));
    let mut take = |entry: &fs::DirEntry| {
        let Ok(kind) = entry.file_type() else { return; };
        let path = entry.path();
        let key = if kind.is_dir() { path.file_name() } else { path.file_stem() };
        let Some(stem) = key.and_then(|s| s.to_str()) else { return; };
        if prefix.as_ref().is_some_and(|prefix| !stem.starts_with(prefix)) {
            return;
        }
        if kind.is_file() && crate::library::is_video_file_entry(&path, "") {
            found.insert(stem.to_string());
        } else if kind.is_dir() {
            let mut parts = stem.splitn(3, '_');
            if let (Some(site), Some(id)) = (parts.next(), parts.next()) {
                galleries.entry(format!("{site}_{id}")).or_default().push(path);
            }
        }
    };
    if let Ok(entries) = fs::read_dir(base_dir) {
        for entry in entries.flatten() {
            take(&entry);
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                if let Ok(children) = fs::read_dir(entry.path()) {
                    children.flatten().for_each(|child| take(&child));
                }
            }
        }
    }
    (found, galleries)
}

/// 预先提取 `<source>_<id>` 前缀索引，把批量判重从 O(N*M) 降至 O(1) 哈希查找。
#[derive(Debug, Default)]
pub struct DownloadedIndex {
    stems: HashSet<String>,
    two_part_prefixes: HashSet<String>,
    galleries: HashMap<String, Vec<PathBuf>>,
}

impl DownloadedIndex {
    pub fn from_stems(existing: &HashSet<String>) -> Self {
        let mut two_part_prefixes = HashSet::with_capacity(existing.len());
        for stem in existing {
            if let Some(first) = stem.find('_') {
                if let Some(rel_second) = stem[first + 1..].find('_') {
                    two_part_prefixes.insert(stem[..first + 1 + rel_second].to_string());
                } else {
                    two_part_prefixes.insert(stem.clone());
                }
            }
        }
        Self {
            stems: existing.clone(),
            two_part_prefixes,
            galleries: HashMap::new(),
        }
    }

    pub fn contains_uid(&self, uid: &str) -> bool {
        let uid = uid.trim();
        if uid.is_empty() {
            return false;
        }
        if self.stems.contains(uid) || self.two_part_prefixes.contains(uid) {
            return true;
        }
        // 兜底：若 uid 自身带多于 1 个下划线，回退到精确边界扫描
        if uid.bytes().filter(|&b| b == b'_').count() > 1 {
            return self.stems.iter().any(|stem| {
                stem == uid
                    || (stem.starts_with(uid) && stem.as_bytes().get(uid.len()) == Some(&b'_'))
            });
        }
        false
    }

    pub fn from_download_dir(base_dir: &Path, source: &str) -> Self {
        let (stems, galleries) = scan_download_entries(base_dir, source);
        let mut index = Self::from_stems(&stems);
        index.galleries = galleries;
        index
    }

    pub fn contains(&self, info: &VideoInfo) -> bool {
        let uid = info.unique_id();
        if !info.is_image {
            return self.contains_uid(&uid);
        }
        !info.image_urls.is_empty() && self.galleries.get(&uid).is_some_and(|folders| {
            folders.iter().any(|folder| (1..=info.image_urls.len()).all(|page| {
                ["jpg", "jpeg", "png", "webp", "gif", "mp4"].iter().any(|ext| {
                    let path = folder.join(format!("{page:03}.{ext}"));
                    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
                })
            }))
        })
    }
}

/// 严格前缀边界判定：`stem == uid || stem.starts_with("<uid>_")`，防 `x_1234` 误命中 `x_12345_...`。
pub fn is_already_downloaded(info: &VideoInfo, existing: &HashSet<String>) -> bool {
    let uid = info.unique_id();
    let uid = uid.trim();
    if uid.is_empty() || existing.is_empty() {
        return false;
    }
    existing.iter().any(|stem| {
        stem == uid || (stem.starts_with(uid) && stem.as_bytes().get(uid.len()) == Some(&b'_'))
    })
}

pub fn fmt_size(mut num: f64) -> String {
    for unit in ["B", "KB", "MB", "GB"] {
        if num < 1024.0 || unit == "GB" {
            return if unit == "B" {
                format!("{} B", num as u64)
            } else {
                format!("{num:.1} {unit}")
            };
        }
        num /= 1024.0;
    }
    format!("{num:.1} GB")
}

pub fn fmt_speed(bps: f64) -> String {
    format!("{}/s", fmt_size(bps))
}

pub fn fmt_count(n: u64) -> String {
    if n < 10_000 {
        n.to_string()
    } else if n < 100_000_000 {
        format!("{:.1}万", n as f64 / 10_000.0)
    } else {
        format!("{:.1}亿", n as f64 / 100_000_000.0)
    }
}

/// 从画质标签（如 `1080p · 60fps` 或 `1080P60 高帧率`）零分配提取整数帧率。
#[inline]
pub fn fps_in_label(label: &str) -> u32 {
    let bytes = label.as_bytes();
    if bytes.len() >= 4 {
        for i in 0..=bytes.len() - 3 {
            if (bytes[i] | 32) == b'f'
                && (bytes[i + 1] | 32) == b'p'
                && (bytes[i + 2] | 32) == b's'
            {
                let mut start = i;
                while start > 0 && bytes[start - 1].is_ascii_digit() {
                    start -= 1;
                }
                if start < i {
                    if let Ok(v) = label[start..i].parse::<u32>() {
                        return v;
                    }
                }
            }
        }
    }
    for i in 0..bytes.len() {
        if (bytes[i] | 32) == b'p' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if let Ok(v) = label[start..end].parse::<u32>() {
                if v >= 24 {
                    return v;
                }
            }
        }
    }
    0
}

/// 从画质标签提取 `(短边像素高度, fps, 是否 AV1)`。
pub fn parse_preview_meta(label: &str) -> (u32, u32, bool) {
    let mut height = 0u32;
    let bytes = label.as_bytes();
    // 识别 `1920×1080` 或 `1920x1080`
    let mut found_dim = false;
    for (idx, _) in label.char_indices() {
        let rest = &label[idx..];
        let mut sep = None;
        if rest.starts_with('×') {
            sep = Some('×'.len_utf8());
        } else if rest.starts_with('x') || rest.starts_with('X') {
            sep = Some(1);
        }
        if let Some(sep_len) = sep {
            let left_digits: String = label[..idx]
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit())
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let right_digits: String = label[idx + sep_len..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if left_digits.len() >= 2 && right_digits.len() >= 2 {
                if let (Ok(w), Ok(h)) = (left_digits.parse::<u32>(), right_digits.parse::<u32>()) {
                    height = w.min(h);
                    found_dim = true;
                    break;
                }
            }
        }
    }
    if !found_dim {
        // 识别 `720p` / `1080P` / `2160P`
        for (i, &b) in bytes.iter().enumerate() {
            if (b | 32) == b'p' && i >= 3 {
                let mut start = i;
                while start > 0 && bytes[start - 1].is_ascii_digit() {
                    start -= 1;
                }
                if i - start >= 3 && i - start <= 4 {
                    if let Ok(h) = label[start..i].parse::<u32>() {
                        height = h;
                        break;
                    }
                }
            }
        }
    }
    let fps = fps_in_label(label);
    let is_av1 = label.to_ascii_lowercase().contains("av1");
    (height, fps, is_av1)
}

/// 预览优先选择较流畅的 720p 或 1080p H.264。
/// 返回 `(preview_label, preview_url, downgraded_from_label)`。
pub fn select_preview_option(
    info: &VideoInfo,
    selected_index: usize,
) -> (String, String, Option<String>) {
    let options = &info.quality_options;
    let (orig_label, orig_url) = if let Some((l, u)) = options.get(selected_index) {
        (l.clone(), u.clone())
    } else {
        (
            if info.quality.is_empty() {
                "视频".into()
            } else {
                info.quality.clone()
            },
            info.play_url.clone(),
        )
    };
    if options.is_empty() || orig_url.is_empty() {
        return (orig_label, orig_url, None);
    }
    let (orig_h, _, orig_av1) = parse_preview_meta(&orig_label);
    if orig_h <= 1080 && !orig_av1 {
        return (orig_label, orig_url, None);
    }

    let mut best_idx: Option<usize> = None;
    let mut best_score: Option<(u8, u8, u32, u32)> = None;
    let group = info.clip_groups.get(&orig_url);
    for (idx, (lab, url)) in options.iter().enumerate() {
        if info.clip_groups.get(url) != group { continue; }
        let (h, fps, av1) = parse_preview_meta(lab);
        if h == 0 || h > 1080 {
            continue;
        }
        let tier = if (700..=800).contains(&h) {
            3
        } else if h > 800 {
            2
        } else if h >= 480 {
            1
        } else {
            0
        };
        let key = (if av1 { 0 } else { 1 }, tier, fps, h);
        if best_score.is_none_or(|b| key > b) {
            best_score = Some(key);
            best_idx = Some(idx);
        }
    }

    if let Some(idx) = best_idx {
        let (cand_lab, cand_url) = &options[idx];
        if cand_url != &orig_url && !cand_url.is_empty() {
            return (cand_lab.clone(), cand_url.clone(), Some(orig_label));
        }
    }
    (orig_label, orig_url, None)
}

/// 零分配快速路径清洗 Cookie（全可打印 ASCII 且无空白首尾直接借用返回）。
#[inline]
pub fn clean_cookie_cow(raw: &str) -> std::borrow::Cow<'_, str> {
    let trimmed = raw.trim();
    if trimmed
        .bytes()
        .all(|b| (0x20..=0x7E).contains(&b))
    {
        return std::borrow::Cow::Borrowed(trimmed);
    }
    std::borrow::Cow::Owned(clean_cookie(raw))
}

/// 剥离非 Latin-1 / 控制字符（与 HTTP 头兼容并防止 CRLF 注入）。
pub fn clean_cookie(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            let code = c as u32;
            (0x20..=0xFF).contains(&code) && c != '\r' && c != '\n'
        })
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_respects_uid_boundary() {
        let mut set = HashSet::new();
        set.insert("x_12345_title".to_string());
        let a = VideoInfo {
            aweme_id: "1234".into(),
            source: "x".into(),
            ..Default::default()
        };
        let b = VideoInfo {
            aweme_id: "12345".into(),
            source: "x".into(),
            ..Default::default()
        };
        assert!(!is_already_downloaded(&a, &set));
        assert!(is_already_downloaded(&b, &set));
    }

    #[test]
    fn downloaded_index_accepts_complete_albums_and_ignores_transient_files() {
        let path = std::env::temp_dir().join(format!("vdl_downloaded_index_{}", std::process::id()));
        let album = path.join("author").join("douyin_3_gallery");
        fs::create_dir_all(&album).unwrap();
        fs::write(path.join("douyin_1_title.mp4"), b"video").unwrap();
        fs::write(path.join("douyin_2_title_cover.jpg"), b"cover").unwrap();
        fs::write(path.join("douyin_2_title.mp4.part"), b"partial").unwrap();
        fs::write(album.join("001.jpg"), b"first").unwrap();
        let gallery = VideoInfo {
            source: "douyin".into(),
            aweme_id: "3".into(),
            is_image: true,
            image_urls: vec!["first".into(), "second".into()],
            ..Default::default()
        };
        let index = DownloadedIndex::from_download_dir(&path, "douyin");
        assert!(index.contains_uid("douyin_1"));
        assert!(!index.contains_uid("douyin_2"));
        assert!(!index.contains(&gallery));
        fs::write(album.join("002.gif"), b"second").unwrap();
        assert!(index.contains(&gallery));
        fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn fps_label_extracts_both_forms() {
        assert_eq!(fps_in_label("1920×1080 · 2854kbps · 60fps"), 60);
        assert_eq!(fps_in_label("1080P60 高帧率"), 60);
        assert_eq!(fps_in_label("720P 高清"), 0);
    }

    #[test]
    fn clean_cookie_strips_non_latin1_and_crlf() {
        assert_eq!(clean_cookie("a=1; nick=测试; b=2\r\nX: y"), "a=1; nick=; b=2X: y");
    }

    #[test]
    fn sanitize_filename_part_collapses_consecutive_invalid_chars_and_truncates() {
        assert_eq!(sanitize_filename_part("a//b:c\r\nd", 20), "a_b_c_d");
        assert_eq!(sanitize_filename_part("测试标题很长很长", 4), "测试标题");
        assert_eq!(sanitize_filename_part("CON", 20), "_CON");
        assert_eq!(sanitize_filename_part("aux.txt", 20), "_aux.txt");
        assert_eq!(sanitize_filename_part("name. . ", 20), "name");
        assert_eq!(sanitize_filename_part("a\u{0001}b", 20), "a_b");
    }

    #[test]
    fn preview_never_switches_to_a_different_clip() {
        let mut info = VideoInfo {
            quality_options: vec![
                ("视频 1 · 3840×2160".into(), "hi1".into()),
                ("视频 2 · 1280×720".into(), "lo2".into()),
            ],
            clip_groups: HashMap::from([("hi1".into(), 1), ("lo2".into(), 2)]),
            ..Default::default()
        };
        assert_eq!(select_preview_option(&info, 0).1, "hi1");
        info.quality_options.push(("视频 1 · 640×360".into(), "lo1".into()));
        info.clip_groups.insert("lo1".into(), 1);
        let encoded = serde_json::to_string(&info).unwrap();
        let decoded: VideoInfo = serde_json::from_str(&encoded).unwrap();
        assert_eq!(select_preview_option(&decoded, 0).1, "lo1");
    }

    #[test]
    fn select_preview_option_downgrades_4k_or_av1_to_720p_h264() {
        let info = VideoInfo {
            quality_options: vec![
                ("4K 3840×2160 AV1".into(), "https://ex/4k.mp4".into()),
                ("1080P60 H264".into(), "https://ex/1080.mp4".into()),
                ("720P 1280×720 60fps".into(), "https://ex/720.mp4".into()),
            ],
            ..Default::default()
        };
        let (lab, url, downgraded) = select_preview_option(&info, 0);
        assert_eq!(lab, "720P 1280×720 60fps");
        assert_eq!(url, "https://ex/720.mp4");
        assert_eq!(downgraded.as_deref(), Some("4K 3840×2160 AV1"));

        let (lab2, url2, downgraded2) = select_preview_option(&info, 1);
        assert_eq!(lab2, "1080P60 H264");
        assert_eq!(url2, "https://ex/1080.mp4");
        assert!(downgraded2.is_none());
    }
}
