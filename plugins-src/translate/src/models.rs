//! OCR 模型清单、下载与校验（PP-OCRv6，来自 Snow Shot 公开的 ModelScope 资产）。

use std::io::Write as _;
use std::path::PathBuf;

use crate::http;
use crate::sha256;

#[derive(Debug, Clone, Copy)]
pub struct ModelFile {
    pub name: &'static str,
    pub size: u64,
    pub sha256: &'static str,
    pub url: &'static str,
}

const TINY_FILES: &[ModelFile] = &[
    ModelFile {
        name: "PP-OCRv6_det_tiny.onnx",
        size: 1_829_618,
        sha256: "f42c0fbd294d95eac1a550e131b277dac97462c8025fa4b6c3cec1b7894bd3d5",
        url: "https://www.modelscope.cn/models/mgchao/SnowShotOCR/resolve/master/PP-OCRv6/tiny/PP-OCRv6_det_tiny.onnx",
    },
    ModelFile {
        name: "PP-OCRv6_rec_tiny.onnx",
        size: 4_489_813,
        sha256: "e16e242de5937ad92609223f19bc2aff3727ee40b095f996907c24749bad251b",
        url: "https://www.modelscope.cn/models/mgchao/SnowShotOCR/resolve/master/PP-OCRv6/tiny/PP-OCRv6_rec_tiny.onnx",
    },
    ModelFile {
        name: "ppocrv6_tiny_dict.txt",
        size: 27_156,
        sha256: "c5cbe34ef40c29c4df07ed012bf96569cb69a2d2a01a07027e9f13cb832bd9cd",
        url: "https://www.modelscope.cn/models/mgchao/SnowShotOCR/resolve/master/PP-OCRv6/tiny/ppocrv6_tiny_dict.txt",
    },
];

const SMALL_FILES: &[ModelFile] = &[
    ModelFile {
        name: "PP-OCRv6_det_small.onnx",
        size: 9_929_594,
        sha256: "090f04abcd9d9a7498bc4ebf677e4cb9bdce1fe4197ddb7e529f1ef44e1ff94f",
        url: "https://www.modelscope.cn/models/mgchao/SnowShotOCR/resolve/master/PP-OCRv6/small/PP-OCRv6_det_small.onnx",
    },
    ModelFile {
        name: "PP-OCRv6_rec_small.onnx",
        size: 21_234_383,
        sha256: "6f327246b50388f3c176ae304bd95767ea6dc0c9ae92153ef8cbe210b3c14884",
        url: "https://www.modelscope.cn/models/mgchao/SnowShotOCR/resolve/master/PP-OCRv6/small/PP-OCRv6_rec_small.onnx",
    },
    ModelFile {
        name: "ppocrv6_dict.txt",
        size: 74_947,
        sha256: "b5f2bfe2bdd9448429e3e82b51c789775d9b42f2403d082b00662eb77e401c5d",
        url: "https://www.modelscope.cn/models/mgchao/SnowShotOCR/resolve/master/PP-OCRv6/small/ppocrv6_dict.txt",
    },
];

pub fn model_files(preset: &str) -> &'static [ModelFile] {
    match preset {
        "tiny" => TINY_FILES,
        _ => SMALL_FILES,
    }
}

pub fn model_label(preset: &str) -> &'static str {
    match preset {
        "tiny" => "PP-OCRv6 Tiny（约 6 MB）",
        _ => "PP-OCRv6 Small（约 31 MB）",
    }
}

pub fn model_dir(data_dir: &str, preset: &str) -> PathBuf {
    PathBuf::from(data_dir)
        .join("translate")
        .join("models")
        .join(match preset {
            "tiny" => "tiny",
            _ => "small",
        })
}

#[derive(Debug, Clone)]
pub struct ModelPaths {
    pub dir: PathBuf,
    pub det: PathBuf,
    pub rec: PathBuf,
    pub dict: PathBuf,
}

pub fn model_paths(data_dir: &str, preset: &str) -> ModelPaths {
    let dir = model_dir(data_dir, preset);
    let files = model_files(preset);
    ModelPaths {
        det: dir.join(files[0].name),
        rec: dir.join(files[1].name),
        dict: dir.join(files[2].name),
        dir,
    }
}

/// 快速检查模型文件是否齐全（不重新算哈希；哈希在下载与显式校验时执行）。
pub fn model_present(data_dir: &str, preset: &str) -> bool {
    let files = model_files(preset);
    let dir = model_dir(data_dir, preset);
    files.iter().all(|f| {
        std::fs::metadata(dir.join(f.name))
            .map(|m| m.len() == f.size)
            .unwrap_or(false)
    })
}

/// 现有成品文件是否与清单中的尺寸和 SHA-256 完全一致。
fn file_matches(path: &std::path::Path, file: &ModelFile) -> bool {
    std::fs::metadata(path)
        .map(|m| m.len() == file.size)
        .unwrap_or(false)
        && sha256::sha256_file(path)
            .map(|actual| actual == file.sha256)
            .unwrap_or(false)
}

