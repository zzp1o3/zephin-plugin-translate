//! 截图选区覆盖层：
//! - `overlay_translate`（截图翻译）：冻结当前显示器画面 → 框选 → OCR → 翻译 →
//!   把译文直接覆盖在截图上（保持原截图可见，便于与原文对照），底部工具条可切换服务/重译/显示原文。
//! - `ocr_text`（截图 OCR 翻译）：冻结当前画面 → 框选 → 裁剪保存并退出覆盖层，
//!   由主进程拉起译文弹窗显示原文与译文（可切换服务、重新翻译）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, RichText, Stroke, StrokeKind,
    TextureHandle, Vec2, ViewportCommand,
};
use image::RgbaImage;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, SetForegroundWindow, ShowWindow, SW_HIDE, SW_SHOW,
};
use zephin_ui::theme::{apply_theme, install_fonts, palette};

use crate::action_ui::ActionButton;
use crate::config::{provider_label, Config};
use crate::host_theme::ThemeSync;
use crate::job::{self, JobSpec, cleanup_job_file, read_job_from_env};
use crate::models;
use crate::ocr::{self, OcrBlock};
use crate::translate;

#[derive(Clone)]
struct BlockOut {
    bounds: [f32; 4],
    source: String,
    translated: Option<String>,
    failed: bool,
}

enum ProcessOutput {
    Overlay {
        blocks: Vec<BlockOut>,
        crop: RgbaImage,
    },
    Retranslated(Vec<BlockOut>),
}

/// 一次截图批量翻译的总时长上限：超过后剩余文本块直接标记超时，避免 30 块 × 兜底链拖成十几分钟。
const TRANSLATE_BATCH_TIMEOUT_SECS: u64 = 45;

enum Phase {
    Selecting,
    Processing,
    OverlayResult,
}

struct OverlayApp {
    mode: String,
    cfg: Config,
    data_dir: String,
    /// 宿主共享资源目录（OCR 模型），与 data_dir 分离
    shared_dir: String,
    origin: (i32, i32),
    result_path: Option<String>,
    image: RgbaImage,
    tex: TextureHandle,
    scale: f32,
    logical_size: Vec2,
    selection: Option<Rect>,
    drag_start: Option<Pos2>,
    phase: Phase,
    status: Arc<Mutex<String>>,
    rx: Option<Receiver<Result<ProcessOutput, String>>>,
    overlay_blocks: Vec<BlockOut>,
    crop_raw: Option<RgbaImage>,
    show_original: bool,
    zoom: f32,
    theme_sync: ThemeSync,
    error: Option<String>,
    copied: bool,
    started: std::time::Instant,
    shown: bool,
    /// 显示后的帧计数：第 2 次 ui（首帧已 swap）再取消 cloak
    reveal_frames: u8,
    cancelled: bool,
    hwnd_cache: isize,
    focus_until: Option<Instant>,
    /// 当前批量翻译任务的取消标志（关闭窗口/重新框选/重新翻译时置位）
    cancel: Arc<AtomicBool>,
    /// 复制译文失败提示
    copy_failed: Option<String>,
}

