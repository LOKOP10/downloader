//! Windows 原生剪贴板轻量读写接口（低开销序列号监控 + CF_UNICODETEXT + CF_HDROP）。
use std::path::Path;

/// 返回当前系统剪贴板序列号，每次任意应用修改剪贴板时自增；零锁竞争。
#[cfg(windows)]
pub fn clipboard_sequence_number() -> u32 {
    use windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber;
    unsafe { GetClipboardSequenceNumber() }
}

#[cfg(not(windows))]
pub fn clipboard_sequence_number() -> u32 {
    0
}

/// 读取当前剪贴板中的纯文本 (`CF_UNICODETEXT`)；若剪贴板无文本则返回 `Ok(None)`，
/// 若暂时被其他进程独占锁住则返回 `Err` 供调用方下一轮重试。
#[cfg(windows)]
pub fn read_clipboard_text() -> Result<Option<String>, String> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;
    const MAX_WCHARS: usize = 4096;

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }

    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
            return Ok(None);
        }
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err("剪贴板正被其他程序占用".into());
        }
        let _guard = ClipboardGuard;

        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            return Ok(None);
        }
        let byte_size = GlobalSize(handle);
        if byte_size < 2 {
            return Ok(None);
        }
        let ptr = GlobalLock(handle) as *const u16;
        if ptr.is_null() {
            return Err("GlobalLock 失败".into());
        }

        let max_units = (byte_size / 2).min(MAX_WCHARS);
        let slice = std::slice::from_raw_parts(ptr, max_units);
        let len = slice.iter().position(|&u| u == 0).unwrap_or(max_units);
        let text = String::from_utf16_lossy(&slice[..len]);
        GlobalUnlock(handle);

        let trimmed = text.trim();
        if trimmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(text))
        }
    }
}

#[cfg(not(windows))]
pub fn read_clipboard_text() -> Result<Option<String>, String> {
    Ok(None)
}

/// 将文件放入 Windows 系统剪贴板 (`CF_HDROP`)，方便 Ctrl+V 直接粘贴视频。
#[cfg(windows)]
pub fn copy_file_to_clipboard(path: &Path) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows_sys::Win32::UI::Shell::DROPFILES;

    const CF_HDROP: u32 = 15;
    let wide: Vec<u16> = OsStr::new(path)
        .encode_wide()
        .chain([0u16, 0u16])
        .collect();
    let header_size = std::mem::size_of::<DROPFILES>();
    let total_bytes = header_size + wide.len() * 2;

    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, total_bytes);
        if hmem.is_null() {
            return Err("GlobalAlloc 失败".into());
        }
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            GlobalFree(hmem);
            return Err("GlobalLock 失败".into());
        }
        let drop_ptr = ptr as *mut DROPFILES;
        (*drop_ptr).pFiles = header_size as u32;
        (*drop_ptr).pt.x = 0;
        (*drop_ptr).pt.y = 0;
        (*drop_ptr).fNC = 0;
        (*drop_ptr).fWide = 1;
        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr.add(header_size), wide.len() * 2);
        GlobalUnlock(hmem);

        if OpenClipboard(std::ptr::null_mut()) == 0 {
            GlobalFree(hmem);
            return Err("无法打开剪贴板".into());
        }
        EmptyClipboard();
        let res = SetClipboardData(CF_HDROP, hmem);
        CloseClipboard();
        if res.is_null() {
            GlobalFree(hmem);
            return Err("SetClipboardData 失败".into());
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn copy_file_to_clipboard(_path: &Path) -> Result<(), String> {
    Ok(())
}
