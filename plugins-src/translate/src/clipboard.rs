//! 剪贴板快照/还原、文本读写与「复制选中文字」捕获。
//!
//! 划词翻译需要临时模拟 Ctrl+C：先快照用户剪贴板里的所有 HGLOBAL 格式（文本/图片/文件/HTML 等），
//! 读取选区文本后再还原，避免破坏用户原有剪贴板内容。

use windows::Win32::Foundation::{HANDLE, HGLOBAL, GlobalFree};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardSequenceNumber, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, KEYEVENTF_KEYUP, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, keybd_event,
};
use windows::core::w;

const CF_TEXT: u32 = 1;
const CF_OEMTEXT: u32 = 7;
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_LOCALE: u32 = 16;
const CF_DIBV5: u32 = 17;

fn open_clipboard() -> bool {
    for _ in 0..20 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(8));
    }
    false
}

#[derive(Debug, Clone, Default)]
pub struct ClipboardSnapshot {
    formats: Vec<(u32, Vec<u8>)>,
    /// 是否成功打开过剪贴板并完成快照（OpenClipboard 失败时为 false）
    had_any: bool,
    /// 快照是否完整可信；只有有效快照才允许还原/清空剪贴板
    valid: bool,
}

impl ClipboardSnapshot {
    #[cfg(test)]
    fn is_valid(&self) -> bool {
        self.valid
    }
}

/// 仅快照纯 HGLOBAL 数据格式的白名单（跳过 CF_BITMAP 等 GDI 句柄，也避免触碰任意注册格式触发按需渲染）。
fn is_snapshot_format(format: u32, html_format: u32, png_format: u32) -> bool {
    matches!(
        format,
        CF_TEXT | CF_UNICODETEXT | CF_OEMTEXT | CF_LOCALE | CF_DIB | CF_DIBV5 | CF_HDROP
    ) || (html_format != 0 && format == html_format)
        || (png_format != 0 && format == png_format)
}

/// 只有快照有效、且当前剪贴板序列号仍等于我们本次 Ctrl+C 观测到的序列号时才允许还原。
fn should_restore(snap: &ClipboardSnapshot, current_seq: u32, expected_seq: Option<u32>) -> bool {
    snap.valid && expected_seq.is_some_and(|s| s == current_seq)
}

/// 快照剪贴板中白名单内可作为 HGLOBAL 拷贝的格式；读取尽量快并立即释放剪贴板锁。
pub fn snapshot() -> ClipboardSnapshot {
    let mut snap = ClipboardSnapshot::default();
    if !open_clipboard() {
        // 拿不到剪贴板时保持 invalid + had_any=false：后续 restore 绝不能清空用户剪贴板
        return snap;
    }
    let html_format = unsafe { RegisterClipboardFormatW(w!("HTML Format")) };
    let png_format = unsafe { RegisterClipboardFormatW(w!("PNG")) };
    unsafe {
        snap.valid = true;
        snap.had_any = true;
        let mut format = 0u32;
        loop {
            format = EnumClipboardFormats(format);
            if format == 0 {
                break;
            }
            if !is_snapshot_format(format, html_format, png_format) {
                continue;
            }
            let Ok(handle) = GetClipboardData(format) else {
                continue;
            };
            if handle.0.is_null() {
                continue;
            }
            let hglobal = HGLOBAL(handle.0);
            let size = GlobalSize(hglobal);
            if size == 0 || size > 64 * 1024 * 1024 {
                continue;
            }
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                continue;
            }
            let data = std::slice::from_raw_parts(ptr as *const u8, size).to_vec();
            let _ = GlobalUnlock(hglobal);
            snap.formats.push((format, data));
        }
        let _ = CloseClipboard();
    }
    snap
}

/// 还原快照到剪贴板。仅当快照有效且当前剪贴板仍是我们这次 Ctrl+C 写入的内容（序列号一致）时执行；
/// 否则直接放弃，避免覆盖用户在捕获期间新复制的内容。
pub fn restore(snap: &ClipboardSnapshot, expected_seq: Option<u32>) {
    if !snap.valid {
        return;
    }
    let Some(_) = expected_seq else {
        return;
    };
    if !open_clipboard() {
        return;
    }
    unsafe {
        let current_seq = GetClipboardSequenceNumber();
        if !should_restore(snap, current_seq, expected_seq) {
            let _ = CloseClipboard();
            return;
        }
        let _ = EmptyClipboard();
        if snap.had_any {
            for (format, data) in &snap.formats {
                let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, data.len().max(1)) else {
                    continue;
                };
                let ptr = GlobalLock(hmem);
                if ptr.is_null() {
                    let _ = GlobalFree(Some(hmem));
                    continue;
                }
                std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
                let _ = GlobalUnlock(hmem);
                if SetClipboardData(*format, Some(HANDLE(hmem.0))).is_err() {
                    let _ = GlobalFree(Some(hmem));
                }
            }
        }
        let _ = CloseClipboard();
    }
}

