//! 静默 OCR 的失败提示条（独立子进程，`--toast`）：
//! 无边框、总在最前、**不抢焦点**（`with_active(false)` → WS_EX_NOACTIVATE），
//! 透明窗口上画圆角卡片，显示在框选锚点附近（物理像素按锚点所在显示器缩放
//! 折算为 DIP，失败退回光标处），约 1.6 秒后自动关闭。

use std::time::{Duration, Instant};

use eframe::egui::{self, CornerRadius, RichText, Stroke, StrokeKind, Vec2};
use zephin_ui::theme::{apply_theme, install_fonts, palette};

use crate::job::{self, JobSpec};

/// 提示条显示时长。
const TOAST_DURATION: Duration = Duration::from_millis(1600);
/// 默认窗口尺寸（DIP），文本超长由 egui 换行。
const WINDOW_SIZE: Vec2 = Vec2::new(340.0, 76.0);

struct ToastApp {
    message: String,
    created: Instant,
}

impl eframe::App for ToastApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // 透明窗口：清屏全透明，圆角卡片直接画在 ui 上（与剪贴板贴图窗口同款）
        [0.0, 0.0, 0.0, 0.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.created.elapsed() >= TOAST_DURATION {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        // 定时器驱动重绘（无输入事件也要走关闭判定）
        ctx.request_repaint_after(Duration::from_millis(100));

        let pal = palette(crate::host_theme::host_prefers_dark());
        let full = ui.max_rect();
        let painter = ui.painter().clone();
        // 圆角卡片背景（与弹窗卡片同款画法）
        painter.rect_filled(full, CornerRadius::same(12), pal.card);
        painter.rect_stroke(
            full,
            CornerRadius::same(12),
            Stroke::new(1.0, pal.border_strong),
            StrokeKind::Inside,
        );
        let inner = full.shrink2(Vec2::new(16.0, 10.0));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner));
        child.set_max_width(inner.width());
        // 失败语义色与弹窗错误提示一致（pal.danger）
        child.label(RichText::new("!").strong().color(pal.danger).size(15.0));
        child.label(RichText::new(&self.message).color(pal.text).size(13.0));
    }
}

/// `--toast` 入口：从任务文件读取 `{message, anchor}`，显示提示条后自动退出。
pub fn run_toast() -> i32 {
    let (job, job_path) = match read_job_from_env() {
        Ok(v) => v,
        Err(err) => {
            eprintln!("Zephin 翻译提示条: {err}");
            return 2;
        }
    };
    job::cleanup_job_file(Some(&job_path));
    let message = job.text.clone().unwrap_or_else(|| "OCR 失败".into());
    let pos = logical_pos(job.anchor);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Zephin 翻译")
            .with_decorations(false)
            .with_always_on_top()
            .with_resizable(false)
            .with_taskbar(false)
            .with_active(false)
            .with_transparent(true)
            .with_position(egui::pos2(pos.0, pos.1))
            .with_inner_size(WINDOW_SIZE),
        ..Default::default()
    };
    let dark = crate::host_theme::host_prefers_dark();
    match eframe::run_native(
        "Zephin 翻译",
        options,
        Box::new(move |cc| {
            apply_theme(&cc.egui_ctx, dark);
            install_fonts(&cc.egui_ctx);
            Ok(Box::new(ToastApp {
                message,
                created: Instant::now(),
            }))
        }),
    ) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("Zephin 翻译提示条启动失败: {err}");
            1
        }
    }
}

/// 锚点（物理像素）→ 提示条左上角逻辑坐标：取锚点所在显示器缩放折算，
/// 失败退回光标位置；提示条整体钳在目标显示器工作区内。
fn logical_pos(anchor: Option<[f32; 2]>) -> (f32, f32) {
    let point = anchor
        .map(|[x, y]| (x as i32, y as i32))
        .or_else(|| {
            let (x, y) = zephin_core::win::cursor_position();
            Some((x, y))
        });
    let (px, py) = point.unwrap_or((0, 0));
    let (mx, my, mw, mh, scale) = monitor_geometry_at(px, py);
    let inv = 1.0 / scale.max(0.25);
    let lx = px as f32 * inv;
    let ly = py as f32 * inv;
    let mx_l = mx as f32 * inv;
    let my_l = my as f32 * inv;
    let mw_l = mw as f32 * inv;
    let mh_l = mh as f32 * inv;
    // 贴着锚点右下偏移 12 DIP 显示，越界时翻到锚点左侧/上方
    let mut x = lx + 12.0;
    let mut y = ly + 12.0;
    if x + WINDOW_SIZE.x > mx_l + mw_l {
        x = (lx - WINDOW_SIZE.x - 12.0).max(mx_l);
    }
    if y + WINDOW_SIZE.y > my_l + mh_l {
        y = (ly - WINDOW_SIZE.y - 12.0).max(my_l);
    }
    (x, y)
}

/// 锚点所在显示器的（x, y, 宽, 高, 缩放系数），物理像素；照 popup.rs 的实现口径。
fn monitor_geometry_at(px: i32, py: i32) -> (i32, i32, i32, i32, f32) {
    let monitor = xcap::Monitor::from_point(px, py)
        .ok()
        .or_else(|| {
            xcap::Monitor::all().ok().and_then(|mut v| {
                if v.is_empty() {
                    None
                } else {
                    Some(v.remove(0))
                }
            })
        });
    let Some(m) = monitor else {
        return (0, 0, 1920, 1080, 1.0);
    };
    let scale = m.scale_factor().unwrap_or(1.0).max(0.25);
    (
        m.x().unwrap_or(0),
        m.y().unwrap_or(0),
        m.width().unwrap_or(1920) as i32,
        m.height().unwrap_or(1080) as i32,
        scale,
    )
}

fn read_job_from_env() -> Result<(JobSpec, std::path::PathBuf), String> {
    let path: std::path::PathBuf = std::env::var(job::JOB_ENV)
        .map_err(|_| format!("缺少环境变量 {}", job::JOB_ENV))?
        .into();
    let bytes = std::fs::read(&path).map_err(|e| format!("读取任务文件失败: {e}"))?;
    let job: JobSpec =
        serde_json::from_slice(&bytes).map_err(|e| format!("解析任务文件失败: {e}"))?;
    Ok((job, path))
}
