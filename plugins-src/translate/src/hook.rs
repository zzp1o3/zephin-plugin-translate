//! 划词翻译：全局低级鼠标钩子 + 选区捕获线程。
//!
//! 鼠标左键拖选后，在后台线程模拟 Ctrl+C 读取选区文字（自动快照/还原剪贴板），
//! 然后请求主进程弹出译文窗口。仅依赖 Win32 低级钩子，不需要管理员权限。

use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetClassNameW, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId,
    GetClientRect, MSG, MSLLHOOKSTRUCT, SetWindowsHookExW, UnhookWindowsHookEx,
    WH_MOUSE_LL, WM_LBUTTONDOWN, WM_LBUTTONUP, WindowFromPoint,
};

use crate::clipboard;
use crate::config::Config;

/// 最小拖动距离（平方）：8px 太容易把窗口内微调/拖拽识别为划词，提高到 24px。
const MIN_DRAG_DISTANCE_SQ: i32 = 24 * 24;

/// 按住 Ctrl/Shift/Alt/Win 时通常是在扩展选区、多选或执行其它拖动操作，不触发划词。
fn selection_modifiers_held() -> bool {
    let keys = [VK_CONTROL.0, VK_SHIFT.0, VK_MENU.0, VK_LWIN.0, VK_RWIN.0];
    unsafe {
        keys.iter()
            .any(|vk| (GetAsyncKeyState(*vk as i32) & 0x8000u16 as i16) != 0)
    }
}

/// 起点控件是否为滚动条（标准滚动条类名 ScrollBar，不区分大小写）。
fn window_is_scrollbar(hwnd: HWND) -> bool {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return false;
    }
    let name = String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase();
    name.contains("scrollbar")
}

#[derive(Debug, Clone)]
pub enum HookEvent {
    DragSelect {
        start: [i32; 2],
        end: [i32; 2],
        down_hwnd: isize,
    },
}

#[derive(Debug, Clone)]
pub struct PopupLaunch {
    pub text: String,
    pub anchor: Option<[f32; 2]>,
    pub error: Option<String>,
}

struct DownState {
    start: POINT,
    down_hwnd: isize,
}

static EVENT_TX: OnceLock<Mutex<Sender<HookEvent>>> = OnceLock::new();
static DOWN_STATE: OnceLock<Mutex<Option<DownState>>> = OnceLock::new();

fn down_state() -> &'static Mutex<Option<DownState>> {
    DOWN_STATE.get_or_init(|| Mutex::new(None))
}