pub fn read_text() -> Option<String> {
    if !open_clipboard() {
        return None;
    }
    let mut result: Option<String> = None;
    unsafe {
        if let Ok(handle) = GetClipboardData(CF_UNICODETEXT) {
            if !handle.0.is_null() {
                let hglobal = HGLOBAL(handle.0);
                let ptr = GlobalLock(hglobal);
                if !ptr.is_null() {
                    let size = GlobalSize(hglobal) / 2;
                    let slice = std::slice::from_raw_parts(ptr as *const u16, size);
                    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                    result = Some(String::from_utf16_lossy(&slice[..end]));
                    let _ = GlobalUnlock(hglobal);
                }
            }
        }
        let _ = CloseClipboard();
    }
    result
}

pub fn write_text(text: &str) -> Result<(), String> {
    if !open_clipboard() {
        return Err("无法打开剪贴板（可能被其他程序占用）".into());
    }
    let result = unsafe {
        EmptyClipboard().map_err(|e| format!("清空剪贴板失败：{e}"))?;
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = wide.len() * 2;
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes).map_err(|e| format!("分配剪贴板内存失败：{e}"))?;
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            return Err("锁定剪贴板内存失败".into());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, bytes);
        let _ = GlobalUnlock(hmem);
        if SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))).is_err() {
            let _ = GlobalFree(Some(hmem));
            return Err("写入剪贴板失败".into());
        }
        Ok(())
    };
    unsafe {
        let _ = CloseClipboard();
    }
    result
}

fn send_ctrl_c() {
    unsafe {
        keybd_event(VK_CONTROL.0 as u8, 0, windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS(0), 0);
        std::thread::sleep(std::time::Duration::from_millis(18));
        keybd_event(b'C', 0, windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS(0), 0);
        std::thread::sleep(std::time::Duration::from_millis(28));
        keybd_event(b'C', 0, KEYEVENTF_KEYUP, 0);
        std::thread::sleep(std::time::Duration::from_millis(18));
        keybd_event(VK_CONTROL.0 as u8, 0, KEYEVENTF_KEYUP, 0);
    }
}

/// 热键触发时用户可能还按着 Alt/Ctrl/Win；等一下修饰键松开再发 Ctrl+C，
/// 否则组合键会变成 Ctrl+Alt+C 之类导致目标程序不复制。
fn wait_modifiers_released(max_wait: std::time::Duration) {
    let keys = [VK_CONTROL.0, VK_MENU.0, VK_LWIN.0, VK_RWIN.0];
    let start = std::time::Instant::now();
    loop {
        let held = unsafe {
            keys.iter()
                .any(|k| (GetAsyncKeyState(*k as i32) & 0x8000u16 as i16) != 0)
        };
        if !held || start.elapsed() >= max_wait {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(12));
    }
}

/// 模拟 Ctrl+C 读取当前选中文字；无论成功与否都会还原原剪贴板。
pub fn capture_selected_text() -> Option<String> {
    wait_modifiers_released(std::time::Duration::from_millis(900));
    std::thread::sleep(std::time::Duration::from_millis(35));
    let snapshot = snapshot();
    let mut captured: Option<String> = None;
    // 记录本次 Ctrl+C 写入后观测到的剪贴板序列号；只有当前序列号仍等于它才还原
    let mut observed_seq: Option<u32> = None;
    for attempt in 0..2 {
        let before_seq = unsafe { GetClipboardSequenceNumber() };
        send_ctrl_c();
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_millis(if attempt == 0 { 380 } else { 520 });
        loop {
            std::thread::sleep(std::time::Duration::from_millis(15));
            let seq = unsafe { GetClipboardSequenceNumber() };
            if seq != before_seq {
                observed_seq = Some(seq);
                if let Some(text) = read_text() {
                    if !text.trim().is_empty() {
                        captured = Some(text);
                        break;
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
        }
        if captured.is_some() {
            break;
        }
        // 第一次可能落在用户松键/目标窗口未就绪的瞬间，短暂停顿后重试一次
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
    restore(&snapshot, observed_seq);
    captured
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_snapshot_never_restores() {
        let snap = ClipboardSnapshot::default();
        assert!(!snap.is_valid());
        assert!(!snap.had_any);
        assert!(!should_restore(&snap, 7, Some(7)));
    }

    #[test]
    fn restore_requires_matching_sequence_number() {
        let snap = ClipboardSnapshot {
            formats: Vec::new(),
            had_any: true,
            valid: true,
        };
        assert!(snap.is_valid());
        assert!(should_restore(&snap, 12, Some(12)));
        assert!(!should_restore(&snap, 13, Some(12)));
        assert!(!should_restore(&snap, 12, None));
    }

    #[test]
    fn snapshot_format_whitelist_skips_gdi_handles() {
        let html = 0xC001u32;
        let png = 0xC002u32;
        assert!(is_snapshot_format(CF_UNICODETEXT, html, png));
        assert!(is_snapshot_format(CF_DIB, html, png));
        assert!(is_snapshot_format(CF_DIBV5, html, png));
        assert!(is_snapshot_format(CF_HDROP, html, png));
        assert!(is_snapshot_format(html, html, png));
        assert!(is_snapshot_format(png, html, png));
        assert!(!is_snapshot_format(2, html, png)); // CF_BITMAP
        assert!(!is_snapshot_format(0xC003, html, png)); // 未在白名单的注册格式
    }
}

