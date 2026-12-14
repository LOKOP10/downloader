//! 仅管理程序同级的官方 Windows x64 独立内核，不搜索系统 PATH。
use crate::ytdlp;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::Path,
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command, sync::Mutex, time::timeout};

static LOCK: Mutex<()> = Mutex::const_new(());
const MAX_SIZE: u64 = 128 * 1024 * 1024;
const API: &str = "https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest";

async fn version(path: &Path) -> Result<String, String> {
    if !ytdlp::is_standalone(path) {
        return Err("请选择官方 yt-dlp Windows 独立内核".into());
    }
    let mut cmd = Command::new(path);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let out = timeout(
        Duration::from_secs(15),
        cmd.kill_on_drop(true)
            .args([
                "--ignore-config",
                "--no-plugin-dirs",
                "--no-js-runtimes",
                "--version",
            ])
            .output(),
    )
    .await
    .map_err(|_| "读取内核版本超时")?
    .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !out.status.success() || !valid_tag(&text) {
        return Err("无法识别 yt-dlp 版本".into());
    }
    Ok(text)
}

fn valid_tag(tag: &str) -> bool {
    let fields: Vec<_> = tag.split('.').collect();
    (3..=4).contains(&fields.len())
        && fields[0].len() == 4
        && fields
            .iter()
            .all(|v| !v.is_empty() && v.len() <= 5 && v.bytes().all(|c| c.is_ascii_digit()))
}

struct Release {
    tag: String,
    url: String,
    sha256: String,
    size: u64,
}
fn release(doc: &Value) -> Result<Release, String> {
    let tag = doc["tag_name"]
        .as_str()
        .filter(|s| valid_tag(s))
        .ok_or("发布版本无效")?;
    let asset = doc["assets"]
        .as_array()
        .and_then(|list| list.iter().find(|a| a["name"] == "yt-dlp.exe"))
        .ok_or("官方发布中没有 Windows x64 内核")?;
    let url = format!("https://github.com/yt-dlp/yt-dlp/releases/download/{tag}/yt-dlp.exe");
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|s| s.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("缺少内核 SHA256 校验值")?;
    let size = asset["size"]
        .as_u64()
        .filter(|s| (1024 * 1024..=MAX_SIZE).contains(s))
        .ok_or("内核大小异常")?;
    if asset["browser_download_url"] != url || doc["draft"] != false || doc["prerelease"] != false {
        return Err("内核来源或发布类型不符".into());
    }
    Ok(Release {
        tag: tag.to_owned(),
        url,
        sha256: sha256.to_owned(),
        size,
    })
}

fn replace(new: &Path, current: &Path, old: &Path) -> Result<(), String> {
    if current.is_file() {
        if !ytdlp::is_standalone(current) {
            return Err("同名文件不是独立内核，未覆盖".into());
        }
        if old.exists() && !ytdlp::is_standalone(old) {
            return Err("已有同名备份，未覆盖".into());
        }
        fs::copy(current, old).map_err(|e| format!("备份当前内核失败：{e}"))?;
    }
    fs::rename(new, current).map_err(|e| format!("切换内核失败，请等当前任务结束后再试：{e}"))
}

async fn install(
    http: &reqwest::Client,
    r: &Release,
    path: &Path,
    old: &Path,
) -> Result<(), String> {
    let tmp = path.with_file_name(format!(".yt-dlp-{}.exe", std::process::id()));
    let mut response = http
        .get(&r.url)
        .header("Accept-Encoding", "identity")
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("下载内核失败：{e}"))?;
    let mut out = tokio::fs::File::create_new(&tmp)
        .await
        .map_err(|e| e.to_string())?;
    let result = async {
        let mut total = 0u64;
        let mut hash = Sha256::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
            total += chunk.len() as u64;
            if total > r.size {
                return Err("内核文件超过发布长度".to_string());
            }
            hash.update(&chunk);
            out.write_all(&chunk).await.map_err(|e| e.to_string())?;
        }
        out.sync_all().await.map_err(|e| e.to_string())?;
        drop(out);
        if total != r.size
            || !r
                .sha256
                .eq_ignore_ascii_case(&format!("{:x}", hash.finalize()))
        {
            return Err("内核文件长度或 SHA256 不符".into());
        }
        if version(&tmp).await? != r.tag {
            return Err("内核版本与发布信息不一致".into());
        }
        replace(&tmp, path, old)
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

pub async fn run(action: &str) -> Result<Value, String> {
    let _guard = LOCK.try_lock().map_err(|_| "内核管理操作进行中")?;
    let path = ytdlp::executable().unwrap_or(
        std::env::current_exe()
            .map_err(|e| e.to_string())?
            .with_file_name("yt-dlp.exe"),
    );
    let old = path.with_file_name("yt-dlp.previous.exe");
    let mut latest = None;
    match action {
        "status" => {}
        "check" | "install" => {
            let client = reqwest::Client::builder()
                .https_only(true)
                .user_agent("VDL-desktop")
                .connect_timeout(Duration::from_secs(12))
                .timeout(Duration::from_secs(120))
                .build()
                .map_err(|e| e.to_string())?;
            let doc = client
                .get(API)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| format!("读取官方发布信息失败：{e}"))?
                .json::<Value>()
                .await
                .map_err(|e| e.to_string())?;
            let r = release(&doc)?;
            if action == "install"
                && (!path.is_file() || version(&path).await.ok().as_deref() != Some(r.tag.as_str()))
            {
                install(&client, &r, &path, &old).await?;
            }
            latest = Some(r.tag);
        }
        "rollback" => {
            if !old.is_file() {
                return Err("没有可回滚的内核版本".into());
            }
            version(&old).await?;
            fs::rename(&old, &path).map_err(|e| format!("回滚失败：{e}"))?;
        }
        _ => return Err("用法：vdl-cli core [status|check|install|rollback]".into()),
    }
    let installed = if ytdlp::executable().is_some() {
        Some(version(&path).await?)
    } else {
        None
    };
    Ok(json!({"installed":installed,"latest":latest,"path":path,"rollback":old.is_file()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_official_verified_releases() {
        let mut doc = json!({"tag_name":"2026.12.12","draft":false,"prerelease":false,"assets":[{
            "name":"yt-dlp.exe","digest":format!("sha256:{}","a".repeat(64)),"size":20000000,
            "browser_download_url":"https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12/yt-dlp.exe"
        }]});
        assert_eq!(release(&doc).unwrap().tag, "2026.12.12");
        doc["assets"][0]["digest"] = Value::Null;
        assert!(release(&doc).is_err());
        doc["assets"][0]["digest"] = format!("sha256:{}", "a".repeat(64)).into();
        doc["assets"][0]["browser_download_url"] = "https://example.org/yt-dlp.exe".into();
        assert!(release(&doc).is_err());
        assert!(!valid_tag("2026.12/1.1"));
    }
}