unsafe extern "system" fn mouse_hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 {
        unsafe {
            let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            let pt = info.pt;
            match wparam.0 as u32 {
                WM_LBUTTONDOWN => {
                    let hwnd = WindowFromPoint(pt);
                    // 起点在滚动条上直接忽略（标题栏/非客户区在 worker 里用客户区判定过滤）
                    if !hwnd.0.is_null() && window_is_scrollbar(hwnd) {
                        if let Ok(mut guard) = down_state().lock() {
                            *guard = None;
                        }
                    } else if let Ok(mut guard) = down_state().lock() {
                        *guard = Some(DownState {
                            start: pt,
                            down_hwnd: hwnd.0 as isize,
                        });
                    }
                }
                WM_LBUTTONUP => {
                    let down = down_state().lock().ok().and_then(|mut g| g.take());
                    if let Some(down) = down {
                        let dx = pt.x - down.start.x;
                        let dy = pt.y - down.start.y;
                        // 拖动距离阈值 + 无修饰键，减少误把窗口内拖动/调整操作当成划词
                        if dx * dx + dy * dy >= MIN_DRAG_DISTANCE_SQ
                            && !selection_modifiers_held()
                        {
                            if let Some(tx) = EVENT_TX.get() {
                                if let Ok(tx) = tx.lock() {
                                    let _ = tx.send(HookEvent::DragSelect {
                                        start: [down.start.x, down.start.y],
                                        end: [pt.x, pt.y],
                                        down_hwnd: down.down_hwnd,
                                    });
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// 启动鼠标钩子线程（进程生命周期内常驻；回调只入队，不做耗时操作）。
pub fn start_mouse_hook(tx: Sender<HookEvent>) {
    if EVENT_TX.set(Mutex::new(tx)).is_err() {
        return;
    }
    std::thread::Builder::new()
        .name("zephin-translate-mouse-hook".into())
        .spawn(|| unsafe {
            let hook = match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), None, 0) {
                Ok(hook) => hook,
                Err(err) => {
                    eprintln!("划词翻译：安装鼠标钩子失败：{err}");
                    return;
                }
            };
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
            let _ = UnhookWindowsHookEx(hook);
        })
        .ok();
}

/// 当前前台窗口是否属于本插件进程（弹窗/覆盖层自身），避免自触发。
fn foreground_is_own_process() -> bool {
    let own = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .unwrap_or_else(|| PathBuf::from("plugin.exe"));
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return false;
        }
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let result = QueryFullProcessImageNameW(
            process,
            windows::Win32::System::Threading::PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = windows::Win32::Foundation::CloseHandle(process);
        if result.is_err() {
            return false;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        match std::fs::canonicalize(&path) {
            Ok(p) => p
                .to_string_lossy()
                .eq_ignore_ascii_case(&own.to_string_lossy()),
            Err(_) => path.to_lowercase().ends_with("plugin.exe"),
        }
    }
}

/// 按下点是否落在窗口客户区（排除标题栏拖动等）且不是滚动条控件。
fn down_point_in_client_area(down_hwnd: isize, start: [i32; 2]) -> bool {
    if down_hwnd == 0 {
        return false;
    }
    let hwnd = HWND(down_hwnd as *mut core::ffi::c_void);
    if window_is_scrollbar(hwnd) {
        return false;
    }
    unsafe {
        let mut pt = POINT {
            x: start[0],
            y: start[1],
        };
        let _ = ScreenToClient(hwnd, &mut pt);
        let mut rect = windows::Win32::Foundation::RECT::default();
        if GetClientRect(hwnd, &mut rect).is_err() {
            return false;
        }
        pt.x >= 0 && pt.y >= 0 && pt.x < rect.right && pt.y < rect.bottom
    }
}

/// 启动划词捕获工作线程：接收钩子事件，捕获选区文字并通知主进程弹窗。
pub fn spawn_selection_worker(
    config: Arc<Mutex<Config>>,
    popup_tx: Sender<PopupLaunch>,
) {
    let (tx, rx) = mpsc::channel::<HookEvent>();
    start_mouse_hook(tx);
    std::thread::Builder::new()
        .name("zephin-translate-selection".into())
        .spawn(move || {
            while let Ok(event) = rx.recv() {
                let HookEvent::DragSelect {
                    start,
                    end,
                    down_hwnd,
                } = event;
                let enabled = config
                    .lock()
                    .map(|c| c.selection_enabled)
                    .unwrap_or(false);
                if !enabled {
                    continue;
                }
                if foreground_is_own_process() || !down_point_in_client_area(down_hwnd, start) {
                    continue;
                }
                // 等目标应用完成 mouse up 后的选区处理
                std::thread::sleep(Duration::from_millis(70));
                if foreground_is_own_process() {
                    continue;
                }
                if let Some(text) = clipboard::capture_selected_text() {
                    let trimmed = text.trim().to_string();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let _ = popup_tx.send(PopupLaunch {
                        text: trimmed,
                        anchor: Some([end[0] as f32, end[1] as f32]),
                        error: None,
                    });
                }
            }
        })
        .ok();
}

/// 快捷键触发：直接捕获当前选区并弹窗（后台线程执行，避免阻塞 RPC 主循环）。
pub fn trigger_selection_translate(
    _config: Arc<Mutex<Config>>,
    popup_tx: Sender<PopupLaunch>,
) {
    std::thread::spawn(move || {
        if foreground_is_own_process() {
            let _ = popup_tx.send(PopupLaunch {
                text: String::new(),
                anchor: cursor_anchor(),
                error: Some("请先在其他窗口选中要翻译的文字".into()),
            });
            return;
        }
        let text = clipboard::capture_selected_text().map(|t| t.trim().to_string());
        match text {
            Some(t) if !t.is_empty() => {
                let _ = popup_tx.send(PopupLaunch {
                    text: t,
                    anchor: cursor_anchor(),
                    error: None,
                });
            }
            _ => {
                let _ = popup_tx.send(PopupLaunch {
                    text: String::new(),
                    anchor: cursor_anchor(),
                    error: Some("未检测到选中文字（请先选中文字再按快捷键）".into()),
                });
            }
        }
    });
}

fn cursor_anchor() -> Option<[f32; 2]> {
    unsafe {
        let mut pt = POINT::default();
        if windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt).is_ok() {
            Some([pt.x as f32, pt.y as f32])
        } else {
            None
        }
    }
}