/// DWM cloak：cloak=true 时 DWM 不合成该窗口（对用户不可见但仍可被 winit/输入正常管理）。
/// 用于首帧内容就绪前把窗口藏起来（与截图插件同一套防闪方案）。
fn set_cloak(hwnd: isize, cloak: bool) {
    if hwnd == 0 {
        return;
    }
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK};
    unsafe {
        let v: i32 = if cloak { 1 } else { 0 };
        let _ = DwmSetWindowAttribute(
            HWND(hwnd as *mut core::ffi::c_void),
            DWMWA_CLOAK,
            &v as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

fn global_escape_pressed() -> bool {
    unsafe { (GetAsyncKeyState(0x1B) & 0x8000u16 as i16) != 0 }
}

fn escape_pressed(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.key_pressed(egui::Key::Escape)) || global_escape_pressed()
}

fn capture_monitor_under_cursor() -> Result<((i32, i32), f32, RgbaImage), String> {
    // 优先走 WGC（合成器拷贝，不阻塞 DWM，避免 GDI 桌面 BitBlt 让整屏卡一下）
    if let Ok(cap) = zephin_capture::capture_monitor_under_cursor() {
        if let Some(image) = RgbaImage::from_raw(cap.width, cap.height, cap.rgba) {
            if image.width() > 0 && image.height() > 0 {
                return Ok((cap.origin, cap.scale.max(0.25), image));
            }
        }
    }
    // 回退：旧 xcap/GDI 路径（Windows 10 等不支持关闭捕获边框的场景）
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let monitor = match xcap::Monitor::from_point(pt.x, pt.y) {
        Ok(m) => m,
        Err(_) => {
            let mut all = xcap::Monitor::all().map_err(|e| format!("枚举显示器失败: {e}"))?;
            if all.is_empty() {
                return Err("没有可用显示器".into());
            }
            all.remove(0)
        }
    };
    let origin = (monitor.x().unwrap_or(0), monitor.y().unwrap_or(0));
    let scale = monitor.scale_factor().unwrap_or(1.0).max(0.25);
    let image = monitor.capture_image().map_err(|e| format!("抓屏失败: {e}"))?;
    if image.width() == 0 || image.height() == 0 {
        return Err("抓屏结果为空".into());
    }
    Ok((origin, scale, image))
}

fn crop_region(image: &RgbaImage, selection: Rect, scale: f32) -> Option<RgbaImage> {
    let w = image.width() as f32;
    let h = image.height() as f32;
    let x0 = (selection.min.x * scale).floor().clamp(0.0, w);
    let y0 = (selection.min.y * scale).floor().clamp(0.0, h);
    let x1 = (selection.max.x * scale).ceil().clamp(0.0, w);
    let y1 = (selection.max.y * scale).ceil().clamp(0.0, h);
    let (x0, y0, x1, y1) = (x0 as u32, y0 as u32, x1 as u32, y1 as u32);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(image::imageops::crop_imm(image, x0, y0, x1 - x0, y1 - y0).to_image())
}

fn encode_crop_png(crop: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut png_bytes = Vec::new();
    {
        let mut cursor = std::io::Cursor::new(&mut png_bytes);
        use image::ImageEncoder as _;
        let encoder = image::codecs::png::PngEncoder::new(&mut cursor);
        encoder
            .write_image(
                crop.as_raw(),
                crop.width(),
                crop.height(),
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|e| format!("编码临时图片失败：{e}"))?;
    }
    Ok(png_bytes)
}

/// 文本块去重：相同文本只发给翻译服务一次，返回（去重后的文本列表，每个块对应的去重下标）。
fn dedupe_sources(sources: &[([f32; 4], String)]) -> (Vec<String>, Vec<Option<usize>>) {
    let mut unique: Vec<String> = Vec::new();
    let mut mapped: Vec<Option<usize>> = Vec::with_capacity(sources.len());
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (_, source) in sources {
        let trimmed = source.trim();
        if trimmed.is_empty() {
            mapped.push(None);
            continue;
        }
        let idx = match seen.get(trimmed) {
            Some(&idx) => idx,
            None => {
                let key = trimmed.to_string();
                let idx = unique.len();
                unique.push(key.clone());
                seen.insert(key, idx);
                idx
            }
        };
        mapped.push(Some(idx));
    }
    (unique, mapped)
}

/// 把文本块列表并发翻译（最多 4 线程、相同文本去重、带共享失败探测与总超时/取消）。
/// 状态写入 `status` 并触发重绘。
fn translate_blocks(
    cfg: &Config,
    sources: Vec<([f32; 4], String)>,
    status: Option<&Arc<Mutex<String>>>,
    ctx: Option<&egui::Context>,
    cancel: &Arc<AtomicBool>,
) -> Vec<BlockOut> {
    let total = sources.len();
    let mut outputs: Vec<BlockOut> = sources
        .iter()
        .map(|(bounds, source)| BlockOut {
            bounds: *bounds,
            source: source.clone(),
            translated: None,
            failed: false,
        })
        .collect();
    if total == 0 {
        return outputs;
    }
    let (unique_sources, block_to_unique) = dedupe_sources(&sources);
    let unique_total = unique_sources.len();
    if unique_total == 0 {
        return outputs;
    }
    let set_status = |text: String| {
        if let Some(s) = status {
            if let Ok(mut g) = s.lock() {
                *g = text;
            }
        }
        if let Some(c) = ctx {
            c.request_repaint();
        }
    };
    set_status(format!("正在翻译 0/{unique_total}…"));
    let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let shared = Arc::new(unique_sources);
    let session = Arc::new(crate::providers::FallbackSession::new());
    let deadline = Instant::now() + Duration::from_secs(TRANSLATE_BATCH_TIMEOUT_SECS);
    let per_thread = 4usize.min(unique_total);
    let mut queues: Vec<Vec<usize>> = vec![Vec::new(); per_thread.max(1)];
    let queue_count = queues.len();
    for idx in 0..unique_total {
        queues[idx % queue_count].push(idx);
    }
    let results: Arc<Mutex<Vec<Option<(Option<String>, bool)>>>> =
        Arc::new(Mutex::new(vec![None; unique_total]));
    let mut handles = Vec::new();
    for queue in queues {
        let cfg = cfg.clone();
        let shared = shared.clone();
        let results = results.clone();
        let completed = completed.clone();
        let session = session.clone();
        let cancel_flag = cancel.clone();
        let status_thread = status.cloned();
        let ctx_thread = ctx.cloned();
        handles.push(std::thread::spawn(move || {
            for idx in queue {
                if cancel_flag.load(Ordering::SeqCst) {
                    // 已取消：剩余块不再请求，保持未翻译状态（窗口即将关闭/结果将被丢弃）
                    break;
                }
                let outcome = if Instant::now() >= deadline {
                    (Some("[翻译超时]".to_string()), true)
                } else {
                    let source = &shared[idx];
                    let opts = crate::providers::TranslateOptions {
                        session: Some(session.as_ref()),
                        cancel: Some(cancel_flag.as_ref()),
                        deadline: Some(deadline),
                    };
                    match translate::translate_text_opts(&cfg, source, &opts) {
                        Ok(outcome) => match outcome.translated {
                            Some(text) => (Some(text), false),
                            // 已是目标语言（跳过）：保留原文，不做覆盖
                            None => (None, false),
                        },
                        Err(err) if err == "已取消翻译" => (None, true),
                        Err(err) => (Some(format!("[翻译失败] {err}")), true),
                    }
                };
                if let Ok(mut g) = results.lock() {
                    g[idx] = Some(outcome);
                }
                let done = completed.fetch_add(1, Ordering::SeqCst) + 1;
                if let Some(s) = &status_thread {
                    if let Ok(mut g) = s.lock() {
                        *g = format!("正在翻译 {done}/{unique_total}…");
                    }
                }
                if let Some(c) = &ctx_thread {
                    c.request_repaint();
                }
            }
        }));
    }
    for handle in handles {
        let _ = handle.join();
    }
    let results = results.lock().map(|g| g.clone()).unwrap_or_default();
    for (i, slot) in block_to_unique.into_iter().enumerate() {
        let Some(idx) = slot else { continue };
        if let Some((translated, failed)) = results.get(idx).cloned().flatten() {
            if let Some(out) = outputs.get_mut(i) {
                out.translated = translated;
                out.failed = failed;
            }
        }
    }
    outputs
}

fn start_processing(
    cfg: Config,
    shared_dir: String,
    data_dir: String,
    crop: RgbaImage,
    ctx: egui::Context,
    cancel: Arc<AtomicBool>,
) -> Result<(Receiver<Result<ProcessOutput, String>>, Arc<Mutex<String>>), String> {
    let crop_for_thread = crop.clone();
    let status = Arc::new(Mutex::new("正在准备 OCR 模型…".to_string()));
    let status_thread = status.clone();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let set_status = |text: String| {
            if let Ok(mut g) = status_thread.lock() {
                *g = text;
            }
            ctx.request_repaint();
        };
        let mut png_cleanup: Option<std::path::PathBuf> = None;
        // PNG 编码与临时文件写入也放到工作线程，避免框选松手瞬间卡住 UI
        let result = (|| -> Result<ProcessOutput, String> {
            if cancel.load(Ordering::SeqCst) {
                return Err("已取消".into());
            }
            let png_bytes = encode_crop_png(&crop)?;
            let png_path = job::save_temp_png(&png_bytes)?;
            png_cleanup = Some(png_path.clone());
            let preset = cfg.ocr_model_key();
            let models_paths = models::ensure_model(&shared_dir, &data_dir, preset, |label, done, total| {
                let text = if total > 0 {
                    format!("{} · {:.0}%", label, done as f32 / total as f32 * 100.0)
                } else {
                    label.to_string()
                };
                if let Ok(mut g) = status_thread.lock() {
                    *g = text;
                }
                ctx.request_repaint();
            })?;
            let worker = models::ensure_worker(&shared_dir)?;
            set_status("正在识别文字…".into());
            let result = ocr::run_ocr(&worker, &models_paths, &png_path)?;
            if result.lines.is_empty() {
                return Err("未识别到文字".into());
            }
            let blocks: Vec<OcrBlock> = ocr::group_blocks(&result.lines);
            let sources: Vec<([f32; 4], String)> =
                blocks.iter().map(|b| (b.bounds, b.text())).collect();
            let blocks =
                translate_blocks(&cfg, sources, Some(&status_thread), Some(&ctx), &cancel);
            Ok(ProcessOutput::Overlay {
                blocks,
                crop: crop_for_thread,
            })
        })();
        if let Some(path) = png_cleanup {
            let _ = std::fs::remove_file(path);
        }
        let _ = tx.send(result);
        ctx.request_repaint();
    });
    Ok((rx, status))
}

