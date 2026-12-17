//! 本地 PaddleOCR worker 的客户端（一次性子进程调用）。
//!
//! 协议见 plugins-src/translate-ocr/src/main.rs：stdin 一行 JSON 请求，stdout 一行 JSON 结果。

use std::io::{BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::models::ModelPaths;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OcrLine {
    pub text: String,
    #[serde(default)]
    pub score: f32,
    pub points: [[f32; 2]; 4],
}

#[derive(Debug, Deserialize)]
struct WorkerReply {
    ok: bool,
    #[serde(default)]
    error: String,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    lines: Vec<OcrLine>,
}

#[derive(Debug, Clone)]
pub struct OcrImageResult {
    pub lines: Vec<OcrLine>,
}

/// 启动 OCR worker 识别单张图片（worker 常驻循环协议，这里发送一条请求后关闭 stdin 等待退出）。
pub fn run_ocr(worker: &Path, models: &ModelPaths, image_path: &Path) -> Result<OcrImageResult, String> {
    let image_path_str = image_path
        .to_str()
        .ok_or_else(|| "图片路径不是有效 UTF-8".to_string())?;
    let mut child = Command::new(worker)
        .arg("--det")
        .arg(&models.det)
        .arg("--rec")
        .arg(&models.rec)
        .arg("--dict")
        .arg(&models.dict)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 OCR 引擎失败：{e}"))?;

    let request = serde_json::json!({ "id": 1, "image_path": image_path_str });
    if let Some(mut stdin) = child.stdin.take() {
        let line = serde_json::to_string(&request).map_err(|e| e.to_string())?;
        let _ = stdin.write_all(line.as_bytes());
        let _ = stdin.write_all(b"\n");
        let _ = stdin.flush();
        // 关闭 stdin 让 worker 在读完后退出
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(stdout) = stdout {
            let mut reader = BufReader::new(stdout);
            let _ = reader.read_to_string(&mut text);
        }
        text
    });
    let err_handle = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(stderr) = stderr {
            let mut reader = BufReader::new(stderr);
            let _ = reader.read_to_string(&mut text);
        }
        text
    });

    let deadline = Instant::now() + Duration::from_secs(90);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("OCR 识别超时（90 秒）".into());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => {
                let _ = child.kill();
                return Err(format!("等待 OCR 引擎失败：{err}"));
            }
        }
    };
    let stdout_text = out_handle.join().unwrap_or_default();
    let stderr_text = err_handle.join().unwrap_or_default();
    let reply_line = stdout_text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| {
            let detail = stderr_text.trim();
            if detail.is_empty() {
                "OCR 引擎没有返回结果".to_string()
            } else {
                format!("OCR 引擎没有返回结果：{detail}")
            }
        })?;
    let reply: WorkerReply = serde_json::from_str(reply_line)
        .map_err(|e| format!("解析 OCR 结果失败：{e}（输出：{}）", reply_line.chars().take(160).collect::<String>()))?;
    if !reply.ok {
        let detail = if reply.error.trim().is_empty() {
            stderr_text.trim().to_string()
        } else {
            reply.error.clone()
        };
        return Err(format!("OCR 识别失败：{detail}"));
    }
    if !status.success() && reply.lines.is_empty() {
        return Err(format!(
            "OCR 引擎异常退出（{status}）：{}",
            stderr_text.trim()
        ));
    }
    let _ = (reply.width, reply.height);
    Ok(OcrImageResult { lines: reply.lines })
}

/// 把 OCR 行按空间位置分组为段落块（近似段落合并，给图片覆盖翻译使用）。
#[derive(Debug, Clone)]
pub struct OcrBlock {
    pub lines: Vec<OcrLine>,
    /// 像素坐标包围盒 [left, top, right, bottom]（裁剪图物理像素）。
    pub bounds: [f32; 4],
}

