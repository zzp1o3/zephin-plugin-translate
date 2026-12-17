//! 跨进程同步与临时文件辅助：
//! - `NamedMutex`：命名互斥体（进程退出自动释放），用于历史文件读改写与模型下载串行化；
//! - `unique_token` / `unique_temp_path_for`：带 pid + 纳秒 + 全局序号的文件名，避免并发踩文件；
//! - `rename_replace`：带短暂重试的原子替换 rename（Windows 上目标被短暂占用时会失败）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::core::PCWSTR;

static UNIQUE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 生成进程内唯一的字符串（pid + 纳秒时间 + 单调序号）。
pub fn unique_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}-{}", std::process::id(), nanos, seq)
}

/// 在 `path` 同目录生成唯一的临时文件路径（保留原文件名便于排查）。
pub fn unique_temp_path_for(path: &Path, ext: &str) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    parent.join(format!("{name}.{}.{ext}", unique_token()))
}

/// 带重试的 rename：Windows 上目标文件被短暂占用时 MoveFileEx 会失败。
pub fn rename_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..5 {
        match std::fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(12));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

/// 命名互斥体守卫；获取失败/超时返回 `None`，Drop 时释放并关闭句柄。
pub struct NamedMutex {
    handle: HANDLE,
    owned: bool,
}

impl NamedMutex {
    /// 尝试在 `timeout_ms` 内获取命名互斥体；进程异常退出时系统会自动释放。
    pub fn acquire(name: &str, timeout_ms: u32) -> Option<Self> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())).ok()? };
        let wait = unsafe { WaitForSingleObject(handle, timeout_ms) };
        // WAIT_OBJECT_0 = 0；WAIT_ABANDONED = 0x80（上一个持有者已退出）同样视为拿到锁
        if wait.0 == 0 || wait.0 == 0x80 {
            Some(Self {
                handle,
                owned: true,
            })
        } else {
            unsafe {
                let _ = CloseHandle(handle);
            }
            None
        }
    }
}

impl Drop for NamedMutex {
    fn drop(&mut self) {
        if self.owned {
            unsafe {
                let _ = ReleaseMutex(self.handle);
                let _ = CloseHandle(self.handle);
            }
        } else if !self.handle.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_tokens_differ() {
        let a = unique_token();
        let b = unique_token();
        assert_ne!(a, b);
    }

    #[test]
    fn unique_temp_path_stays_in_same_directory() {
        let base = Path::new("C:/tmp/data/history.json");
        let tmp = unique_temp_path_for(base, "tmp");
        assert_eq!(tmp.parent(), base.parent());
        let name = tmp.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("history.json."));
        assert!(name.ends_with(".tmp"));
    }

    #[test]
    fn named_mutex_can_be_acquired_and_released() {
        let name = format!("Local\\ZephinTranslateTestMutex_{}", unique_token());
        let guard = NamedMutex::acquire(&name, 1000);
        assert!(guard.is_some());
        drop(guard);
        let guard2 = NamedMutex::acquire(&name, 1000);
        assert!(guard2.is_some());
    }
}