fn sample_bg_color(crop: &RgbaImage, bounds: [f32; 4]) -> Color32 {
    // 在块边界附近取 8 个采样点，按通道取中位数，避免文字笔画拉偏背景色
    let w = crop.width() as i32;
    let h = crop.height() as i32;
    let x0 = bounds[0].floor() as i32;
    let y0 = bounds[1].floor() as i32;
    let x1 = bounds[2].ceil() as i32;
    let y1 = bounds[3].ceil() as i32;
    let cx = (x0 + x1) / 2;
    let cy = (y0 + y1) / 2;
    let pts = [
        (x0 - 2, y0 - 2),
        (cx, y0 - 2),
        (x1 + 2, y0 - 2),
        (x0 - 2, cy),
        (x1 + 2, cy),
        (x0 - 2, y1 + 2),
        (cx, y1 + 2),
        (x1 + 2, y1 + 2),
    ];
    let mut rs = Vec::new();
    let mut gs = Vec::new();
    let mut bs = Vec::new();
    for (x, y) in pts {
        let x = x.clamp(0, w - 1) as u32;
        let y = y.clamp(0, h - 1) as u32;
        let p = crop.get_pixel(x, y);
        rs.push(p[0]);
        gs.push(p[1]);
        bs.push(p[2]);
    }
    rs.sort_unstable();
    gs.sort_unstable();
    bs.sort_unstable();
    let mid = rs.len() / 2;
    Color32::from_rgb(rs[mid], gs[mid], bs[mid])
}

fn contrast_text_color(bg: Color32) -> Color32 {
    let lum = 0.299 * bg.r() as f32 + 0.587 * bg.g() as f32 + 0.114 * bg.b() as f32;
    if lum > 140.0 {
        Color32::from_rgb(22, 22, 27)
    } else {
        Color32::from_rgb(242, 242, 247)
    }
}

fn draw_fitted_text(
    painter: &egui::Painter,
    rect: Rect,
    text: &str,
    color: Color32,
) {
    if rect.width() < 4.0 || rect.height() < 4.0 || text.trim().is_empty() {
        return;
    }
    let wrap_width = (rect.width() - 4.0).max(8.0);
    let max_h = rect.height() - 2.0;
    let mut best: Option<std::sync::Arc<egui::Galley>> = None;
    let start = ((rect.height() * 0.78).floor() as i32).clamp(9, 48);
    for size in (8..=start).rev() {
        let font = FontId::proportional(size as f32);
        let galley = painter.layout(text.to_string(), font, color, wrap_width);
        let fits = galley.size().y <= max_h;
        best = Some(galley);
        if fits {
            break;
        }
    }
    if let Some(galley) = best {
        let text_h = galley.size().y;
        let y = rect.top() + ((rect.height() - text_h) * 0.5).max(1.0);
        let pos = Pos2::new(rect.left() + 2.0, y);
        painter
            .with_clip_rect(rect.shrink(1.0))
            .galley(pos, galley, color);
    }
}

fn dashed_line(
    painter: &egui::Painter,
    a: Pos2,
    b: Pos2,
    dash: f32,
    gap: f32,
    stroke: Stroke,
) {
    let delta = b - a;
    let total = delta.length();
    if total <= 0.5 {
        return;
    }
    let dir = delta / total;
    let period = dash + gap;
    let mut t = 0.0;
    while t < total {
        let t2 = (t + dash).min(total);
        painter.line_segment([a + dir * t, a + dir * t2], stroke);
        t += period;
    }
}

/// 截图选区辅助线：穿过光标的水平/垂直虚线（黑描边 + 主题色，亮暗背景都可见）。
fn draw_cursor_guides(
    painter: &egui::Painter,
    screen: Rect,
    cursor: Pos2,
    pal: zephin_ui::theme::Palette,
) {
    let x = cursor.x.floor() + 0.5;
    let y = cursor.y.floor() + 0.5;
    let shadow = Stroke::new(1.6, Color32::from_black_alpha(110));
    let line = Stroke::new(
        1.0,
        Color32::from_rgba_unmultiplied(pal.accent.r(), pal.accent.g(), pal.accent.b(), 220),
    );
    for (a, b) in [
        (
            Pos2::new(x, screen.top()),
            Pos2::new(x, screen.bottom()),
        ),
        (
            Pos2::new(screen.left(), y),
            Pos2::new(screen.right(), y),
        ),
    ] {
        dashed_line(painter, a, b, 7.0, 4.0, shadow);
        dashed_line(painter, a, b, 7.0, 4.0, line);
    }
}

fn zoomed_selection_rect(sel: Rect, zoom: f32, screen: Rect) -> Rect {
    let mut rect = Rect::from_center_size(sel.center(), sel.size() * zoom);
    if rect.width() <= screen.width() {
        let dx = if rect.left() < screen.left() {
            screen.left() - rect.left()
        } else if rect.right() > screen.right() {
            screen.right() - rect.right()
        } else {
            0.0
        };
        rect = rect.translate(Vec2::new(dx, 0.0));
    }
    if rect.height() <= screen.height() {
        let dy = if rect.top() < screen.top() {
            screen.top() - rect.top()
        } else if rect.bottom() > screen.bottom() {
            screen.bottom() - rect.bottom()
        } else {
            0.0
        };
        rect = rect.translate(Vec2::new(0.0, dy));
    }
    rect
}

