//! 静默 OCR（`screenshot_ocr_copy`）：截图框选结束后由主进程在后台线程执行
//! OCR → 文本拼装 → 原生写剪贴板，不弹任何翻译界面；
//! 任一步失败时 spawn `--toast` 子进程在框选位置附近短暂提示（不抢焦点，见 toast.rs）。

use std::path::Path;
use std::process::{Command, Stdio};

use crate::clipboard;
use crate::config::Config;
use crate::job::{self, JobSpec};
use crate::{models, ocr};

/// 由主进程 `poll_children` 调用：立即返回，OCR 在后台线程进行。
pub fn spawn(
    image_path: String,
    anchor: Option<[f32; 2]>,
    config: Config,
    shared_dir: String,
    data_dir: String,
) {
    std::thread::spawn(move || {
        let result = run(&image_path, &config, &shared_dir, &data_dir);
        // 无论成败都清理临时截图（与弹窗路径同款）
        let _ = std::fs::remove_file(&image_path);
        if let Err(err) = result {
            show_failure_toast(&err, anchor);
        }
    });
}

fn run(image_path: &str, config: &Config, shared_dir: &str, data_dir: &str) -> Result<(), String> {
    let preset = config.ocr_model_key();
    let models_paths = models::ensure_model(shared_dir, data_dir, &preset, |_, _, _| {})?;
    let worker = models::ensure_worker(shared_dir)?;
    let ocr_result = ocr::run_ocr(&worker, &models_paths, Path::new(image_path))?;
    if ocr_result.lines.is_empty() {
        return Err("未识别到文字".into());
    }
    let text = assemble_text(&ocr::group_blocks(&ocr_result.lines), config.ocr_auto_wrap);
    if text.trim().is_empty() {
        return Err("未识别到文字".into());
    }
    clipboard::write_text(&text)
}

/// 文本拼装口径与弹窗路径（popup.rs）一致：wrap 时按块换行，否则块内空白归一、块间空格。
fn assemble_text(blocks: &[ocr::OcrBlock], auto_wrap: bool) -> String {
    if auto_wrap {
        blocks
            .iter()
            .map(|b| b.text())
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        blocks
            .iter()
            .map(|b| b.text().split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// 失败提示：spawn `--toast` 子进程（与 --overlay/--popup 同款进程隔离，
/// 避免主进程跑第二个 eframe 事件循环）；启动失败静默忽略（仅丢一次提示，不影响功能）。
fn show_failure_toast(message: &str, anchor: Option<[f32; 2]>) {
    let job = JobSpec {
        kind: "toast".into(),
        text: Some(message.to_string()),
        anchor,
        image_path: None,
        data_dir: String::new(),
        shared_dir: String::new(),
        config: Config::default(),
        error: None,
        result_path: None,
    };
    let Ok(path) = job::write_job(&job) else {
        return;
    };
    let Ok(exe) = std::env::current_exe() else {
        let _ = std::fs::remove_file(&path);
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.arg("--toast")
        .env(job::JOB_ENV, &path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if cmd.spawn().is_err() {
        let _ = std::fs::remove_file(&path);
    }
}
