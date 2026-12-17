//! Zephin 翻译插件的本地 OCR worker（PaddleOCR / PP-OCRv6，CPU，独立进程）。
//!
//! 协议为 JSON Lines：
//! - stdin:  `{"id": <任意 JSON>, "image_path": "<PNG/JPG 路径>"}`
//! - stdout: `{"id": ..., "ok": true, "width": W, "height": H, "lines": [{text, score, points}]}`
//!          或 `{"id": ..., "ok": false, "error": "..."}`
//! 模型加载一次后常驻；命令行 `--selftest <image>` 做一次性识别方便验收。
//!
//! 使用 Apache-2.0 的 simd-paddle-ocr-rs（纯 Rust PaddleOCR 推理，无 ONNX Runtime 依赖）。

use std::io::{BufRead, Write};
use std::path::PathBuf;

use simd_paddle_ocr_rs::{
    ExecutionTarget, OcrModelSet, RunOptions,
    cpu::CpuContext,
    image::{ImageView, PixelFormat},
};
use serde_json::{json, Value};

struct Args {
    det: PathBuf,
    rec: PathBuf,
    dict: PathBuf,
    selftest: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut det = None;
    let mut rec = None;
    let mut dict = None;
    let mut selftest = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut take = |flag: &str| -> Result<String, String> {
            it.next().ok_or_else(|| format!("{flag} 缺少参数"))
        };
        match arg.as_str() {
            "--det" => det = Some(PathBuf::from(take("--det")?)),
            "--rec" => rec = Some(PathBuf::from(take("--rec")?)),
            "--dict" => dict = Some(PathBuf::from(take("--dict")?)),
            "--selftest" => selftest = Some(PathBuf::from(take("--selftest")?)),
            "-h" | "--help" => {
                println!("Usage: ocr-worker --det <det.onnx> --rec <rec.onnx> --dict <dict.txt> [--selftest <image>]");
                std::process::exit(0);
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }
    Ok(Args {
        det: det.ok_or("缺少 --det")?,
        rec: rec.ok_or("缺少 --rec")?,
        dict: dict.ok_or("缺少 --dict")?,
        selftest,
    })
}

struct Worker {
    request: simd_paddle_ocr_rs::OcrRequest,
}

struct OcrLine {
    text: String,
    score: f32,
    points: [[f32; 2]; 4],
}

impl Worker {
    fn new(args: &Args) -> Result<Self, String> {
        let models = OcrModelSet::from_paths(&args.det, &args.rec, &args.dict, None)
            .map_err(|e| format!("加载 OCR 模型失败：{e}"))?;
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 8);
        let builder = models
            .builder()
            .execution_target(ExecutionTarget::Cpu)
            .direction_classification(false)
            .cpu_context(std::sync::Arc::new(
                CpuContext::new(threads).map_err(|e| format!("初始化 CPU 线程池失败：{e}"))?,
            ));
        let plan = builder.build().map_err(|e| format!("编译 OCR 模型失败：{e}"))?;
        let request = plan.request().map_err(|e| format!("创建 OCR 会话失败：{e}"))?;
        Ok(Self { request })
    }

    fn recognize(&mut self, image_path: &str) -> Result<(usize, usize, Vec<OcrLine>), String> {
        let img = image::open(image_path).map_err(|e| format!("读取图片失败：{e}"))?;
        let rgb = img.to_rgb8();
        let (w, h) = (rgb.width() as usize, rgb.height() as usize);
        let view = ImageView::new(rgb.as_raw(), w, h, 0, PixelFormat::Rgb24)
            .map_err(|e| format!("图片格式无效：{e}"))?;
        let result = self
            .request
            .run(view, RunOptions::default())
            .map_err(|e| format!("OCR 推理失败：{e}"))?
            .try_to_owned()
            .map_err(|e| format!("OCR 结果拷贝失败：{e}"))?;
        let mut lines = Vec::new();
        for line in result.lines {
            let text = line.text.trim().to_string();
            if text.is_empty() || !line.recognition_score.is_finite() || line.recognition_score < 0.5 {
                continue;
            }
            let mut points = line.detection.points;
            for p in &mut points {
                p[0] = p[0].clamp(0.0, w as f32);
                p[1] = p[1].clamp(0.0, h as f32);
            }
            lines.push(OcrLine {
                text,
                score: line.recognition_score,
                points,
            });
        }
        Ok((w, h, lines))
    }
}

fn lines_json(lines: &[OcrLine]) -> Value {
    Value::Array(
        lines
            .iter()
            .map(|line| {
                json!({
                    "text": line.text,
                    "score": line.score,
                    "points": line.points,
                })
            })
            .collect(),
    )
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(err) => {
            eprintln!("ocr-worker: {err}");
            std::process::exit(2);
        }
    };
    let mut worker = match Worker::new(&args) {
        Ok(w) => w,
        Err(err) => {
            eprintln!("ocr-worker: {err}");
            std::process::exit(2);
        }
    };
    if let Some(image) = args.selftest {
        let image_path = image.to_string_lossy().to_string();
        match worker.recognize(&image_path) {
            Ok((w, h, lines)) => {
                println!(
                    "{}",
                    json!({ "ok": true, "width": w, "height": h, "lines": lines_json(&lines) })
                );
                std::process::exit(0);
            }
            Err(err) => {
                println!("{}", json!({ "ok": false, "error": err }));
                std::process::exit(2);
            }
        }
    }

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(err) => {
                let _ = writeln!(
                    stdout,
                    "{}",
                    json!({ "id": Value::Null, "ok": false, "error": format!("请求不是有效 JSON：{err}") })
                );
                let _ = stdout.flush();
                continue;
            }
        };
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        if msg.get("shutdown").and_then(Value::as_bool) == Some(true) {
            let _ = writeln!(stdout, "{}", json!({ "id": id, "ok": true }));
            let _ = stdout.flush();
            break;
        }
        let Some(image_path) = msg.get("image_path").and_then(Value::as_str) else {
            let _ = writeln!(
                stdout,
                "{}",
                json!({ "id": id, "ok": false, "error": "缺少 image_path" })
            );
            let _ = stdout.flush();
            continue;
        };
        let reply = match worker.recognize(image_path) {
            Ok((w, h, lines)) => json!({
                "id": id,
                "ok": true,
                "width": w,
                "height": h,
                "lines": lines_json(&lines),
            }),
            Err(err) => json!({ "id": id, "ok": false, "error": err }),
        };
        let _ = writeln!(stdout, "{reply}");
        let _ = stdout.flush();
    }
}
