//! 插件主进程与子窗口进程（弹窗 / 截图覆盖层）之间的任务描述传递。
//! 通过临时 JSON 文件 + 环境变量 `ZEPHIN_TRANSLATE_JOB` 传递，避免命令行长度与环境变量大小限制。

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::Config;

pub const JOB_ENV: &str = "ZEPHIN_TRANSLATE_JOB";
/// 复用已打开面板时，主进程把新任务写到该文件，弹窗进程监听后原地刷新内容。
pub const INBOX_ENV: &str = "ZEPHIN_TRANSLATE_INBOX";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSpec {
    /// "translate" | "test" | "download_ocr" | "ocr_text" | "overlay_translate" | "toast"
    pub kind: String,
    #[serde(default)]
    pub text: Option<String>,
    /// 截图/选区锚点（物理像素坐标，drop 位置）
    #[serde(default)]
    pub anchor: Option<[f32; 2]>,
    #[serde(default)]
    pub image_path: Option<String>,
    #[serde(default)]
    pub data_dir: String,
    /// 宿主共享资源目录（OCR 模型等）；旧版任务文件缺省时回退 `data_dir/../shared`。
    #[serde(default)]
    pub shared_dir: String,
    #[serde(default)]
    pub config: Config,
    /// 预置错误信息（如未选中文字时的提示弹窗）
    #[serde(default)]
    pub error: Option<String>,
    /// 截图选区完成后写回选区结果（图片路径 + 锚点）的文件路径，供主进程启动后续窗口
    #[serde(default)]
    pub result_path: Option<String>,
}

/// 由插件数据目录推导默认共享目录：`<data_dir>/../shared`。
pub fn default_shared_dir(data_dir: &str) -> String {
    let path = PathBuf::from(data_dir);
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            parent.join("shared").display().to_string()
        }
        _ => PathBuf::from("shared").display().to_string(),
    }
}

impl JobSpec {
    /// 子进程使用的共享目录：优先任务文件携带的值，缺失/空串时按 data_dir 推导。
    pub fn resolved_shared_dir(&self) -> String {
        if self.shared_dir.trim().is_empty() {
            default_shared_dir(&self.data_dir)
        } else {
            self.shared_dir.clone()
        }
    }
}

fn temp_dir() -> PathBuf {
    std::env::temp_dir().join("zephin-translate")
}

pub fn new_job_path() -> Result<PathBuf, String> {
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建临时目录失败：{e}"))?;
    Ok(dir.join(format!("job-{}.json", crate::ipc_lock::unique_token())))
}

/// 用 `create_new` 写任务文件，保证文件名唯一且不会覆盖已有任务；写入失败会清理残留文件。
pub fn write_job(job: &JobSpec) -> Result<PathBuf, String> {
    let bytes = serde_json::to_vec(job).map_err(|e| e.to_string())?;
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建临时目录失败：{e}"))?;
    for _ in 0..8 {
        let path = new_job_path()?;
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("创建临时任务失败：{err}")),
        };
        let write_result = file
            .write_all(&bytes)
            .and_then(|_| file.flush())
            .and_then(|_| file.sync_all());
        drop(file);
        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&path);
            return Err(format!("写入临时任务失败：{err}"));
        }
        return Ok(path);
    }
    Err("多次尝试仍未生成唯一任务文件".into())
}

pub fn read_job_from_env() -> Result<(JobSpec, Option<PathBuf>), String> {
    let path = std::env::var(JOB_ENV).map_err(|_| "缺少任务文件环境变量".to_string())?;
    let path = PathBuf::from(path);
    let bytes = std::fs::read(&path).map_err(|e| format!("读取任务文件失败：{e}"))?;
    let job: JobSpec =
        serde_json::from_slice(&bytes).map_err(|e| format!("解析任务文件失败：{e}"))?;
    Ok((job, Some(path)))
}

pub fn cleanup_job_file(path: Option<&Path>) {
    if let Some(path) = path {
        let _ = std::fs::remove_file(path);
    }
}

/// 复用弹窗面板时使用的任务投递文件路径。
pub fn new_inbox_path() -> Result<PathBuf, String> {
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建临时目录失败：{e}"))?;
    Ok(dir.join(format!("inbox-{}.json", crate::ipc_lock::unique_token())))
}

