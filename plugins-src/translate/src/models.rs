//! OCR 模型清单与下载：薄封装宿主共享资源模块 `zephin_core::ocr_assets`。
//!
//! 新模型存放在宿主共享目录 `<shared_dir>/assets/ocr-models/<preset>`；
//! 旧数据仍兼容读取 `<data_dir>/translate/models/<preset>` 并自动迁移。

use std::io::Write as _;
use std::path::{Path, PathBuf};

#[allow(unused_imports)] // 保留原有公开类型供后续调用方使用
pub use zephin_core::ocr_assets::{ModelFile, ModelPaths, model_files, model_label};

/// 共享目录下的模型目录（保留旧函数名，参数语义改为 shared_dir）。
pub fn model_dir(shared_dir: &str, preset: &str) -> PathBuf {
    zephin_core::ocr_assets::model_dir(Path::new(shared_dir), preset)
}

/// 共享目录下某个 preset 的三个模型文件路径。
pub fn model_paths(shared_dir: &str, preset: &str) -> ModelPaths {
    let dir = model_dir(shared_dir, preset);
    let files = model_files(preset);
    ModelPaths {
        det: dir.join(files[0].name),
        rec: dir.join(files[1].name),
        dict: dir.join(files[2].name),
        dir,
    }
}

/// 快速检查模型是否就绪（新共享目录优先，回退旧 `data_dir/translate/models`）。
pub fn model_present(shared_dir: &str, legacy_data_dir: &str, preset: &str) -> bool {
    zephin_core::ocr_assets::find_ready(
        Path::new(shared_dir),
        Some(Path::new(legacy_data_dir)),
        preset,
    )
    .is_some()
}

/// 确保指定 OCR 模型可用：缺失时下载并按 SHA-256 校验。`progress(阶段文本, 已完成, 总量)`。
pub fn ensure_model<F: FnMut(&str, u64, u64)>(
    shared_dir: &str,
    legacy_data_dir: &str,
    preset: &str,
    progress: F,
) -> Result<ModelPaths, String> {
    zephin_core::ocr_assets::ensure_model(
        Path::new(shared_dir),
        Some(Path::new(legacy_data_dir)),
        preset,
        progress,
    )
}

/// 把模型路径写到 `.verified` 标记（仅诊断用；核心校验仍以文件哈希为准）。
pub fn touch_verified_marker(shared_dir: &str, preset: &str) {
    let dir = model_dir(shared_dir, preset);
    let path = dir.join(".verified");
    if let Ok(mut f) = std::fs::File::create(path) {
        let _ = writeln!(f, "model={} size={}", preset, std::fs::metadata(&dir).is_ok());
    }
}

/// 插件自身所在目录（旧版把 ocr-worker.exe 与 plugin.exe 放在一起，保留兼容）。
fn exe_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("获取插件路径失败：{e}"))?;
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "无法确定插件目录".to_string())
}

/// 查找可用的 OCR worker：优先共享目录 `<shared_dir>/runtimes/ocr-worker/ocr-worker.exe`，
/// 回退环境变量与旧版插件目录；不触发下载。
pub fn worker_path(shared_dir: &str) -> Result<PathBuf, String> {
    let dir = exe_dir()?;
    zephin_core::ocr_assets::find_worker(Path::new(shared_dir), &[dir.as_path()]).ok_or_else(|| {
        format!(
            "缺少本地 OCR 引擎：共享目录 {} 与插件目录 {} 均未找到 ocr-worker.exe",
            zephin_core::ocr_assets::worker_dir(Path::new(shared_dir)).display(),
            dir.display()
        )
    })
}

pub fn is_worker_present(shared_dir: &str) -> bool {
    worker_path(shared_dir).is_ok()
}

/// 确保 OCR worker 可用：找不到时自动下载共享 worker 到
/// `<shared_dir>/runtimes/ocr-worker/ocr-worker.exe`（在调用方 OCR 线程内执行）。
pub fn ensure_worker(shared_dir: &str) -> Result<PathBuf, String> {
    let dir = exe_dir()?;
    zephin_core::ocr_assets::ensure_worker(Path::new(shared_dir), &[dir.as_path()], |_, _, _| {})
        .map_err(|e| format!("本地 OCR 引擎缺失，自动下载失败：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests_have_three_files_and_sizes() {
        for preset in ["tiny", "small"] {
            let files = model_files(preset);
            assert_eq!(files.len(), 3);
            let total: u64 = files.iter().map(|f| f.size).sum();
            assert!(total > 1_000_000);
            assert!(
                files
                    .iter()
                    .all(|f| f.sha256.len() == 64 && f.url.starts_with("https://"))
            );
        }
    }

    #[test]
    fn model_paths_use_shared_dir() {
        let paths = model_paths("shared-root", "tiny");
        assert_eq!(
            paths.dir,
            Path::new("shared-root").join("assets").join("ocr-models").join("tiny")
        );
        assert_eq!(paths.det.file_name().unwrap(), "PP-OCRv6_det_tiny.onnx");
        assert_eq!(paths.rec.file_name().unwrap(), "PP-OCRv6_rec_tiny.onnx");
        assert_eq!(paths.dict.file_name().unwrap(), "ppocrv6_tiny_dict.txt");
    }
}