/// 框选放大镜：
/// - 还未开始拖动时，只放大指针附近的一小块区域（固定 4×，带中心准星）；
/// - 开始拖动后，放大镜改为显示当前已框选区域的内容（等比缩放到放大镜内，最高 6×）。
fn draw_magnifier(
    painter: &egui::Painter,
    screen: Rect,
    tex: &TextureHandle,
    pointer: Pos2,
    selection: Option<Rect>,
    dragging: bool,
    pal: zephin_ui::theme::Palette,
) {
    let max_content = Vec2::new(220.0, 160.0);
    let (source, zoom, content_w, content_h) = if dragging {
        let Some(sel) = selection else { return };
        if sel.width() < 1.0 || sel.height() < 1.0 {
            return;
        }
        let scale = (max_content.x / sel.width())
            .min(max_content.y / sel.height())
            .clamp(0.05, 6.0);
        let out_w = (sel.width() * scale).clamp(24.0, max_content.x);
        let out_h = (sel.height() * scale).clamp(24.0, max_content.y);
        (sel, scale, out_w, out_h)
    } else {
        let panel = 150.0_f32;
        let zoom = 4.0_f32;
        let side = panel / zoom;
        let mut src = Rect::from_center_size(pointer, Vec2::splat(side));
        // 靠近屏幕边缘时把取样框夹回屏幕内，放大镜仍显示有效像素
        if src.left() < screen.left() {
            src = src.translate(Vec2::new(screen.left() - src.left(), 0.0));
        }
        if src.right() > screen.right() {
            src = src.translate(Vec2::new(screen.right() - src.right(), 0.0));
        }
        if src.top() < screen.top() {
            src = src.translate(Vec2::new(0.0, screen.top() - src.top()));
        }
        if src.bottom() > screen.bottom() {
            src = src.translate(Vec2::new(0.0, screen.bottom() - src.bottom()));
        }
        (src, zoom, panel, panel)
    };

    let pad = 4.0_f32;
    let panel_size = Vec2::new(content_w + pad * 2.0, content_h + pad * 2.0);
    let gap = 18.0_f32;
    let edge = 8.0_f32;
    let mut pos = Pos2::new(pointer.x + gap, pointer.y + gap);
    if pos.x + panel_size.x > screen.right() - edge {
        pos.x = pointer.x - gap - panel_size.x;
    }
    if pos.y + panel_size.y > screen.bottom() - edge {
        pos.y = pointer.y - gap - panel_size.y;
    }
    pos.x = pos.x.clamp(
        screen.left() + edge,
        (screen.right() - panel_size.x - edge).max(screen.left() + edge),
    );
    pos.y = pos.y.clamp(
        screen.top() + edge,
        (screen.bottom() - panel_size.y - edge).max(screen.top() + edge),
    );
    let panel_rect = Rect::from_min_size(pos, panel_size);
    let content_rect = panel_rect.shrink(pad);

    painter.add(
        egui::epaint::Shadow {
            offset: [0, 6],
            blur: 18,
            spread: 0,
            color: Color32::from_black_alpha(150),
        }
        .as_shape(panel_rect, CornerRadius::same(8)),
    );
    painter.rect_filled(panel_rect, CornerRadius::same(8), Color32::from_rgb(20, 20, 24));

    let sw = screen.width().max(1.0);
    let sh = screen.height().max(1.0);
    let uv = Rect::from_min_max(
        Pos2::new(
            (source.left() / sw).clamp(0.0, 1.0),
            (source.top() / sh).clamp(0.0, 1.0),
        ),
        Pos2::new(
            (source.right() / sw).clamp(0.0, 1.0),
            (source.bottom() / sh).clamp(0.0, 1.0),
        ),
    );
    painter
        .with_clip_rect(content_rect)
        .image(tex.id(), content_rect, uv, Color32::WHITE);
    painter.rect_stroke(
        panel_rect,
        CornerRadius::same(8),
        Stroke::new(1.5, pal.accent),
        StrokeKind::Inside,
    );

    // 指针位置指示（未开始框选时在放大图内画十字，方便定位像素）
    if !dragging && source.width() > 1.0 && source.height() > 1.0 {
        let cx = content_rect.left()
            + ((pointer.x - source.left()) / source.width()).clamp(0.0, 1.0)
                * content_rect.width();
        let cy = content_rect.top()
            + ((pointer.y - source.top()) / source.height()).clamp(0.0, 1.0)
                * content_rect.height();
        let cross = Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 190));
        let under = Stroke::new(2.2, Color32::from_black_alpha(120));
        for (a, b) in [
            (Pos2::new(cx - 6.0, cy), Pos2::new(cx + 6.0, cy)),
            (Pos2::new(cx, cy - 6.0), Pos2::new(cx, cy + 6.0)),
        ] {
            painter.line_segment([a, b], under);
            painter.line_segment([a, b], cross);
        }
    }

    let label = if dragging {
        format!("选区预览 {:.1}×", zoom)
    } else {
        format!("{:.0}×", zoom)
    };
    let galley = painter.layout_no_wrap(label, FontId::proportional(11.0), Color32::WHITE);
    let badge = Rect::from_min_size(
        Pos2::new(panel_rect.left() + 6.0, panel_rect.top() + 6.0),
        galley.size() + Vec2::new(10.0, 4.0),
    );
    painter.rect_filled(badge, CornerRadius::same(4), Color32::from_black_alpha(170));
    painter.galley(badge.min + Vec2::new(5.0, 2.0), galley, Color32::WHITE);
}

impl OverlayApp {
    fn new(
        ctx: &egui::Context,
        job: JobSpec,
        origin: (i32, i32),
        image: RgbaImage,
        scale: f32,
    ) -> Self {
        let (w, h) = image.dimensions();
        let color_image = egui::ColorImage::from_rgba_unmultiplied(
            [w as usize, h as usize],
            image.as_raw(),
        );
        let tex = ctx.load_texture("zephin_translate_screen", color_image, egui::TextureOptions::LINEAR);
        let logical_size = Vec2::new(w as f32 / scale, h as f32 / scale);
        Self {
            mode: job.kind.clone(),
            cfg: job.config.clone(),
            data_dir: job.data_dir.clone(),
            shared_dir: job.resolved_shared_dir(),
            origin,
            result_path: job.result_path.clone(),
            image,
            tex,
            scale,
            logical_size,
            selection: None,
            drag_start: None,
            phase: Phase::Selecting,
            status: Arc::new(Mutex::new(String::new())),
            rx: None,
            overlay_blocks: Vec::new(),
            crop_raw: None,
            show_original: false,
            zoom: 1.0,
            theme_sync: ThemeSync::new(),
            error: None,
            copied: false,
            started: std::time::Instant::now(),
            shown: false,
            reveal_frames: 0,
            cancelled: false,
            hwnd_cache: 0,
            focus_until: None,
            cancel: Arc::new(AtomicBool::new(false)),
            copy_failed: None,
        }
    }

    /// 作废当前批量翻译任务并生成新的取消标志。
    fn reset_cancel_token(&mut self) -> Arc<AtomicBool> {
        self.cancel.store(true, Ordering::SeqCst);
        let next = Arc::new(AtomicBool::new(false));
        self.cancel = next.clone();
        next
    }