/// 原子写入投递文件：唯一临时文件 + flush/sync + 带重试 rename，避免弹窗读取到半截 JSON；
/// 失败分支清理临时文件并返回错误，不静默吞掉。
pub fn write_inbox_job(path: &Path, job: &JobSpec) -> Result<(), String> {
    let bytes = serde_json::to_vec(job).map_err(|e| e.to_string())?;
    let parent = path.parent().ok_or_else(|| "无效的投递文件路径".to_string())?;
    std::fs::create_dir_all(parent).map_err(|e| format!("创建临时目录失败：{e}"))?;
    let tmp = crate::ipc_lock::unique_temp_path_for(path, "tmp");
    let write_result = (|| -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("写入面板更新任务失败：{e}"))?;
        file.write_all(&bytes)
            .map_err(|e| format!("写入面板更新任务失败：{e}"))?;
        file.flush()
            .map_err(|e| format!("写入面板更新任务失败：{e}"))?;
        file.sync_all()
            .map_err(|e| format!("写入面板更新任务失败：{e}"))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    let mut last_err = String::new();
    for attempt in 0..3 {
        match crate::ipc_lock::rename_replace(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = format!("提交面板更新任务失败：{err}");
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(last_err)
}

/// 消费一个投递文件：先 rename 成唯一消费文件名（原子取走当前文件），读取并解析成功后才删除；
/// 解析失败则改名保存为 `.bad` 并记录错误，避免静默吞错或死循环。
fn take_inbox_file(path: &Path) -> Option<Result<JobSpec, String>> {
    if !path.is_file() {
        return None;
    }
    let consumed = crate::ipc_lock::unique_temp_path_for(path, "consume");
    if std::fs::rename(path, &consumed).is_err() {
        return None;
    }
    let bytes = match std::fs::read(&consumed) {
        Ok(bytes) => bytes,
        Err(err) => {
            // 读取失败：仅在没有新投递文件时尽量放回原位，下一轮重试
            if !path.exists() {
                let _ = std::fs::rename(&consumed, path);
            }
            let msg = format!("读取面板更新任务失败：{err}");
            eprintln!("{msg}");
            return Some(Err(msg));
        }
    };
    match serde_json::from_slice::<JobSpec>(&bytes) {
        Ok(job) => {
            let _ = std::fs::remove_file(&consumed);
            Some(Ok(job))
        }
        Err(err) => {
            let bad = consumed.with_file_name(format!(
                "{}.bad",
                consumed
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "inbox".into())
            ));
            let _ = std::fs::rename(&consumed, &bad);
            let msg = format!(
                "解析面板更新任务失败（已保存为 {}）：{err}",
                bad.display()
            );
            eprintln!("{msg}");
            Some(Err(msg))
        }
    }
}

/// 弹窗进程内启动监听线程：监听 `ZEPHIN_TRANSLATE_INBOX`，收到新任务后通过 channel 交给 UI 线程。
pub fn spawn_inbox_watcher(ctx: egui::Context) -> Option<Receiver<JobSpec>> {
    let path = std::env::var_os(INBOX_ENV).map(PathBuf::from)?;
    let (tx, rx) = mpsc::channel::<JobSpec>();
    std::thread::Builder::new()
        .name("zephin-translate-inbox".into())
        .spawn(move || loop {
            if let Some(Ok(job)) = take_inbox_file(&path) {
                if tx.send(job).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
            std::thread::sleep(Duration::from_millis(70));
        })
        .ok()?;
    Some(rx)
}

/// 截图选区完成后写回的临时结果文件路径。
pub fn new_result_path() -> Result<PathBuf, String> {
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建临时目录失败：{e}"))?;
    Ok(dir.join(format!(
        "result-{}.json",
        crate::ipc_lock::unique_token()
    )))
}

/// 把截图裁剪图保存为临时 PNG，返回路径（由调用方在 OCR 后删除）。
pub fn save_temp_png(bytes: &[u8]) -> Result<PathBuf, String> {
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建临时目录失败：{e}"))?;
    let path = dir.join(format!("ocr-{}.png", crate::ipc_lock::unique_token()));
    std::fs::write(&path, bytes).map_err(|e| format!("保存临时图片失败：{e}"))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_job(kind: &str, text: &str) -> JobSpec {
        JobSpec {
            kind: kind.to_string(),
            text: Some(text.to_string()),
            anchor: None,
            image_path: None,
            data_dir: String::new(),
            shared_dir: String::new(),
            config: Config::default(),
            error: None,
            result_path: None,
        }
    }

    #[test]
    fn write_job_creates_unique_readable_files() {
        let a = write_job(&sample_job("translate", "hello")).unwrap();
        let b = write_job(&sample_job("translate", "hello")).unwrap();
        assert_ne!(a, b);
        let (job_a, path_a) = {
            let bytes = std::fs::read(&a).unwrap();
            (serde_json::from_slice::<JobSpec>(&bytes).unwrap(), a.clone())
        };
        assert_eq!(job_a.kind, "translate");
        assert_eq!(job_a.text.as_deref(), Some("hello"));
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
        let _ = std::fs::remove_file(path_a);
    }

    #[test]
    fn inbox_take_parses_then_removes_file() {
        let dir = std::env::temp_dir().join(format!(
            "zephin-translate-inbox-test-{}",
            crate::ipc_lock::unique_token()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("inbox.json");
        write_inbox_job(&path, &sample_job("test", "one")).unwrap();
        let job = take_inbox_file(&path).unwrap().unwrap();
        assert_eq!(job.text.as_deref(), Some("one"));
        assert!(!path.exists());
        // 目录里不应残留 tmp/consume 文件
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn inbox_take_handles_corrupt_file_without_loop() {
        let dir = std::env::temp_dir().join(format!(
            "zephin-translate-inbox-bad-{}",
            crate::ipc_lock::unique_token()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("inbox.json");
        std::fs::write(&path, b"{broken").unwrap();
        assert!(take_inbox_file(&path).unwrap().is_err());
        assert!(!path.exists());
        assert!(take_inbox_file(&path).is_none());
        let bad_exists = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().ends_with(".bad"));
        assert!(bad_exists);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn inbox_write_retries_overwrite_with_valid_json() {
        let dir = std::env::temp_dir().join(format!(
            "zephin-translate-inbox-overwrite-{}",
            crate::ipc_lock::unique_token()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("inbox.json");
        write_inbox_job(&path, &sample_job("translate", "first")).unwrap();
        write_inbox_job(&path, &sample_job("translate", "second")).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let job: JobSpec = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(job.text.as_deref(), Some("second"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