impl OcrBlock {
    pub fn text(&self) -> String {
        self.lines
            .iter()
            .map(|l| l.text.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn line_bounds(line: &OcrLine) -> [f32; 4] {
    let mut left = f32::MAX;
    let mut top = f32::MAX;
    let mut right = f32::MIN;
    let mut bottom = f32::MIN;
    for p in line.points {
        left = left.min(p[0]);
        top = top.min(p[1]);
        right = right.max(p[0]);
        bottom = bottom.max(p[1]);
    }
    [left, top, right, bottom]
}

/// 按垂直距离与水平重叠把行合并为块；并排两列不会误合并。
pub fn group_blocks(lines: &[OcrLine]) -> Vec<OcrBlock> {
    let mut items: Vec<(usize, [f32; 4])> = lines
        .iter()
        .enumerate()
        .map(|(i, line)| (i, line_bounds(line)))
        .collect();
    items.sort_by(|a, b| {
        a.1[1]
            .partial_cmp(&b.1[1])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1[0].partial_cmp(&b.1[0]).unwrap_or(std::cmp::Ordering::Equal))
    });

    let mut blocks: Vec<OcrBlock> = Vec::new();
    for (idx, b) in items {
        let h = (b[3] - b[1]).max(1.0);
        let w = (b[2] - b[0]).max(1.0);
        let mut merged = false;
        for block in blocks.iter_mut().rev() {
            let bb = block.bounds;
            let last = block
                .lines
                .last()
                .map(line_bounds)
                .unwrap_or(bb);
            let last_h = (last[3] - last[1]).max(1.0);
            let last_w = (last[2] - last[0]).max(1.0);
            let line_h = h.min(last_h);
            // 垂直：只接受「下一行」（当前行顶部接近上一行底部；同一行的并排框不合并）
            let vertical_gap = b[1] - last[3];
            if vertical_gap < -line_h * 0.25 || vertical_gap > line_h * 0.9 {
                continue;
            }
            // 水平：与上一行有足够重叠（按较窄行算，避免块右扩后吞掉右侧同排文本），
            // 或左边界基本对齐（多行段落）。
            let overlap = (b[2].min(last[2]) - b[0].max(last[0])).max(0.0);
            let overlap_ratio = overlap / w.min(last_w).max(1.0);
            if overlap_ratio >= 0.5 || (b[0] - bb[0]).abs() <= line_h * 0.8 {
                block.lines.push(lines[idx].clone());
                block.bounds = [
                    bb[0].min(b[0]),
                    bb[1].min(b[1]),
                    bb[2].max(b[2]),
                    bb[3].max(b[3]),
                ];
                merged = true;
                break;
            }
        }
        if !merged {
            blocks.push(OcrBlock {
                lines: vec![lines[idx].clone()],
                bounds: b,
            });
        }
    }
    for block in &mut blocks {
        block.lines.sort_by(|a, b| {
            let ab = line_bounds(a);
            let bb = line_bounds(b);
            ab[1]
                .partial_cmp(&bb[1])
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| ab[0].partial_cmp(&bb[0]).unwrap_or(std::cmp::Ordering::Equal))
        });
    }
    blocks.sort_by(|a, b| {
        a.bounds[1]
            .partial_cmp(&b.bounds[1])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.bounds[0].partial_cmp(&b.bounds[0]).unwrap_or(std::cmp::Ordering::Equal))
    });
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, l: f32, t: f32, r: f32, b: f32) -> OcrLine {
        OcrLine {
            text: text.into(),
            score: 0.99,
            points: [[l, t], [r, t], [r, b], [l, b]],
        }
    }

    #[test]
    fn groups_paragraphs_and_keeps_columns_separate() {
        let lines = vec![
            line("Hello", 10.0, 10.0, 90.0, 26.0),
            line("world", 10.0, 30.0, 88.0, 46.0),
            line("Right", 300.0, 12.0, 380.0, 28.0),
            line("Bottom", 10.0, 120.0, 100.0, 136.0),
        ];
        let blocks = group_blocks(&lines);
        assert_eq!(blocks.len(), 3);
        let first = blocks.iter().find(|b| b.text().contains("Hello")).unwrap();
        assert_eq!(first.text(), "Hello\nworld");
        assert!(blocks.iter().any(|b| b.text() == "Right"));
        assert!(blocks.iter().any(|b| b.text() == "Bottom"));
    }

    #[test]
    fn same_row_adjacent_boxes_stay_separate() {
        let lines = vec![
            line("Hello", 30.0, 40.0, 469.0, 103.0),
            line("今天天气很好，", 32.0, 130.0, 325.0, 193.0),
            line("我们去公园散步。", 342.0, 130.0, 677.0, 193.0),
        ];
        let blocks = group_blocks(&lines);
        // 同一行左右两块不能被合并成跨列大框
        assert!(blocks.len() >= 2);
        let last = blocks.iter().find(|b| b.text().contains("公园")).unwrap();
        assert!(last.bounds[0] >= 340.0, "右侧文本块 bounds 不应向左扩");
    }
}