    /// OCR 文本模式：保存选区裁剪图并把结果文件写回主进程，然后关闭覆盖层，
    /// 由主进程拉起译文弹窗（不在这里显示黑底全屏结果）。
    fn finish_ocr_selection(&mut self, ctx: &egui::Context) {
        if self.cancelled {
            return;
        }
        let Some(sel) = self.selection else { return };
        let Some(result_path) = self.result_path.clone() else {
            self.error = Some("缺少选区结果路径".into());
            return;
        };
        // 先隐藏覆盖层让桌面立即恢复实时画面，再做裁剪/PNG 编码/写文件；
        // 覆盖层进程等结果文件写完后才退出，主进程看到退出后再弹译文面板。
        self.hide_window_now();
        let Some(crop) = crop_region(&self.image, sel, self.scale) else {
            self.show_window_again();
            self.error = Some("选区为空".into());
            return;
        };
        let png_bytes = match encode_crop_png(&crop) {
            Ok(b) => b,
            Err(err) => {
                self.show_window_again();
                self.error = Some(err);
                return;
            }
        };
        let png_path = match job::save_temp_png(&png_bytes) {
            Ok(p) => p,
            Err(err) => {
                self.show_window_again();
                self.error = Some(err);
                return;
            }
        };
        let anchor = [
            self.origin.0 as f32 + sel.min.x * self.scale,
            self.origin.1 as f32 + sel.min.y * self.scale,
        ];
        let payload = serde_json::json!({
            "image_path": png_path.display().to_string(),
            "anchor": anchor,
        });
        if let Err(err) = std::fs::write(&result_path, serde_json::to_vec(&payload).unwrap_or_default()) {
            let _ = std::fs::remove_file(&png_path);
            self.show_window_again();
            self.error = Some(format!("写入选区结果失败：{err}"));
            return;
        }
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn hide_window_now(&self) {
        if self.hwnd_cache != 0 {
            unsafe {
                let _ = ShowWindow(HWND(self.hwnd_cache as *mut core::ffi::c_void), SW_HIDE);
            }
        }
    }

    fn show_window_again(&self) {
        if self.hwnd_cache != 0 {
            unsafe {
                let hwnd = HWND(self.hwnd_cache as *mut core::ffi::c_void);
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }

    fn begin_processing(&mut self, ctx: &egui::Context) {
        let Some(sel) = self.selection else { return };
        let Some(crop) = crop_region(&self.image, sel, self.scale) else {
            return;
        };
        self.zoom = 1.0;
        let cancel = self.reset_cancel_token();
        match start_processing(
            self.cfg.clone(),
            self.shared_dir.clone(),
            self.data_dir.clone(),
            crop,
            ctx.clone(),
            cancel,
        ) {
            Ok((rx, status)) => {
                self.rx = Some(rx);
                self.status = status;
                self.phase = Phase::Processing;
                self.error = None;
                self.started = std::time::Instant::now();
            }
            Err(err) => {
                self.error = Some(err);
                self.phase = Phase::Selecting;
            }
        }
    }

    /// 切换翻译服务或点「重新翻译」：保留 OCR 原文块，只重新翻译。
    fn start_retranslate(&mut self, ctx: &egui::Context) {
        let sources: Vec<([f32; 4], String)> = self
            .overlay_blocks
            .iter()
            .map(|b| (b.bounds, b.source.clone()))
            .collect();
        if sources.is_empty() {
            return;
        }
        let cfg = self.cfg.clone();
        let status = Arc::new(Mutex::new("正在重新翻译…".to_string()));
        let status_thread = status.clone();
        let ctx_thread = ctx.clone();
        let cancel_thread = self.reset_cancel_token();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let blocks =
                translate_blocks(&cfg, sources, Some(&status_thread), Some(&ctx_thread), &cancel_thread);
            // 新一轮重新翻译已启动时，丢弃这次过期结果
            if !cancel_thread.load(Ordering::SeqCst) {
                let _ = tx.send(Ok(ProcessOutput::Retranslated(blocks)));
            }
            ctx_thread.request_repaint();
        });
        self.status = status;
        self.rx = Some(rx);
        self.phase = Phase::Processing;
        self.show_original = false;
        self.copied = false;
        self.copy_failed = None;
        self.error = None;
    }

    fn poll_processing(&mut self, ctx: &egui::Context) {
        let result = self
            .rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok());
        if let Some(result) = result {
            self.rx = None;
            match result {
                Ok(ProcessOutput::Overlay { blocks, crop }) => {
                    self.crop_raw = Some(crop);
                    self.overlay_blocks = blocks;
                    self.phase = Phase::OverlayResult;
                }
                Ok(ProcessOutput::Retranslated(blocks)) => {
                    self.overlay_blocks = blocks;
                    self.phase = Phase::OverlayResult;
                }
                Err(err) => {
                    self.error = Some(err);
                    self.phase = Phase::Selecting;
                }
            }
            ctx.request_repaint();
        } else if matches!(self.phase, Phase::Processing) {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    fn draw_selecting(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if escape_pressed(&ctx) {
            self.cancel.store(true, Ordering::SeqCst);
            self.cancelled = true;
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }
        let screen = Rect::from_min_size(Pos2::ZERO, self.logical_size);
        let painter = ui.painter().clone();
        let dark = self.theme_sync.dark();
        let pal = palette(dark);
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        // 十字准星光标（截图选区）
        ctx.set_cursor_icon(CursorIcon::Crosshair);
        // 先按原亮度显示冻结画面（不再整屏压暗，避免刚出现时一亮一暗）
        painter.image(self.tex.id(), screen, uv, Color32::WHITE);

        let resp = ui.interact(
            screen,
            egui::Id::unique("zephin_translate_select"),
            egui::Sense::click_and_drag(),
        );
        if resp.drag_started() {
            // 选区起点必须取指针按下时的位置（press_origin）；
            // interact_pointer_pos() 是触发拖动阈值后的当前位置，会沿鼠标移动方向偏移。
            let start = ui
                .input(|i| i.pointer.press_origin())
                .or_else(|| resp.interact_pointer_pos());
            if let Some(pos) = start {
                self.drag_start = Some(pos);
                self.selection = None;
            }
        }
        if resp.dragged() {
            if let (Some(start), Some(pos)) = (self.drag_start, resp.interact_pointer_pos()) {
                self.selection = Some(Rect::from_two_pos(start, pos).intersect(screen));
            }
        }
        if resp.drag_stopped() {
            if let (Some(start), Some(pos)) = (self.drag_start, resp.interact_pointer_pos()) {
                self.selection = Some(Rect::from_two_pos(start, pos).intersect(screen));
            }
            if let Some(sel) = self.selection {
                if sel.width() >= 12.0 && sel.height() >= 12.0 {
                    // "ocr_text" 与 "screenshot_ocr_copy" 同走"裁剪存盘退出"交接，
                    // 后续由主进程按 kind 分发（弹窗翻译 / 静默复制）
                    if matches!(self.mode.as_str(), "ocr_text" | "screenshot_ocr_copy") {
                        self.finish_ocr_selection(&ctx);
                    } else {
                        self.begin_processing(&ctx);
                    }
                } else {
                    self.selection = None;
                }
            }
            self.drag_start = None;
        }

        // 压暗未选中区域（仅在框选过程中出现）
        if let Some(sel) = self.selection {
            let dim = Color32::from_rgba_unmultiplied(0, 0, 0, 110);
            painter.rect_filled(
                Rect::from_min_max(screen.min, Pos2::new(screen.right(), sel.top())),
                CornerRadius::ZERO,
                dim,
            );
            painter.rect_filled(
                Rect::from_min_max(Pos2::new(screen.left(), sel.bottom()), screen.max),
                CornerRadius::ZERO,
                dim,
            );
            painter.rect_filled(
                Rect::from_min_max(Pos2::new(screen.left(), sel.top()), Pos2::new(sel.left(), sel.bottom())),
                CornerRadius::ZERO,
                dim,
            );
            painter.rect_filled(
                Rect::from_min_max(Pos2::new(sel.right(), sel.top()), Pos2::new(screen.right(), sel.bottom())),
                CornerRadius::ZERO,
                dim,
            );
            painter.rect_stroke(
                sel,
                CornerRadius::ZERO,
                Stroke::new(1.5, pal.accent),
                StrokeKind::Inside,
            );
            let label = format!(
                "{} × {}",
                (sel.width() * self.scale).round() as i32,
                (sel.height() * self.scale).round() as i32
            );
            let galley = painter.layout_no_wrap(label, FontId::proportional(12.0), Color32::WHITE);
            let rect = Rect::from_min_size(
                Pos2::new(sel.left().max(4.0), (sel.top() - 22.0).max(4.0)),
                galley.size() + Vec2::new(10.0, 4.0),
            );
            painter.rect_filled(rect, CornerRadius::same(4), Color32::from_black_alpha(190));
            painter.galley(rect.min + Vec2::new(5.0, 2.0), galley, Color32::WHITE);
        }

        // 光标十字辅助线（全屏虚线，跟随鼠标聚焦，类似 STranslate 辅助线）
        let guide_pos = resp
            .interact_pointer_pos()
            .or_else(|| ui.input(|i| i.pointer.hover_pos()));
        let dragging = self.drag_start.is_some();
        let mut magnifier_pos: Option<Pos2> = None;
        if let Some(pos) = guide_pos {
            if screen.contains(pos) {
                draw_cursor_guides(&painter, screen, pos, pal);
                magnifier_pos = Some(pos);
            } else if dragging {
                // 拖动中鼠标短暂移出屏幕时仍按边缘位置显示放大镜
                magnifier_pos = Some(Pos2::new(
                    pos.x.clamp(screen.left(), screen.right()),
                    pos.y.clamp(screen.top(), screen.bottom()),
                ));
            }
        }

        // 顶部提示
        let hint = if self.mode == "ocr_text" {
            "拖动框选要 OCR 并翻译的区域（识别后弹出译文面板） · Esc 取消"
        } else if self.mode == "screenshot_ocr_copy" {
            "拖动框选要复制的文字（识别后直接复制进剪贴板） · Esc 取消"
        } else {
            "拖动框选要翻译的区域（译文直接覆盖显示在截图上，便于对照原文） · Esc 取消"
        };
        let galley = painter.layout_no_wrap(hint.to_string(), FontId::proportional(14.0), Color32::WHITE);
        let hint_rect = Rect::from_center_size(
            Pos2::new(screen.center().x, 28.0),
            galley.size() + Vec2::new(24.0, 12.0),
        );
        painter.rect_filled(hint_rect, CornerRadius::same(8), Color32::from_black_alpha(170));
        painter.galley(
            hint_rect.min + Vec2::new(12.0, 6.0),
            galley,
            Color32::WHITE,
        );

        if let Some(err) = &self.error {
            let galley = painter.layout_no_wrap(
                err.clone(),
                FontId::proportional(14.0),
                Color32::from_rgb(255, 120, 120),
            );
            let rect = Rect::from_center_size(
                Pos2::new(screen.center().x, 60.0),
                galley.size() + Vec2::new(24.0, 12.0),
            );
            painter.rect_filled(rect, CornerRadius::same(8), Color32::from_black_alpha(200));
            painter.galley(rect.min + Vec2::new(12.0, 6.0), galley, Color32::from_rgb(255, 120, 120));
        }

        if let Some(pos) = magnifier_pos {
            let selection_for_mag = if dragging { self.selection } else { None };
            if dragging && selection_for_mag.is_none() {
                // 刚开始按下尚未形成选区时仍显示指针处放大
                draw_magnifier(&painter, screen, &self.tex, pos, None, false, pal);
            } else {
                draw_magnifier(
                    &painter,
                    screen,
                    &self.tex,
                    pos,
                    selection_for_mag,
                    dragging,
                    pal,
                );
            }
        }
    }

    fn draw_processing(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if escape_pressed(&ctx) {
            self.cancel.store(true, Ordering::SeqCst);
            self.cancelled = true;
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }
        let screen = Rect::from_min_size(Pos2::ZERO, self.logical_size);
        let painter = ui.painter().clone();
        let pal = palette(ui.visuals().dark_mode);
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        // 保持截图原亮度可见，只叠加进度提示卡，不再整屏黑屏
        painter.image(self.tex.id(), screen, uv, Color32::WHITE);
        if let Some(sel) = self.selection {
            painter.rect_stroke(
                sel,
                CornerRadius::ZERO,
                Stroke::new(1.5, pal.accent),
                StrokeKind::Inside,
            );
        }
        let status = self.status.lock().map(|g| g.clone()).unwrap_or_default();
        let text = if status.is_empty() {
            "正在处理…".to_string()
        } else {
            status
        };
        let galley = painter.layout(
            text.clone(),
            FontId::proportional(16.0),
            Color32::WHITE,
            (self.logical_size.x * 0.6).max(200.0),
        );
        let rect = Rect::from_center_size(
            screen.center(),
            galley.size() + Vec2::new(56.0, 44.0),
        );
        painter.rect_filled(rect, CornerRadius::same(12), pal.card);
        painter.rect_stroke(
            rect,
            CornerRadius::same(12),
            Stroke::new(1.0, pal.border_strong),
            StrokeKind::Inside,
        );
        let spinner_text = format!("◌  {text}");
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            spinner_text,
            FontId::proportional(15.0),
            pal.text,
        );
        ctx.request_repaint_after(Duration::from_millis(60));
    }

    fn draw_overlay_result(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if escape_pressed(&ctx) {
            self.cancel.store(true, Ordering::SeqCst);
            self.cancelled = true;
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }
        let screen = Rect::from_min_size(Pos2::ZERO, self.logical_size);
        let painter = ui.painter().clone();
        let dark = ui.visuals().dark_mode;
        let pal = palette(dark);
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));

