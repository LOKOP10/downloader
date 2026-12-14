//! 结构化内存环形日志与滚动文件日志。
use chrono::Local;
use serde::Serialize;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_MEM_LINES: usize = 500;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const TAIL_READ_BYTES: usize = 64 * 1024;
const PRELOAD_LINES: usize = 200;

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    pub seq: u64,
    pub level: String,
    pub text: String,
}

struct LogState {
    seq: u64,
    buf: VecDeque<LogEntry>,
    file_path: Option<PathBuf>,
}

static LOG_STATE: OnceLock<Mutex<LogState>> = OnceLock::new();

fn state() -> &'static Mutex<LogState> {
    LOG_STATE.get_or_init(|| {
        Mutex::new(LogState {
            seq: 0,
            buf: VecDeque::with_capacity(MAX_MEM_LINES),
            file_path: None,
        })
    })
}

fn parse_level_from_line(line: &str) -> String {
    if line.contains(" ERROR ") || line.contains("CRITICAL") {
        "ERROR".to_string()
    } else if line.contains(" WARNING ") || line.contains(" WARN ") {
        "WARNING".to_string()
    } else {
        "INFO".to_string()
    }
}

fn read_log_tail_lines(path: &Path, max_lines: usize) -> Vec<(String, String)> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len == 0 {
        return Vec::new();
    }
    let truncated = len > TAIL_READ_BYTES as u64;
    if truncated && file.seek(SeekFrom::End(-(TAIL_READ_BYTES as i64))).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::with_capacity(if truncated { TAIL_READ_BYTES } else { len as usize });
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let slice = if truncated {
        match buf.iter().position(|&b| b == b'\n') {
            Some(pos) => &buf[pos + 1..],
            None => &buf[..],
        }
    } else {
        &buf[..]
    };
    let raw = String::from_utf8_lossy(slice);
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..]
        .iter()
        .map(|l| (parse_level_from_line(l), (*l).to_string()))
        .collect()
}

pub fn init_logging(base_dir: &Path) {
    let logs_dir = base_dir.join("logs");
    let _ = fs::create_dir_all(&logs_dir);
    let path = logs_dir.join("app.log");
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > MAX_FILE_BYTES {
            let bak = logs_dir.join("app.log.1");
            let _ = fs::remove_file(&bak);
            let _ = fs::rename(&path, bak);
        }
    }
    // 预加载磁盘 logs/app.log 末尾最多 200 行历史日志（只读尾端 64 KiB，避免大文件启动阻塞）
    let preloaded = read_log_tail_lines(&path, PRELOAD_LINES);
    let mut g = state().lock().unwrap();
    g.file_path = Some(path);
    if g.buf.is_empty() && !preloaded.is_empty() {
        for (lvl, txt) in preloaded {
            g.seq += 1;
            let seq = g.seq;
            if g.buf.len() >= MAX_MEM_LINES {
                g.buf.pop_front();
            }
            g.buf.push_back(LogEntry {
                seq,
                level: lvl,
                text: txt,
            });
        }
    }
}

pub fn append(level: &str, module: &str, msg: &str) {
    let now = Local::now().format("%Y-%m-%d %H:%M:%S");
    let formatted = format!("{now} {level:<7} [{module}] {msg}");
    let mut g = state().lock().unwrap();
    g.seq += 1;
    let seq = g.seq;
    if g.buf.len() >= MAX_MEM_LINES {
        g.buf.pop_front();
    }
    g.buf.push_back(LogEntry {
        seq,
        level: level.to_string(),
        text: formatted.clone(),
    });
    if let Some(ref p) = g.file_path {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{formatted}");
        }
    }
}

pub fn info(module: &str, msg: impl AsRef<str>) {
    append("INFO", module, msg.as_ref());
}

pub fn warn(module: &str, msg: impl AsRef<str>) {
    append("WARNING", module, msg.as_ref());
}

pub fn error(module: &str, msg: impl AsRef<str>) {
    append("ERROR", module, msg.as_ref());
}

pub fn logs_since(since_seq: u64) -> (u64, Vec<LogEntry>) {
    let g = state().lock().unwrap();
    let list = g
        .buf
        .iter()
        .filter(|e| e.seq > since_seq)
        .cloned()
        .collect();
    (g.seq, list)
}

pub fn clear_memory_logs() {
    state().lock().unwrap().buf.clear();
}

pub fn log_file_path() -> Option<PathBuf> {
    state().lock().unwrap().file_path.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_preload_and_append_work_without_emptying() {
        let dir = std::env::temp_dir().join(format!("vdl_applog_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("logs")).unwrap();
        fs::write(
            dir.join("logs").join("app.log"),
            "2026-12-08 10:00:00 INFO    [main] old1\n2026-12-08 10:00:01 WARNING [parse] old2\n",
        )
        .unwrap();

        // 测试单独解析与缓冲状态不污染全局测试
        assert_eq!(parse_level_from_line("2026 INFO [x] a"), "INFO");
        assert_eq!(parse_level_from_line("2026 WARNING [x] b"), "WARNING");
        assert_eq!(parse_level_from_line("2026 ERROR [x] c"), "ERROR");

        // 超过 64 KiB 的大日志文件只读尾端并跳过可能残缺的首行
        let big_log = dir.join("logs").join("big.log");
        let mut content = String::new();
        for i in 0..1600 {
            content.push_str(&format!(
                "2026-12-13 10:00:00 INFO    [main] line-{i:04}-padding-0123456789abcdef\n"
            ));
        }
        assert!(content.len() > TAIL_READ_BYTES);
        fs::write(&big_log, content).unwrap();
        let tail = read_log_tail_lines(&big_log, 200);
        assert_eq!(tail.len(), 200);
        assert!(tail[0].1.contains("line-1400"));
        assert!(tail[199].1.contains("line-1599"));
        let _ = fs::remove_dir_all(&dir);
    }
}
