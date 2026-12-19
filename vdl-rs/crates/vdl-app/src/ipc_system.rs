//! 系统文件选择与文件管理器操作。使用 STA 线程，避免阻塞窗口和异步运行时。
use serde_json::{json, Value};
use std::path::Path;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::{
    System::Com::*,
    UI::{
        Shell::{self, Common::COMDLG_FILTERSPEC, *},
        WindowsAndMessaging::SW_SHOWNORMAL,
    },
};

pub(super) async fn handle(cmd: &str, params: Value) -> Result<Value, String> {
    let cmd = cmd.to_owned();
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("vdl-file-dialog".into())
        .spawn(move || {
            let result = unsafe {
                CoInitializeEx(None, COINIT_APARTMENTTHREADED)
                    .ok()
                    .and_then(|_| {
                        let result = execute(&cmd, &params);
                        CoUninitialize();
                        result
                    })
            };
            let _ = tx.send(result.map_err(|e| format!("系统操作失败：{e}")));
        })
        .map_err(|e| e.to_string())?;
    rx.await.map_err(|_| "系统文件操作中断".to_string())?
}

fn filters(raw: &str) -> Vec<(HSTRING, HSTRING)> {
    let raw: Vec<_> = raw.split('|').collect();
    raw.chunks_exact(2)
        .filter(|p| !p[0].is_empty() && !p[1].is_empty())
        .map(|p| (HSTRING::from(p[0]), HSTRING::from(p[1])))
        .collect()
}

fn execute(cmd: &str, params: &Value) -> windows::core::Result<Value> {
    if cmd == "system.open_work" {
        let url = vdl_parsers::official_work_page(params["text"].as_str().unwrap_or_default())
            .ok_or_else(|| windows::core::Error::new(
                windows::Win32::Foundation::E_INVALIDARG,
                "没有可打开的官网作品页",
            ))?;
        let target = HSTRING::from(url);
        let result = unsafe {
            ShellExecuteW(None, w!("open"), &target, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL)
        };
        if result.0 as isize <= 32 {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "无法打开默认浏览器",
            ));
        }
        return Ok(json!({ "ok": true }));
    }
    if cmd == "system.open" {
        let s = params["target"].as_str().unwrap_or("");
        let path = Path::new(s);
        if s.trim().is_empty() || !path.exists() {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_INVALIDARG,
                "找不到目标文件或目录",
            ));
        }
        let select = params["select"].as_bool() == Some(true);
        let open_file = params["open_file"].as_bool() == Some(true);
        if path.is_file() && !select && open_file && !open_file_allowed(path) {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_INVALIDARG,
                "仅允许通过界面打开日志或文本文件",
            ));
        }
        let target = if path.is_file() && !select && !open_file {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        let name = HSTRING::from(target.as_os_str());
        unsafe {
            if select && path.is_file() {
                let mut item = std::ptr::null_mut();
                Shell::SHParseDisplayName(&name, None, &mut item, 0, None)?;
                let shown = Shell::SHOpenFolderAndSelectItems(item, None, 0);
                CoTaskMemFree(Some(item.cast()));
                shown?;
            } else if (ShellExecuteW(
                None,
                w!("open"),
                &name,
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
            .0 as isize)
                <= 32
            {
                return Err(windows::core::Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    "无法打开文件或文件夹",
                ));
            }
        }
        return Ok(json!({"ok":true}));
    }
    let multi = cmd == "system.pick_files";
    let folder = cmd == "system.pick_folder";
    if !folder && !multi && cmd != "system.pick_file" {
        return Err(windows::core::Error::new(
            windows::Win32::Foundation::E_INVALIDARG,
            "未知系统命令",
        ));
    }
    let labels = filters(params["filter"].as_str().unwrap_or("所有文件|*.*"));
    let specs: Vec<_> = labels
        .iter()
        .map(|(name, spec)| COMDLG_FILTERSPEC {
            pszName: PCWSTR(name.as_ptr()),
            pszSpec: PCWSTR(spec.as_ptr()),
        })
        .collect();
    // COM 对象限定在当前 STA 线程。HSTRING 的生命周期覆盖整个对话框。
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let mut flags =
            dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR | FOS_PATHMUSTEXIST;
        if folder {
            flags |= FOS_PICKFOLDERS;
        } else {
            flags |= FOS_FILEMUSTEXIST;
            if !specs.is_empty() {
                dialog.SetFileTypes(&specs)?;
            }
        }
        if multi {
            flags |= FOS_ALLOWMULTISELECT;
        }
        dialog.SetOptions(flags)?;
        if let Some(s) = params["initial"].as_str().filter(|s| Path::new(s).is_dir()) {
            if let Ok(item) =
                SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(s), None)
            {
                let _ = dialog.SetFolder(&item);
            }
        }
        if let Err(e) = dialog.Show(None) {
            if e.code().0 as u32 == 0x800704C7 {
                return Ok(if multi {
                    json!({"paths":[]})
                } else {
                    json!({"path":""})
                });
            }
            return Err(e);
        }
        let items = dialog.GetResults()?;
        let mut paths = Vec::new();
        for idx in 0..items.GetCount()? {
            let p = items.GetItemAt(idx)?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let name = String::from_utf16_lossy(p.as_wide());
            CoTaskMemFree(Some(p.0.cast()));
            paths.push(name);
        }
        Ok(if multi {
            json!({"paths":paths})
        } else {
            json!({"path":paths.first().cloned().unwrap_or_default()})
        })
    }
}

fn open_file_allowed(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "log" | "txt"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn filters_omit_incomplete_entries() {
        let values = super::filters("图片|*.jpg;*.png|全部|*.*|损坏");
        assert_eq!(values.len(), 2);
        assert_eq!(values[0].1.to_string_lossy(), "*.jpg;*.png");
    }

    #[test]
    fn open_file_only_allows_logs_and_text() {
        use std::path::Path;

        assert!(super::open_file_allowed(Path::new("app.log")));
        assert!(super::open_file_allowed(Path::new("notes.TXT")));
        assert!(!super::open_file_allowed(Path::new("setup.exe")));
        assert!(!super::open_file_allowed(Path::new("script.bat")));
        assert!(!super::open_file_allowed(Path::new("no_extension")));
    }
}