        // 整张冻结截图按原亮度显示；译文直接覆盖在选区文字块上，便于对照原文
        painter.image(self.tex.id(), screen, uv, Color32::WHITE);
        let Some(sel) = self.selection else {
            return;
        };
        // 鼠标停在选区（或放大后的区域）上滚轮缩放；双击复位
        let mut zoom_rect = zoomed_selection_rect(sel, self.zoom, screen);
        let pointer = ui.input(|i| i.pointer.hover_pos());
        let over_area = pointer.is_some_and(|p| {
            sel.contains(p) || ((self.zoom - 1.0).abs() > 0.001 && zoom_rect.contains(p))
        });
        if over_area {
            let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll_y.abs() > 0.01 {
                self.zoom = (self.zoom * (1.0 + scroll_y * 0.002)).clamp(1.0, 6.0);
                zoom_rect = zoomed_selection_rect(sel, self.zoom, screen);
            }
            if ui.input(|i| i.pointer.button_double_clicked(egui::PointerButton::Primary)) {
                self.zoom = 1.0;
                zoom_rect = sel;
            }
        }
        let zoomed = (self.zoom - 1.0).abs() > 0.001;
        painter.rect_stroke(
            sel,
            CornerRadius::ZERO,
            Stroke::new(
                1.0,
                Color32::from_rgba_unmultiplied(124, 140, 255, if zoomed { 80 } else { 150 }),
            ),
            StrokeKind::Inside,
        );