/// 校验下载完成的临时文件，通过后原子替换到目标路径；
/// rename 失败时若目标位置已有校验通过的成品则复用之，任何失败分支都会清理临时文件。
fn commit_verified_temp(
    temp: &std::path::Path,
    dest: &std::path::Path,
    file: &ModelFile,
) -> Result<(), String> {
    let result = (|| -> Result<(), String> {
        let meta = std::fs::metadata(temp).map_err(|e| format!("读取下载临时文件失败：{e}"))?;
        if meta.len() != file.size {
            return Err(format!(
                "模型文件 {} 大小不符（期望 {}，实际 {}）",
                file.name, file.size, meta.len()
            ));
        }
        let actual = sha256::sha256_file(temp).map_err(|e| format!("校验模型文件失败：{e}"))?;
        if actual != file.sha256 {
            return Err(format!(
                "模型文件 {} 的 SHA-256 校验失败（期望 {}，实际 {}）",
                file.name, file.sha256, actual
            ));
        }
        match crate::ipc_lock::rename_replace(temp, dest) {
            Ok(()) => Ok(()),
            Err(rename_err) => {
                // 可能是其它进程已经放好了同名成品：校验一致就直接复用
                if file_matches(dest, file) {
                    let _ = std::fs::remove_file(temp);
                    Ok(())
                } else {
                    Err(format!("保存模型文件失败：{rename_err}"))
                }
            }
        }
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

/// 确保指定 OCR 模型可用：缺失时下载并按 SHA-256 校验。`progress(阶段文本, 已完成, 总量)`。
pub fn ensure_model<F: FnMut(&str, u64, u64)>(
    data_dir: &str,
    preset: &str,
    mut progress: F,
) -> Result<ModelPaths, String> {
    let paths = model_paths(data_dir, preset);
    std::fs::create_dir_all(&paths.dir).map_err(|e| format!("创建模型目录失败：{e}"))?;
    // 同一 preset 的并发下载串行化；即使拿锁超时，唯一临时文件 + 校验后 rename 也不会互相踩坏
    let lock_name = format!("Local\\ZephinTranslateModelLock_{}", match preset {
        "tiny" => "tiny",
        _ => "small",
    });
    let _guard = crate::ipc_lock::NamedMutex::acquire(&lock_name, 300_000);
    if _guard.is_none() {
        eprintln!("获取 OCR 模型下载锁超时，继续使用唯一临时文件下载");
    }
    let files = model_files(preset);
    for file in files {
        let dest = paths.dir.join(file.name);
        if file_matches(&dest, file) {
            progress(file.name, file.size, file.size);
            continue;
        }
        progress(&format!("下载 {}", file.name), 0, file.size);
        let (temp_path, _) = http::download_to_temp(
            file.url,
            &dest,
            |done, total| {
                let total = if total > 0 { total } else { file.size };
                progress(&format!("下载 {}", file.name), done.min(total), total);
            },
            60_000,
        )?;
        commit_verified_temp(&temp_path, &dest, file)?;
        progress(&format!("已校验 {}", file.name), file.size, file.size);
    }
    Ok(paths)
}

/// 把模型路径写到 `.verified` 标记（仅诊断用；核心校验仍以文件哈希为准）。
pub fn touch_verified_marker(data_dir: &str, preset: &str) {
    let dir = model_dir(data_dir, preset);
    let path = dir.join(".verified");
    if let Ok(mut f) = std::fs::File::create(path) {
        let _ = writeln!(f, "model={} size={}", preset, std::fs::metadata(&dir).is_ok());
    }
}

pub fn worker_path() -> Result<PathBuf, String> {
    if let Ok(path) = std::env::var("ZEPHIN_TRANSLATE_OCR_WORKER") {
        let p = PathBuf::from(path);
        if p.is_file() {
            return Ok(p);
        }
    }
    let exe = std::env::current_exe().map_err(|e| format!("获取插件路径失败：{e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "无法确定插件目录".to_string())?;
    let worker = dir.join("ocr-worker.exe");
    if worker.is_file() {
        Ok(worker)
    } else {
        Err(format!("缺少本地 OCR 引擎文件：{}", worker.display()))
    }
}

pub fn is_worker_present() -> bool {
    worker_path().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_model_file(size: u64, sha256: &'static str) -> ModelFile {
        ModelFile {
            name: "test.onnx",
            size,
            sha256,
            url: "https://example.invalid/test.onnx",
        }
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zephin-translate-models-test-{}-{}-{}",
            std::process::id(),
            tag,
            crate::ipc_lock::unique_token()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn manifests_have_three_files_and_sizes() {
        for preset in ["tiny", "small"] {
            let files = model_files(preset);
            assert_eq!(files.len(), 3);
            let total: u64 = files.iter().map(|f| f.size).sum();
            assert!(total > 1_000_000);
            assert!(files.iter().all(|f| f.sha256.len() == 64 && f.url.starts_with("https://")));
        }
    }

    #[test]
    fn commit_rejects_sha_mismatch_and_cleans_temp() {
        let dir = temp_dir("mismatch");
        let temp = dir.join("x.part");
        let dest = dir.join("x.onnx");
        std::fs::write(&temp, b"abc").unwrap();
        let wrong = test_model_file(3, "0000000000000000000000000000000000000000000000000000000000000000");
        let err = commit_verified_temp(&temp, &dest, &wrong).unwrap_err();
        assert!(err.contains("SHA-256"));
        assert!(!temp.exists());
        assert!(!dest.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn commit_moves_verified_file_into_place() {
        let dir = temp_dir("ok");
        let temp = dir.join("x.part");
        let dest = dir.join("x.onnx");
        std::fs::write(&temp, b"abc").unwrap();
        let good = test_model_file(
            3,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        );
        commit_verified_temp(&temp, &dest, &good).unwrap();
        assert!(!temp.exists());
        assert!(file_matches(&dest, &good));
        let _ = std::fs::remove_dir_all(dir);
    }
}