        if zoomed {
            painter.add(
                egui::epaint::Shadow {
                    offset: [0, 4],
                    blur: 18,
                    spread: 0,
                    color: Color32::from_black_alpha(140),
                }
                .as_shape(zoom_rect, CornerRadius::same(6)),
            );
            let uv_sel = Rect::from_min_max(
                Pos2::new(
                    sel.left() / screen.width().max(1.0),
                    sel.top() / screen.height().max(1.0),
                ),
                Pos2::new(
                    sel.right() / screen.width().max(1.0),
                    sel.bottom() / screen.height().max(1.0),
                ),
            );
            let clip_painter = painter.with_clip_rect(zoom_rect.intersect(screen));
            clip_painter.image(self.tex.id(), zoom_rect, uv_sel, Color32::WHITE);
            if !self.show_original {
                let sx = zoom_rect.width() / sel.width().max(1.0);
                let sy = zoom_rect.height() / sel.height().max(1.0);
                for block in &self.overlay_blocks {
                    let rect = Rect::from_min_max(
                        Pos2::new(
                            zoom_rect.left() + (block.bounds[0] / self.scale) * sx,
                            zoom_rect.top() + (block.bounds[1] / self.scale) * sy,
                        ),
                        Pos2::new(
                            zoom_rect.left() + (block.bounds[2] / self.scale) * sx,
                            zoom_rect.top() + (block.bounds[3] / self.scale) * sy,
                        ),
                    );
                    let bg = self.block_bg_color(block);
                    let text_color = if block.failed {
                        Color32::from_rgb(200, 50, 50)
                    } else {
                        contrast_text_color(bg)
                    };
                    let text = block
                        .translated
                        .clone()
                        .unwrap_or_else(|| block.source.clone());
                    clip_painter.rect_filled(rect.expand(1.0), CornerRadius::same(2), bg);
                    draw_fitted_text(&clip_painter, rect, &text, text_color);
                }
            }
            clip_painter.rect_stroke(
                zoom_rect,
                CornerRadius::same(6),
                Stroke::new(1.5, pal.accent),
                StrokeKind::Inside,
            );
            let badge = format!("{:.1}× · 双击复位", self.zoom);
            let galley = painter.layout_no_wrap(
                badge,
                FontId::proportional(12.0),
                Color32::WHITE,
            );
            let badge_rect = Rect::from_min_size(
                Pos2::new(
                    zoom_rect.left() + 6.0,
                    zoom_rect.top() + 6.0,
                ),
                galley.size() + Vec2::new(12.0, 6.0),
            );
            painter.rect_filled(
                badge_rect,
                CornerRadius::same(4),
                Color32::from_black_alpha(170),
            );
            painter.galley(
                badge_rect.min + Vec2::new(6.0, 3.0),
                galley,
                Color32::WHITE,
            );
        } else if !self.show_original {
            for block in &self.overlay_blocks {
                let rect = Rect::from_min_max(
                    Pos2::new(
                        sel.left() + block.bounds[0] / self.scale,
                        sel.top() + block.bounds[1] / self.scale,
                    ),
                    Pos2::new(
                        sel.left() + block.bounds[2] / self.scale,
                        sel.top() + block.bounds[3] / self.scale,
                    ),
                );
                let bg = self.block_bg_color(block);
                let text_color = if block.failed {
                    Color32::from_rgb(200, 50, 50)
                } else {
                    contrast_text_color(bg)
                };
                let text = block
                    .translated
                    .clone()
                    .unwrap_or_else(|| block.source.clone());
                painter.rect_filled(rect.expand(1.0), CornerRadius::same(2), bg);
                draw_fitted_text(&painter, rect, &text, text_color);
            }
        }

        // 底部工具条：切换服务 + 重新翻译 + 复制译文 + 切换原文/译文 + 关闭
        let mut copy_clicked = false;
        let mut toggle_clicked = false;
        let mut retranslate_clicked = false;
        let mut close_clicked = false;
        let mut new_provider: Option<String> = None;
        let current_provider = self.cfg.provider_preset.clone();
        let zoom_hint = if zoomed {
            format!("缩放 {:.1}×（双击复位）", self.zoom)
        } else {
            "滚轮缩放选区".to_string()
        };
        let bar_w = 680.0_f32.min(self.logical_size.x - 24.0);
        let bar_rect = Rect::from_center_size(
            Pos2::new(screen.center().x, screen.bottom() - 34.0),
            Vec2::new(bar_w, 44.0),
        );
        ui.scope_builder(egui::UiBuilder::new().max_rect(bar_rect), |ui| {
            egui::Frame::new()
                .fill(pal.card)
                .corner_radius(CornerRadius::same(10))
                .stroke(Stroke::new(1.0, pal.border_strong))
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("overlay_provider")
                            .selected_text(provider_label(&current_provider))
                            .width(126.0)
                            .show_ui(ui, |ui| {
                                for (id, label) in crate::config::all_providers() {
                                    if ui
                                        .selectable_label(current_provider == id, label)
                                        .clicked()
                                        && current_provider != id
                                    {
                                        new_provider = Some(id.to_string());
                                    }
                                }
                            });
                        if ui
                            .add(ActionButton::new("重新翻译").min_size(Vec2::new(84.0, 28.0)))
                            .clicked()
                        {
                            retranslate_clicked = true;
                        }
                        if ui
                            .add(ActionButton::primary("复制译文").min_size(Vec2::new(84.0, 28.0)))
                            .clicked()
                        {
                            copy_clicked = true;
                        }
                        if ui
                            .add(
                                ActionButton::new(if self.show_original { "显示译文" } else { "显示原文" })
                                    .min_size(Vec2::new(84.0, 28.0)),
                            )
                            .clicked()
                        {
                            toggle_clicked = true;
                        }
                        if ui
                            .add(
                                ActionButton::new("关闭")
                                    .min_size(Vec2::new(56.0, 28.0))
                                    .icon(false),
                            )
                            .clicked()
                        {
                            close_clicked = true;
                        }
                        if self.copied {
                            ui.label(RichText::new("已复制").size(12.0).color(pal.success));
                        }
                        if let Some(err) = &self.copy_failed {
                            ui.label(
                                RichText::new(format!("复制失败：{}", err.chars().take(24).collect::<String>()))
                                    .size(11.0)
                                    .color(pal.danger),
                            );
                        }
                        ui.label(RichText::new(zoom_hint).size(11.0).color(pal.muted));
                    });
                });
        });
        if copy_clicked {
            let text = self
                .overlay_blocks
                .iter()
                .filter_map(|b| b.translated.clone())
                .collect::<Vec<_>>()
                .join("\n\n");
            match crate::clipboard::write_text(&text) {
                Ok(()) => {
                    self.copied = true;
                    self.copy_failed = None;
                }
                Err(err) => {
                    self.copied = false;
                    self.copy_failed = Some(err);
                }
            }
        }
        if toggle_clicked {
            self.show_original = !self.show_original;
        }
        if close_clicked {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        } else if let Some(id) = new_provider {
            self.cfg.provider_preset = id;
            self.start_retranslate(&ctx);
        } else if retranslate_clicked {
            self.start_retranslate(&ctx);
        }
    }

    fn hwnd_cache_or_frame(&self, frame: &eframe::Frame) -> isize {
        if self.hwnd_cache != 0 {
            return self.hwnd_cache;
        }
        match frame.window_handle().ok().map(|h| h.as_raw()) {
            Some(RawWindowHandle::Win32(h)) => h.hwnd.get() as isize,
            _ => 0,
        }
    }

    fn block_bg_color(&self, block: &BlockOut) -> Color32 {
        if let Some(crop) = &self.crop_raw {
            sample_bg_color(crop, block.bounds)
        } else {
            Color32::WHITE
        }
    }
}

impl eframe::App for OverlayApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.03, 0.03, 0.04, 1.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let hwnd = self.hwnd_cache_or_frame(frame);
        self.hwnd_cache = hwnd;
        if ctx.input(|i| i.viewport().close_requested()) {
            self.cancel.store(true, Ordering::SeqCst);
        }
        if self.cancelled {
            ctx.send_viewport_cmd(ViewportCommand::Close);
            ctx.request_repaint_after(Duration::from_millis(50));
            return;
        }
        if self.theme_sync.poll(&ctx) {
            apply_theme(&ctx, self.theme_sync.dark());
        }
        self.poll_processing(&ctx);
        match self.phase {
            Phase::Selecting => self.draw_selecting(ui),
            Phase::Processing => self.draw_processing(ui),
            Phase::OverlayResult => self.draw_overlay_result(ui),
        }
        // 防闪显形（与截图插件同一套）：
        // 窗口尺寸比显示器小 2px，避免命中 Windows 全屏优化的 direct-flip 切换（整屏黑闪）；
        // 首帧先 DWM cloak 再显示，等首帧 swap 完成后（第 2 次 ui）取消 cloak，
        // 屏幕上出现的第一眼就是完整的冻结截图。
        if self.shown && self.reveal_frames < 2 && hwnd != 0 {
            self.reveal_frames = self.reveal_frames.saturating_add(1);
            if self.reveal_frames == 2 {
                set_cloak(hwnd, false);
            } else {
                ctx.request_repaint();
            }
        }
        if !self.shown {
            // 窗口先隐藏渲染出第一帧（冻结截图已上传纹理），再显示，避免出现白/黑闪屏
            self.shown = true;
            if hwnd != 0 {
                set_cloak(hwnd, true);
                self.reveal_frames = 0;
            }
            ctx.send_viewport_cmd(ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(ViewportCommand::Focus);
            self.focus_until = Some(Instant::now() + Duration::from_millis(900));
            if hwnd != 0 {
                unsafe {
                    let _ = SetForegroundWindow(HWND(hwnd as *mut core::ffi::c_void));
                }
            }
            ctx.request_repaint();
        }
        // 即使窗口暂时未抢到焦点，也持续轮询全局 Esc（GetAsyncKeyState），保证能取消截图
        if let Some(until) = self.focus_until {
            if Instant::now() < until {
                if hwnd != 0 {
                    let fg = unsafe { GetForegroundWindow() };
                    if fg.0 as isize != hwnd {
                        unsafe {
                            let _ = SetForegroundWindow(HWND(hwnd as *mut core::ffi::c_void));
                        }
                    }
                }
            } else {
                self.focus_until = None;
            }
        }
        ctx.request_repaint_after(Duration::from_millis(50));
    }
}

pub fn run_overlay() -> i32 {
    let (job, job_path) = match read_job_from_env() {
        Ok(v) => v,
        Err(err) => {
            eprintln!("Zephin 翻译覆盖层: {err}");
            return 2;
        }
    };
    cleanup_job_file(job_path.as_deref());
    let (origin, scale, image) = match capture_monitor_under_cursor() {
        Ok(v) => v,
        Err(err) => {
            eprintln!("Zephin 翻译覆盖层: {err}");
            return 2;
        }
    };
    let iw = image.width() as f32;
    let ih = image.height() as f32;
    let pos = Pos2::new(origin.0 as f32 / scale, origin.1 as f32 / scale);
    // 窗口比显示器小 2px（避开 Windows 全屏优化 direct-flip 黑闪）；绘制坐标系
    // （logical_size）仍按整张截图的逻辑尺寸 → 纹理 1:1 物理像素绘制，仅最外侧 2px 被裁掉。
    let size = Vec2::new((iw - 2.0).max(1.0) / scale, (ih - 2.0).max(1.0) / scale);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Zephin 翻译")
            .with_decorations(false)
            .with_always_on_top()
            .with_resizable(false)
            .with_taskbar(false)
            .with_position(pos)
            .with_inner_size(size)
            .with_visible(false),
        ..Default::default()
    };
    let dark = ThemeSync::new().dark();
    match eframe::run_native(
        "Zephin 翻译",
        options,
        Box::new(move |cc| {
            apply_theme(&cc.egui_ctx, dark);
            install_fonts(&cc.egui_ctx);
            Ok(Box::new(OverlayApp::new(
                &cc.egui_ctx,
                job,
                origin,
                image,
                scale,
            )))
        }),
    ) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("Zephin 翻译覆盖层启动失败: {err}");
            1
        }
    }
}


impl Drop for OverlayApp {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupe_sources_maps_duplicates_and_empties() {
        let sources = vec![
            ([0.0; 4], "Hello".to_string()),
            ([1.0; 4], "  ".to_string()),
            ([2.0; 4], " Hello ".to_string()),
            ([3.0; 4], "World".to_string()),
        ];
        let (unique, mapped) = dedupe_sources(&sources);
        assert_eq!(unique, vec!["Hello".to_string(), "World".to_string()]);
        assert_eq!(mapped, vec![Some(0), None, Some(0), Some(1)]);
    }

    #[test]
    fn crop_region_maps_logical_selection_to_physical_pixels() {
        let mut img = RgbaImage::new(1000, 500);
        for p in img.pixels_mut() {
            *p = image::Rgba([255, 255, 255, 255]);
        }
        // 125% 缩放下选择逻辑坐标 (100,40)-(200,120)，对应物理 (125,50)-(250,150)
        let sel = Rect::from_min_size(Pos2::new(100.0, 40.0), Vec2::new(100.0, 80.0));
        let crop = crop_region(&img, sel, 1.25).unwrap();
        assert_eq!(crop.dimensions(), (125, 100));
        // 越界选择 clamp 到图像范围内
        let sel2 = Rect::from_min_size(Pos2::new(-50.0, -50.0), Vec2::new(2000.0, 2000.0));
        let crop2 = crop_region(&img, sel2, 1.25).unwrap();
        assert_eq!(crop2.dimensions(), (1000, 500));
    }

    #[test]
    fn sample_bg_color_picks_background_not_text() {
        let img = RgbaImage::from_pixel(100, 100, image::Rgba([250, 250, 252, 255]));
        let bg = sample_bg_color(&img, [20.0, 20.0, 60.0, 40.0]);
        assert_eq!((bg.r(), bg.g(), bg.b()), (250, 250, 252));
        assert_eq!(contrast_text_color(bg), Color32::from_rgb(22, 22, 27));
        let dark = Color32::from_rgb(20, 20, 24);
        assert_eq!(contrast_text_color(dark), Color32::from_rgb(242, 242, 247));
    }
}
