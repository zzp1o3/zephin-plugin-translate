//! 译文面板：划词翻译 / 截图 OCR 翻译 / 快捷键直接呼出 / 测试连接 / 下载 OCR 模型。
//!
//! 参考 STranslate 翻译面板：
//! - 标题栏可拖动，位置与尺寸记录在 `<data_dir>/translate/ui_state.json`（物理像素位置 + 逻辑尺寸）；
//! - 默认点击面板外区域（或失去前台）自动关闭；
//! - 标题栏提供「置顶」开关：置顶后点击外部不关闭，并记住置顶选择；
//! - Esc 随时关闭；无边框、置顶显示、不占任务栏；
//! - 原文为可直接编辑的输入框，回车翻译；支持交换语言方向、双服务对比翻译、历史记录复用。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, CornerRadius, CursorIcon, FontId, Layout, Pos2, Rect, RichText, Stroke, StrokeKind,
    Vec2, ViewportCommand,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetWindowRect, SWP_NOACTIVATE, SWP_NOSIZE,
    SetForegroundWindow, SetWindowPos, HWND_TOPMOST,
};
use zephin_ui::theme::{apply_theme, install_fonts, palette};

use crate::action_ui::{ActionButton, AppIcon, IconButton};
use crate::clipboard;
use crate::config::{
    all_providers, canonical_lang, language_label, provider_label, resolve_languages, Config,
};
use crate::history::{self, LastTranslation, ProviderResult};
use crate::host_theme::ThemeSync;
use crate::job::{JobSpec, cleanup_job_file, read_job_from_env};
use crate::models;
use crate::ocr;
use crate::translate;
use crate::tts;

const DEFAULT_W: f32 = 460.0;
const DEFAULT_H: f32 = 460.0;
const MIN_W: f32 = 380.0;
const MIN_H: f32 = 340.0;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct UiState {
    /// 面板拖拽后的左上角位置（物理像素）；None 表示按锚点自动定位
    #[serde(default)]
    popup_pos: Option<[f32; 2]>,
    /// 面板用户调整后的尺寸（逻辑像素）
    #[serde(default)]
    popup_size: Option<[f32; 2]>,
    /// 保存 popup_pos/popup_size 时窗口所在显示器的缩放系数（混合 DPI 恢复时按它换算尺寸）
    #[serde(default)]
    popup_scale: Option<f32>,
    /// 持续置顶（点击外部不关闭）
    #[serde(default)]
    pinned: bool,
    /// 对比翻译开关
    #[serde(default)]
    compare_enabled: bool,
    /// 对比翻译的第二个服务
    #[serde(default)]
    compare_provider: Option<String>,
}

fn ui_state_path(data_dir: &str) -> PathBuf {
    PathBuf::from(data_dir).join("translate").join("ui_state.json")
}

fn load_ui_state(data_dir: &str) -> UiState {
    std::fs::read(ui_state_path(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_ui_state(data_dir: &str, state: &UiState) {
    let path = ui_state_path(data_dir);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(state) {
        let _ = std::fs::write(path, bytes);
    }
}

fn default_compare_provider(primary: &str) -> String {
    if primary != "google" {
        "google".into()
    } else {
        "microsoft".into()
    }
}

#[derive(Clone)]
enum ResultFeedback {
    Copied,
    CopyFailed(String),
    Playing,
    Played,
    Failed(String),
}

impl ResultFeedback {
    fn ttl(&self) -> f32 {
        match self {
            ResultFeedback::Copied => 1.4,
            ResultFeedback::CopyFailed(_) => 4.5,
            ResultFeedback::Playing => f32::INFINITY,
            ResultFeedback::Played => 2.0,
            ResultFeedback::Failed(_) => 4.5,
        }
    }
}

/// `tts_playing` / `result_feedback` 中代表「原文朗读」的特殊索引。
const TTS_SOURCE_INDEX: usize = usize::MAX;

enum TtsEvent {
    Finished {
        index: usize,
        generation: u64,
    },
    Failed {
        index: usize,
        generation: u64,
        message: String,
    },
}

fn shorten_status(text: &str, max_chars: usize) -> String {
    let cleaned = text.trim().replace(['\r', '\n'], " ");
    if cleaned.chars().count() <= max_chars {
        cleaned
    } else {
        let mut out: String = cleaned.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn feedback_label(
    kind: &ResultFeedback,
    pal: zephin_ui::theme::Palette,
) -> (String, egui::Color32) {
    match kind {
        ResultFeedback::Copied => ("已复制".to_string(), pal.success),
        ResultFeedback::CopyFailed(msg) => (
            format!("复制失败：{}", shorten_status(msg, 44)),
            pal.danger,
        ),
        ResultFeedback::Playing => ("播放中…".to_string(), pal.accent),
        ResultFeedback::Played => ("已播放".to_string(), pal.success),
        ResultFeedback::Failed(msg) => (
            format!("播放失败：{}", shorten_status(msg, 44)),
            pal.danger,
        ),
    }
}

/// 监听宿主保存的插件设置文件，让已打开的置顶面板也能及时拿到最新的 TTS 设置 / AI Key 清除。
struct SettingsFileSync {
    path: PathBuf,
    sig: Option<(u128, u64)>,
    last_check: Instant,
}

impl SettingsFileSync {
    fn new(data_dir: &str) -> Self {
        Self {
            path: PathBuf::from(data_dir).join(format!("{}.json", crate::config::PLUGIN_ID)),
            sig: None,
            last_check: Instant::now(),
        }
    }

    fn poll(&mut self) -> Option<Config> {
        if self.last_check.elapsed() < Duration::from_millis(800) {
            return None;
        }
        self.last_check = Instant::now();
        let sig = std::fs::metadata(&self.path).ok().and_then(|m| {
            let t = m
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_nanos();
            Some((t, m.len()))
        });
        if sig.is_none() || sig == self.sig {
            return None;
        }
        self.sig = sig;
        let text = std::fs::read_to_string(&self.path).ok()?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        Some(Config::from_value(&value))
    }
}

struct TranslateDone {
    input: String,
    source: String,
    target: String,
    primary: ProviderResult,
    secondary: Option<ProviderResult>,
}

enum TaskResult {
    Translate(TranslateDone),
    Text(String),
}

enum TaskUpdate {
    Progress { label: String, done: u64, total: u64 },
    /// OCR 识别完成后回传原文，便于在翻译期间先显示原文
    Source(String),
    Done(Result<TaskResult, String>),
}

fn spawn_task(
    ctx: &egui::Context,
    f: impl FnOnce(&dyn Fn(TaskUpdate)) + Send + 'static,
) -> Receiver<TaskUpdate> {
    let (tx, rx) = mpsc::channel::<TaskUpdate>();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let send = |u: TaskUpdate| {
            let _ = tx.send(u);
            ctx.request_repaint();
        };
        let send_ref: &dyn Fn(TaskUpdate) = &send;
        f(send_ref);
        ctx.request_repaint();
    });
    rx
}

/// 执行一次弹窗翻译任务（单服务或双服务对比），每个服务独立查/写历史记录。
fn run_translate_job(
    cfg: &Config,
    data_dir: &str,
    text: &str,
    compare: bool,
    compare_provider: &str,
    force_refresh: bool,
) -> Result<TranslateDone, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("请输入要翻译的文字".into());
    }
    let primary_provider = if cfg.provider_preset.trim().is_empty() {
        "microsoft".to_string()
    } else {
        cfg.provider_preset.clone()
    };
    let plan = history::plan_for(cfg, trimmed);
    let want_compare =
        compare && !compare_provider.trim().is_empty() && compare_provider != primary_provider;
    let (primary, secondary) = if want_compare {
        let secondary_provider = compare_provider.to_string();
        std::thread::scope(|scope| {
            let h1 = scope.spawn(|| {
                history::translate_cached(
                    cfg,
                    data_dir,
                    trimmed,
                    &primary_provider,
                    &plan,
                    force_refresh,
                )
            });
            let h2 = scope.spawn(|| {
                history::translate_cached(
                    cfg,
                    data_dir,
                    trimmed,
                    &secondary_provider,
                    &plan,
                    force_refresh,
                )
            });
            let fallback = |provider: &str| ProviderResult {
                provider: provider.to_string(),
                error: Some("翻译线程异常".into()),
                ..Default::default()
            };
            let p = h1.join().unwrap_or_else(|_| fallback(&primary_provider));
            let s = h2.join().unwrap_or_else(|_| fallback(&secondary_provider));
            (p, Some(s))
        })
    } else {
        (
            history::translate_cached(
                cfg,
                data_dir,
                trimmed,
                &primary_provider,
                &plan,
                force_refresh,
            ),
            None,
        )
    };
    Ok(TranslateDone {
        input: trimmed.to_string(),
        source: plan.source.to_string(),
        target: plan.target.to_string(),
        primary,
        secondary,
    })
}

struct PopupApp {
    dark: bool,
    theme_sync: ThemeSync,
    title: String,
    cfg: Config,
    data_dir: String,
    /// 宿主共享资源目录（OCR 模型），与 data_dir 分离
    shared_dir: String,
    is_test: bool,
    is_download: bool,
    is_ocr: bool,
    is_panel: bool,
    source_text: String,
    results: Vec<ProviderResult>,
    direction_source: String,
    direction_target: String,
    result_direction: String,
    result_text: String,
    error: Option<String>,
    loading: bool,
    progress_label: String,
    progress_frac: Option<f32>,
    rx: Option<Receiver<TaskUpdate>>,
    inbox_rx: Option<Receiver<JobSpec>>,
    copied: Option<Instant>,
    copied_source: Option<Instant>,
    /// 全局复制（复制原文/复制结果）失败提示：(错误信息, 发生时间)
    copy_error: Option<(String, Instant)>,
    result_feedback: Option<(usize, ResultFeedback, Instant)>,
    tts_tx: Sender<TtsEvent>,
    tts_rx: Receiver<TtsEvent>,
    tts_generation: Arc<AtomicU64>,
    tts_playing: Option<usize>,
    settings_sync: SettingsFileSync,
    compare_enabled: bool,
    compare_provider: String,
    pinned: bool,
    state_pos: Option<[f32; 2]>,
    state_size: Option<[f32; 2]>,
    initial_pos: [f32; 2],
    /// 窗口当前所在显示器的缩放系数（保存位置/尺寸时一并写入 ui_state）
    live_scale: f32,
    positioned: bool,
    tracked_rect: Option<[i32; 4]>,
    tracked_size: Option<[i32; 2]>,
    pending_size: Option<[f32; 2]>,
    last_move: Instant,
    last_resize: Instant,
    last_clamp: Instant,
    user_moved: bool,
    user_resized: bool,
    inputs_ready: bool,
    mouse_was_down: bool,
    had_foreground: bool,
    hwnd_cache: isize,
    focus_source_pending: bool,
}

impl PopupApp {
    fn new(
        ctx: &egui::Context,
        job: JobSpec,
        state: UiState,
        initial_pos: [f32; 2],
        initial_scale: f32,
    ) -> Self {
        let theme_sync = ThemeSync::new();
        let dark = theme_sync.dark();
        let is_test = job.kind == "test";
        let is_download = job.kind == "download_ocr";
        let is_ocr = job.kind == "ocr_text";
        let is_panel = job.kind == "panel";
        let cfg = job.config.clone();
        let primary = if cfg.provider_preset.trim().is_empty() {
            "microsoft".to_string()
        } else {
            cfg.provider_preset.clone()
        };
        let compare_provider = state
            .compare_provider
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| default_compare_provider(&primary));
        let compare_enabled = state.compare_enabled;
        let (tts_tx, tts_rx) = mpsc::channel::<TtsEvent>();
        let settings_sync = SettingsFileSync::new(&job.data_dir);
        let shared_dir = job.resolved_shared_dir();
        let mut app = Self {
            dark,
            theme_sync,
            title: String::new(),
            cfg,
            data_dir: job.data_dir.clone(),
            shared_dir,
            is_test,
            is_download,
            is_ocr,
            is_panel,
            source_text: job.text.clone().unwrap_or_default(),
            results: Vec::new(),
            direction_source: String::new(),
            direction_target: String::new(),
            result_direction: String::new(),
            result_text: String::new(),
            error: job.error.clone(),
            loading: false,
            progress_label: String::new(),
            progress_frac: None,
            rx: None,
            inbox_rx: crate::job::spawn_inbox_watcher(ctx.clone()),
            copied: None,
            copied_source: None,
            copy_error: None,
            result_feedback: None,
            tts_tx,
            tts_rx,
            tts_generation: Arc::new(AtomicU64::new(0)),
            tts_playing: None,
            settings_sync,
            compare_enabled,
            compare_provider,
            pinned: state.pinned,
            state_pos: state.popup_pos,
            state_size: state.popup_size,
            initial_pos,
            live_scale: initial_scale.max(0.25),
            positioned: false,
            tracked_rect: None,
            tracked_size: None,
            pending_size: None,
            last_move: Instant::now(),
            last_resize: Instant::now(),
            last_clamp: Instant::now(),
            user_moved: false,
            user_resized: false,
            inputs_ready: false,
            mouse_was_down: false,
            had_foreground: false,
            hwnd_cache: 0,
            focus_source_pending: false,
        };
        app.refresh_title();
        if job.error.is_some() {
            return app;
        }
        if is_download {
            app.start_download_task(ctx);
        } else if is_test {
            app.start_test_task(ctx);
        } else if is_ocr {
            app.start_ocr_task(ctx, job.image_path.clone());
        } else if is_panel {
            app.load_last_content();
            app.focus_source_pending = true;
        } else {
            app.start_translate_task(ctx, false);
        }
        app
    }

    fn base_title(&self) -> &'static str {
        if self.is_test {
            "测试翻译连接"
        } else if self.is_download {
            "OCR 模型下载"
        } else if self.is_ocr {
            "截图 OCR 翻译"
        } else if self.is_panel {
            "翻译面板"
        } else {
            "翻译"
        }
    }

    fn refresh_title(&mut self) {
        if self.is_download {
            self.title = "OCR 模型下载".to_string();
        } else {
            self.title = format!(
                "{} · {}",
                self.base_title(),
                provider_label(&self.cfg.provider_preset)
            );
        }
    }

    /// 快捷键直接呼出面板：加载上次翻译的原文与结果（含对比结果）。
    fn load_last_content(&mut self) {
        let last = history::load_last(&self.data_dir).or_else(|| {
            // 兼容没有 last.json 的旧数据：退回最新一条历史记录
            history::load_history(&self.data_dir)
                .into_iter()
                .next()
                .map(|entry| LastTranslation {
                    source: entry.source,
                    direction: format!(
                        "{} → {}",
                        language_label(&entry.source_lang),
                        language_label(&entry.target_lang)
                    ),
                    source_lang: entry.source_lang,
                    target_lang: entry.target_lang,
                    primary: Some(ProviderResult {
                        provider: entry.provider,
                        text: entry.translated,
                        note: entry.note,
                        ..Default::default()
                    }),
                    secondary: None,
                    compare_enabled: false,
                })
        });
        let Some(last) = last else {
            return;
        };
        self.source_text = last.source;
        self.result_direction = last.direction;
        self.direction_source = last.source_lang;
        self.direction_target = last.target_lang;
        self.results.clear();
        if let Some(primary) = last.primary {
            if !primary.provider.is_empty() {
                self.cfg.provider_preset = primary.provider.clone();
            }
            self.results.push(primary);
            if let Some(secondary) = last.secondary {
                if !secondary.provider.is_empty() {
                    self.compare_provider = secondary.provider.clone();
                }
                self.results.push(secondary);
            }
            self.compare_enabled = last.compare_enabled && self.results.len() > 1;
        }
        self.refresh_title();
    }

    fn persist_state(&mut self, pos: Option<[f32; 2]>, size: Option<[f32; 2]>) {
        if let Some(p) = pos {
            self.state_pos = Some(p);
        }
        if let Some(s) = size {
            self.state_size = Some(s);
        }
        save_ui_state(
            &self.data_dir,
            &UiState {
                popup_pos: self.state_pos,
                popup_size: self.state_size,
                popup_scale: Some(self.live_scale.max(0.25)),
                pinned: self.pinned,
                compare_enabled: self.compare_enabled,
                compare_provider: Some(self.compare_provider.clone()),
            },
        );
    }

    fn toggle_pin(&mut self, hwnd: isize) {
        self.pinned = !self.pinned;
        if hwnd != 0 {
            set_topmost(hwnd, self.pinned);
        }
        let pos = if self.user_moved {
            current_rect_pos(hwnd)
        } else {
            None
        };
        self.persist_state(pos, None);
    }

    fn update_window_tracking(&mut self, hwnd: isize, ctx: &egui::Context) {
        if hwnd == 0 {
            return;
        }
        if !self.positioned {
            // 打开时始终置顶显示；是否因点击外部关闭由 pinned 决定
            set_topmost(hwnd, true);
            set_window_position(hwnd, self.initial_pos[0] as i32, self.initial_pos[1] as i32);
            self.positioned = true;
            self.last_move = Instant::now();
            self.last_resize = Instant::now();
        }
        if let Some(rect) = window_rect(hwnd) {
            let pos = [rect[0] as f32, rect[1] as f32];
            let pos_changed = match self.tracked_rect {
                Some(last) => last[0] != rect[0] || last[1] != rect[1],
                None => false,
            };
            if self.tracked_rect.is_none() || pos_changed {
                if pos_changed && self.user_resized {
                    self.user_moved = true;
                }
                self.tracked_rect = Some(rect);
                self.last_move = Instant::now();
            }
            let size_phys = [rect[2] - rect[0], rect[3] - rect[1]];
            let center_px = ((rect[0] + rect[2]) / 2).max(i32::MIN);
            let center_py = ((rect[1] + rect[3]) / 2).max(i32::MIN);
            let (work_x, work_y, work_w, work_h, win_scale) =
                zephin_core::win::monitor_work_area_at_point(center_px, center_py);
            // 窗口跨屏拖动后，保存位置/尺寸时使用窗口当前所在显示器的缩放系数
            self.live_scale = win_scale.max(0.25);
            let size_changed = match self.tracked_size {
                Some(last) => last[0] != size_phys[0] || last[1] != size_phys[1],
                None => false,
            };
            if self.tracked_size.is_none() || size_changed {
                if size_changed {
                    self.user_resized = true;
                    self.last_resize = Instant::now();
                }
                self.tracked_size = Some(size_phys);
                // 逻辑尺寸按当前显示器缩放换算，恢复时再乘以存储的 popup_scale 得到原物理尺寸
                let scale = self.live_scale;
                self.pending_size = Some([
                    size_phys[0] as f32 / scale,
                    size_phys[1] as f32 / scale,
                ]);
            }
            if self.user_moved
                && self.last_move.elapsed() >= Duration::from_millis(220)
                && self.state_pos != Some(pos)
            {
                self.persist_state(Some(pos), None);
            }
            if self.user_resized && self.last_resize.elapsed() >= Duration::from_millis(240) {
                if let Some(size) = self.pending_size {
                    if self.state_size != Some(size) {
                        self.persist_state(None, Some(size));
                    }
                }
            }

            // 自动回正：与快速访问面板一致，鼠标松开且拖动/缩放结束后，
            // 若窗口任一边超出所在显示器工作区（或尺寸超过工作区），一次性夹回屏幕内。
            let pointer_down = global_left_button_down();
            if !pointer_down
                && self.last_move.elapsed() >= Duration::from_millis(180)
                && self.last_resize.elapsed() >= Duration::from_millis(180)
                && self.last_clamp.elapsed() >= Duration::from_millis(260)
            {
                let ppp = ctx.pixels_per_point().max(0.1);
                let mx = work_x;
                let my = work_y;
                let mw = work_w;
                let mh = work_h;
                let fit_w = size_phys[0].min(mw).max(1);
                let fit_h = size_phys[1].min(mh).max(1);
                let max_x = (mx + mw - fit_w).max(mx);
                let max_y = (my + mh - fit_h).max(my);
                let fit_x = rect[0].clamp(mx, max_x);
                let fit_y = rect[1].clamp(my, max_y);
                let size_needs = fit_w != size_phys[0] || fit_h != size_phys[1];
                let pos_needs = fit_x != rect[0] || fit_y != rect[1];
                if size_needs || pos_needs {
                    self.last_clamp = Instant::now();
                    if size_needs {
                        ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(
                            fit_w as f32 / ppp,
                            fit_h as f32 / ppp,
                        )));
                    }
                    if pos_needs {
                        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(Pos2::new(
                            fit_x as f32 / ppp,
                            fit_y as f32 / ppp,
                        )));
                    }
                    let fit_size_logical = [fit_w as f32 / ppp, fit_h as f32 / ppp];
                    self.tracked_rect = Some([fit_x, fit_y, fit_x + fit_w, fit_y + fit_h]);
                    self.tracked_size = Some([fit_w, fit_h]);
                    self.pending_size = Some(fit_size_logical);
                    self.last_move = Instant::now();
                    self.last_resize = Instant::now();
                    self.persist_state(
                        Some([fit_x as f32, fit_y as f32]),
                        Some(fit_size_logical),
                    );
                }
            }
        }
    }

    fn handle_close_rules(&mut self, hwnd: isize, ctx: &egui::Context) {
        let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape)) || global_escape_pressed();
        if hwnd != 0 && self.positioned {
            let fg = unsafe { GetForegroundWindow() };
            let focused = !fg.0.is_null() && fg.0 as isize == hwnd;
            let down = global_left_button_down();
            if !self.inputs_ready {
                self.mouse_was_down = down;
                self.inputs_ready = true;
            }
            let click_edge = down && !self.mouse_was_down;
            self.mouse_was_down = down;

            if focused {
                self.had_foreground = true;
            }
            if !self.pinned {
                if self.had_foreground && !focused {
                    close = true;
                }
                if click_edge {
                    if let (Some(rect), Some(pt)) = (window_rect(hwnd), cursor_pos()) {
                        let inside = pt.x >= rect[0]
                            && pt.x < rect[2]
                            && pt.y >= rect[1]
                            && pt.y < rect[3];
                        if !inside {
                            close = true;
                        }
                    }
                }
            } else {
                self.had_foreground = focused;
            }
        }
        ctx.request_repaint_after(Duration::from_millis(if self.loading { 40 } else { 60 }));
        if close {
            if hwnd != 0 {
                let mut pos = None;
                let mut size = None;
                if self.user_moved {
                    if let Some(rect) = window_rect(hwnd) {
                        pos = Some([rect[0] as f32, rect[1] as f32]);
                    }
                }
                if self.user_resized {
                    size = self.pending_size;
                }
                if pos.is_some() || size.is_some() {
                    self.persist_state(pos, size);
                }
            }
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }

    fn start_download_task(&mut self, ctx: &egui::Context) {
        let cfg = self.cfg.clone();
        let data_dir = self.data_dir.clone();
        let shared_dir = self.shared_dir.clone();
        self.loading = true;
        self.error = None;
        self.progress_label.clear();
        self.progress_frac = None;
        self.rx = Some(spawn_task(ctx, move |send| {
            let preset = cfg.ocr_model_key();
            let mut last_emit = Instant::now() - Duration::from_secs(1);
            let result = models::ensure_model(&shared_dir, &data_dir, preset, |label, done, total| {
                let now = Instant::now();
                if now.duration_since(last_emit).as_millis() >= 60 || done == total {
                    last_emit = now;
                    send(TaskUpdate::Progress {
                        label: label.to_string(),
                        done,
                        total,
                    });
                }
            });
            match result {
                Ok(_) => {
                    models::touch_verified_marker(&shared_dir, preset);
                    // 按钮语义是「准备好本地 OCR」：模型就绪后一并确保共享 worker 可用
                    match models::ensure_worker(&shared_dir) {
                        Ok(_) => send(TaskUpdate::Done(Ok(TaskResult::Text(format!(
                            "{} 与本地 OCR 引擎已就绪",
                            models::model_label(preset)
                        ))))),
                        Err(err) => send(TaskUpdate::Done(Err(err))),
                    }
                }
                Err(err) => send(TaskUpdate::Done(Err(err))),
            }
        }));
    }

    fn start_test_task(&mut self, ctx: &egui::Context) {
        let cfg = self.cfg.clone();
        self.loading = true;
        self.error = None;
        self.rx = Some(spawn_task(ctx, move |send| {
            let result = translate::test_connection(&cfg)
                .map(|text| TaskResult::Text(format!("连接成功：{text}")));
            send(TaskUpdate::Done(result));
        }));
    }

    fn stop_tts_playback(&mut self) {
        if self.tts_playing.is_some() {
            self.tts_generation.fetch_add(1, Ordering::SeqCst);
            self.tts_playing = None;
            self.result_feedback = None;
        }
    }

    fn start_translate_task(&mut self, ctx: &egui::Context, force_refresh: bool) {
        let text = self.source_text.clone();
        if text.trim().is_empty() {
            return;
        }
        self.stop_tts_playback();
        let cfg = self.cfg.clone();
        let data_dir = self.data_dir.clone();
        let compare = self.compare_enabled;
        let compare_provider = self.compare_provider.clone();
        let plan = history::plan_for(&cfg, &text);
        self.direction_source = plan.source.to_string();
        self.direction_target = plan.target.to_string();
        self.result_direction = format!(
            "{} → {}",
            language_label(plan.source),
            language_label(plan.target)
        );
        self.loading = true;
        self.error = None;
        self.results.clear();
        self.copied = None;
        self.progress_label.clear();
        self.progress_frac = None;
        self.refresh_title();
        self.rx = Some(spawn_task(ctx, move |send| {
            let result = run_translate_job(
                &cfg,
                &data_dir,
                &text,
                compare,
                &compare_provider,
                force_refresh,
            )
            .map(TaskResult::Translate);
            send(TaskUpdate::Done(result));
        }));
    }

    fn start_ocr_task(&mut self, ctx: &egui::Context, image_path: Option<String>) {
        self.stop_tts_playback();
        let Some(image_path) = image_path else {
            self.error = Some("缺少截图文件".into());
            return;
        };
        let cfg = self.cfg.clone();
        let data_dir = self.data_dir.clone();
        let shared_dir = self.shared_dir.clone();
        let compare = self.compare_enabled;
        let compare_provider = self.compare_provider.clone();
        self.loading = true;
        self.error = None;
        self.results.clear();
        self.copied = None;
        self.progress_label = "正在准备 OCR 模型…".into();
        self.progress_frac = None;
        self.refresh_title();
        self.rx = Some(spawn_task(ctx, move |send| {
            let result: Result<TaskResult, String> = (|| {
                send(TaskUpdate::Progress {
                    label: "正在准备 OCR 模型…".into(),
                    done: 0,
                    total: 0,
                });
                let preset = cfg.ocr_model_key();
                let mut last_emit = Instant::now() - Duration::from_secs(1);
                let models_paths =
                    models::ensure_model(&shared_dir, &data_dir, preset, |label, done, total| {
                        let now = Instant::now();
                        if now.duration_since(last_emit).as_millis() >= 60 || done == total {
                            last_emit = now;
                            send(TaskUpdate::Progress {
                                label: label.to_string(),
                                done,
                                total,
                            });
                        }
                    })?;
                let worker = models::ensure_worker(&shared_dir)?;
                send(TaskUpdate::Progress {
                    label: "正在识别文字…".into(),
                    done: 0,
                    total: 0,
                });
                let ocr_result = ocr::run_ocr(&worker, &models_paths, Path::new(&image_path))?;
                if ocr_result.lines.is_empty() {
                    return Err("未识别到文字".into());
                }
                let blocks = ocr::group_blocks(&ocr_result.lines);
                let ocr_text = if cfg.ocr_auto_wrap {
                    blocks
                        .iter()
                        .map(|b| b.text())
                        .filter(|s| !s.trim().is_empty())
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    blocks
                        .iter()
                        .map(|b| {
                            b.text()
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                send(TaskUpdate::Source(ocr_text.clone()));
                send(TaskUpdate::Progress {
                    label: "翻译中…".into(),
                    done: 0,
                    total: 0,
                });
                run_translate_job(&cfg, &data_dir, &ocr_text, compare, &compare_provider, false)
                    .map(TaskResult::Translate)
            })();
            let _ = std::fs::remove_file(&image_path);
            send(TaskUpdate::Done(result));
        }));
    }

    fn focus_window(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        if self.hwnd_cache != 0 {
            unsafe {
                let _ = SetForegroundWindow(HWND(self.hwnd_cache as *mut core::ffi::c_void));
            }
        }
        ctx.request_repaint();
    }

    /// 已打开的面板（尤其持续置顶时）收到新任务：原地刷新原文/译文，不再新开窗口。
    fn handle_inbox(&mut self, ctx: &egui::Context) {
        let jobs: Vec<JobSpec> = match &self.inbox_rx {
            Some(rx) => rx.try_iter().collect(),
            None => return,
        };
        if jobs.is_empty() {
            return;
        }
        for job in jobs {
            // 共享目录随宿主 initialize 传入；后续任务文件里非空则同步
            if !job.shared_dir.trim().is_empty() {
                self.shared_dir = job.shared_dir.clone();
            }
            // 同步宿主的凭证/模型/历史上限等设置，保留面板自身的服务与语言选择
            self.cfg.api_url = job.config.api_url.clone();
            self.cfg.api_key = job.config.api_key.clone();
            self.cfg.model = job.config.model.clone();
            self.cfg.ai_provider = job.config.ai_provider.clone();
            self.cfg.history_limit = job.config.history_limit;
            self.cfg.ocr_model = job.config.ocr_model.clone();
            self.cfg.ocr_auto_wrap = job.config.ocr_auto_wrap;
            self.cfg.tts_voice = job.config.tts_voice.clone();
            self.cfg.tts_rate = job.config.tts_rate;
            self.cfg.tts_pitch = job.config.tts_pitch;
            self.cfg.tts_style = job.config.tts_style.clone();
            self.cfg.tts_endpoint = job.config.tts_endpoint.clone();
            match job.kind.as_str() {
                "ocr_text" => {
                    if let Some(path) = job.image_path.clone() {
                        self.is_ocr = true;
                        self.is_panel = false;
                        self.result_text.clear();
                        self.error = None;
                        self.refresh_title();
                        self.start_ocr_task(ctx, Some(path));
                    }
                }
                "panel" => {
                    self.is_ocr = false;
                    self.is_panel = true;
                    self.error = None;
                    if self.results.is_empty()
                        && self.source_text.trim().is_empty()
                        && !self.loading
                    {
                        self.load_last_content();
                    }
                    self.refresh_title();
                }
                _ => {
                    if let Some(err) = job.error {
                        self.is_ocr = false;
                        self.is_panel = false;
                        self.loading = false;
                        self.rx = None;
                        self.results.clear();
                        self.result_text.clear();
                        self.error = Some(err);
                        self.refresh_title();
                    } else if let Some(text) = job.text {
                        self.is_ocr = false;
                        self.is_panel = false;
                        self.source_text = text;
                        self.error = None;
                        self.result_text.clear();
                        self.start_translate_task(ctx, false);
                    }
                }
            }
            self.focus_window(ctx);
        }
        ctx.request_repaint();
    }

    fn sync_from_settings_file(&mut self, fresh: Config) {
        self.cfg.api_url = fresh.api_url;
        self.cfg.api_key = fresh.api_key;
        self.cfg.model = fresh.model;
        self.cfg.ai_provider = fresh.ai_provider;
        self.cfg.history_limit = fresh.history_limit;
        self.cfg.ocr_model = fresh.ocr_model;
        self.cfg.ocr_auto_wrap = fresh.ocr_auto_wrap;
        self.cfg.tts_voice = fresh.tts_voice;
        self.cfg.tts_rate = fresh.tts_rate;
        self.cfg.tts_pitch = fresh.tts_pitch;
        self.cfg.tts_style = fresh.tts_style;
        self.cfg.tts_endpoint = fresh.tts_endpoint;
    }

    fn handle_tts_events(&mut self, ctx: &egui::Context) {
        let current_gen = self.tts_generation.load(Ordering::SeqCst);
        let events: Vec<TtsEvent> = self.tts_rx.try_iter().collect();
        for event in events {
            match event {
                TtsEvent::Finished { index, generation }
                    if generation == current_gen && self.tts_playing == Some(index) =>
                {
                    self.tts_playing = None;
                    self.result_feedback =
                        Some((index, ResultFeedback::Played, Instant::now()));
                    ctx.request_repaint();
                }
                TtsEvent::Failed {
                    index,
                    generation,
                    message,
                } if generation == current_gen && self.tts_playing == Some(index) => {
                    self.tts_playing = None;
                    self.result_feedback = Some((
                        index,
                        ResultFeedback::Failed(message),
                        Instant::now(),
                    ));
                    ctx.request_repaint();
                }
                _ => {}
            }
        }
    }

    fn toggle_tts(&mut self, ctx: &egui::Context, index: usize) {
        if self.tts_playing == Some(index) {
            // 再点一次停止当前朗读
            self.tts_generation.fetch_add(1, Ordering::SeqCst);
            self.tts_playing = None;
            self.result_feedback = None;
            ctx.request_repaint();
            return;
        }
        let text = if index == TTS_SOURCE_INDEX {
            self.source_text.clone()
        } else {
            self.results
                .get(index)
                .map(|r| r.text.clone())
                .unwrap_or_default()
        };
        if text.trim().is_empty() {
            return;
        }
        let generation = self.tts_generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.tts_playing = Some(index);
        self.result_feedback = Some((index, ResultFeedback::Playing, Instant::now()));
        let cfg = self.cfg.clone();
        let data_dir = self.data_dir.clone();
        let tx = self.tts_tx.clone();
        let generation_arc = self.tts_generation.clone();
        let repaint_ctx = ctx.clone();
        std::thread::spawn(move || {
            let cancelled = || generation_arc.load(Ordering::SeqCst) != generation;
            let chunks = tts::split_for_speech(&text);
            let mut failure: Option<String> = None;
            for chunk in chunks {
                if cancelled() {
                    return;
                }
                let audio = match tts::synthesize(&cfg, &chunk, &cancelled) {
                    Ok(audio) => audio,
                    Err(err) => {
                        if !cancelled() {
                            failure = Some(err);
                        }
                        break;
                    }
                };
                if cancelled() {
                    return;
                }
                match tts::play_audio(&audio, &data_dir, &cancelled) {
                    Ok(true) => {}
                    Ok(false) => return,
                    Err(err) => {
                        if !cancelled() {
                            failure = Some(err);
                        }
                        break;
                    }
                }
            }
            if cancelled() {
                return;
            }
            let event = match failure {
                Some(message) => TtsEvent::Failed {
                    index,
                    generation,
                    message,
                },
                None => TtsEvent::Finished { index, generation },
            };
            let _ = tx.send(event);
            repaint_ctx.request_repaint();
        });
        ctx.request_repaint();
    }

    fn handle_updates(&mut self, ctx: &egui::Context) {
        let updates: Vec<TaskUpdate> = match &self.rx {
            Some(rx) => rx.try_iter().collect(),
            None => return,
        };
        for update in updates {
            match update {
                TaskUpdate::Progress { label, done, total } => {
                    self.progress_label = label;
                    self.progress_frac = if total > 0 {
                        Some((done as f32 / total as f32).clamp(0.0, 1.0))
                    } else {
                        None
                    };
                }
                TaskUpdate::Source(text) => {
                    self.source_text = text;
                }
                TaskUpdate::Done(Ok(TaskResult::Text(text))) => {
                    self.loading = false;
                    self.rx = None;
                    self.error = None;
                    self.result_text = text;
                }
                TaskUpdate::Done(Ok(TaskResult::Translate(done))) => {
                    self.loading = false;
                    self.rx = None;
                    self.error = None;
                    self.direction_source = done.source.clone();
                    self.direction_target = done.target.clone();
                    self.result_direction = format!(
                        "{} → {}",
                        language_label(&done.source),
                        language_label(&done.target)
                    );
                    self.results.clear();
                    self.results.push(done.primary);
                    if let Some(secondary) = done.secondary {
                        self.results.push(secondary);
                    }
                    if !self.results.is_empty() {
                        let last = LastTranslation {
                            source: done.input.clone(),
                            direction: self.result_direction.clone(),
                            source_lang: self.direction_source.clone(),
                            target_lang: self.direction_target.clone(),
                            primary: self.results.first().cloned(),
                            secondary: self.results.get(1).cloned(),
                            compare_enabled: self.results.len() > 1,
                        };
                        history::save_last(&self.data_dir, &last);
                    }
                }
                TaskUpdate::Done(Err(err)) => {
                    eprintln!("Zephin 翻译弹窗任务失败: {err}");
                    self.loading = false;
                    self.rx = None;
                    self.error = Some(err);
                    self.results.clear();
                }
            }
        }
        ctx.request_repaint();
    }

    fn effective_languages(&self) -> (String, String) {
        if !self.direction_source.is_empty() && !self.direction_target.is_empty() {
            return (self.direction_source.clone(), self.direction_target.clone());
        }
        if !self.source_text.trim().is_empty() {
            let plan = resolve_languages(&self.cfg, &self.source_text);
            return (plan.source.to_string(), plan.target.to_string());
        }
        let source = if self.cfg.source_lang == "auto" {
            "en".to_string()
        } else {
            canonical_lang(&self.cfg.source_lang).to_string()
        };
        let target = canonical_lang(&self.cfg.target_lang).to_string();
        (source, target)
    }

    fn swap_languages(&mut self) {
        let (source, target) = self.effective_languages();
        self.cfg.source_lang = target.clone();
        self.cfg.target_lang = source.clone();
        self.direction_source = target.clone();
        self.direction_target = source.clone();
        self.result_direction = format!(
            "{} → {}",
            language_label(&target),
            language_label(&source)
        );
    }

    fn display_direction(&self) -> String {
        if !self.result_direction.is_empty() {
            return self.result_direction.clone();
        }
        if !self.source_text.trim().is_empty() {
            let plan = resolve_languages(&self.cfg, &self.source_text);
            format!(
                "{} → {}",
                language_label(plan.source),
                language_label(plan.target)
            )
        } else {
            let source = if self.cfg.source_lang == "auto" {
                "自动检测".to_string()
            } else {
                language_label(canonical_lang(&self.cfg.source_lang)).to_string()
            };
            format!(
                "{} → {}",
                source,
                language_label(canonical_lang(&self.cfg.target_lang))
            )
        }
    }

    fn copy_text(&self) -> String {
        if self.is_test && !self.result_text.is_empty() {
            return self.result_text.clone();
        }
        if self.results.len() == 1 {
            return self.results[0].text.clone();
        }
        let mut parts = Vec::new();
        for result in &self.results {
            if !result.text.is_empty() {
                parts.push(format!(
                    "【{}】\n{}",
                    provider_label(&result.provider),
                    result.text
                ));
            }
        }
        parts.join("\n\n")
    }
}

/// 绘制单个翻译服务结果；服务名右侧依次是复制按钮、朗读按钮与状态提示
/// （「已复制」/「播放中…」/「已播放」/失败提示统一放在两个按钮右侧，避免重叠）。
fn draw_provider_result(
    ui: &mut egui::Ui,
    dark: bool,
    result: &ProviderResult,
    status: Option<(String, egui::Color32)>,
    playing: bool,
) -> (bool, bool) {
    let pal = palette(dark);
    let mut copy_clicked = false;
    let mut tts_clicked = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(
            RichText::new(provider_label(&result.provider))
                .size(12.0)
                .strong()
                .color(pal.muted),
        );
        if !result.text.is_empty() {
            if ui
                .add(IconButton::new(AppIcon::Copy).min_size(Vec2::new(24.0, 22.0)))
                .on_hover_text("复制译文")
                .clicked()
            {
                copy_clicked = true;
            }
            let tts_icon = if playing {
                AppIcon::Stop
            } else {
                AppIcon::Volume2
            };
            if ui
                .add(
                    IconButton::new(tts_icon)
                        .active(playing)
                        .min_size(Vec2::new(24.0, 22.0)),
                )
                .on_hover_text(if playing { "停止朗读" } else { "朗读译文" })
                .clicked()
            {
                tts_clicked = true;
            }
            if let Some((text, color)) = status {
                ui.add(
                    egui::Label::new(RichText::new(text).size(11.0).color(color)).truncate(),
                );
            }
        }
    });
    ui.add_space(2.0);
    if let Some(err) = &result.error {
        ui.add(
            egui::Label::new(
                RichText::new(format!("翻译失败：{err}"))
                    .size(13.5)
                    .color(pal.danger),
            )
            .selectable(true),
        );
        return (false, false);
    }
    if !result.text.is_empty() {
        ui.add(
            egui::Label::new(RichText::new(&result.text).size(14.5).color(pal.text))
                .selectable(true),
        );
    }
    if !result.note.is_empty() {
        ui.add_space(4.0);
        ui.label(RichText::new(&result.note).size(12.0).color(pal.muted));
    }
    if result.reused {
        ui.add_space(2.0);
        ui.label(
            RichText::new(format!(
                "历史记录复用 {}/{}",
                result.reuse_count,
                history::MAX_REUSE
            ))
            .size(11.5)
            .color(pal.accent),
        );
    }
    (copy_clicked, tts_clicked)
}

impl Drop for PopupApp {
    fn drop(&mut self) {
        self.tts_generation.fetch_add(1, Ordering::SeqCst);
    }
}

impl eframe::App for PopupApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let hwnd = self.hwnd_cache_or_frame(frame);
        self.hwnd_cache = hwnd;
        if self.theme_sync.poll(&ctx) {
            self.dark = self.theme_sync.dark();
        }
        self.update_window_tracking(hwnd, &ctx);
        if let Some(fresh) = self.settings_sync.poll() {
            self.sync_from_settings_file(fresh);
        }
        self.handle_updates(&ctx);
        self.handle_inbox(&ctx);
        self.handle_tts_events(&ctx);
        let pal = palette(self.dark);
        let dark = self.dark;
        let full = ui.max_rect();
        let painter = ui.painter().clone();

        // 圆角卡片背景
        let card_rect = full.shrink(1.0);
        painter.rect_filled(card_rect, CornerRadius::same(12), pal.card);
        painter.rect_stroke(
            card_rect,
            CornerRadius::same(12),
            Stroke::new(1.0, pal.border_strong),
            StrokeKind::Inside,
        );

        let mut toggled_pin = false;
        let mut close_clicked = false;
        let mut new_provider: Option<String> = None;
        let mut new_compare_provider: Option<String> = None;
        let mut toggle_compare = false;
        let mut swap_clicked = false;
        let mut enter_pressed = false;
        let mut copy_clicked = false;
        let mut copy_index: Option<usize> = None;
        let mut tts_click_index: Option<usize> = None;
        let mut source_tts_clicked = false;
        let mut copy_source_clicked = false;

        let title = self.title.clone();
        let is_test = self.is_test;
        let is_download = self.is_download;
        let loading = self.loading;
        let pinned = self.pinned;
        let compare_enabled = self.compare_enabled;
        let current_provider = self.cfg.provider_preset.clone();
        let compare_provider = self.compare_provider.clone();
        let direction_text = self.display_direction();
        let can_copy = !self.copy_text().is_empty();
        let copied_active = self
            .copied
            .is_some_and(|t| t.elapsed().as_secs_f32() < 1.4);
        let copied_source_active = self
            .copied_source
            .is_some_and(|t| t.elapsed().as_secs_f32() < 1.4);
        let feedback_snapshot: Option<(usize, ResultFeedback)> = self
            .result_feedback
            .as_ref()
            .and_then(|(i, kind, t)| {
                (t.elapsed().as_secs_f32() < kind.ttl()).then(|| (*i, kind.clone()))
            });
        let tts_playing_idx = self.tts_playing;
        let edit_id = egui::Id::unique("zephin_translate_source_edit");
        let status_for = |i: usize| -> Option<(String, egui::Color32)> {
            feedback_snapshot
                .as_ref()
                .filter(|(idx, _)| *idx == i)
                .map(|(_, kind)| feedback_label(kind, pal))
        };

        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(16, 12))
            .show(ui, |ui| {
                let content_w = ui.available_width();
                ui.set_width(content_w);

                // 标题栏：可拖动 + 置顶/关闭按钮
                let header_h = 26.0;
                let (header_rect, _) = ui.allocate_exact_size(
                    Vec2::new(content_w, header_h),
                    egui::Sense::hover(),
                );
                let drag_resp = ui.interact(
                    header_rect,
                    egui::Id::unique("zephin_translate_popup_drag"),
                    egui::Sense::click_and_drag(),
                );
                if drag_resp.drag_started() {
                    self.user_moved = true;
                    ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                }
                if drag_resp.hovered() {
                    ctx.set_cursor_icon(CursorIcon::Grab);
                }
                ui.painter().text(
                    Pos2::new(header_rect.left(), header_rect.center().y),
                    Align2::LEFT_CENTER,
                    &title,
                    FontId::proportional(13.0),
                    pal.muted,
                );
                let btn_h = 24.0;
                let close_rect = Rect::from_min_size(
                    Pos2::new(header_rect.right() - 28.0, header_rect.top() + 1.0),
                    Vec2::new(28.0, btn_h),
                );
                let pin_rect = Rect::from_min_size(
                    Pos2::new(close_rect.left() - 6.0 - 30.0, header_rect.top() + 1.0),
                    Vec2::new(30.0, btn_h),
                );
                let close_resp = ui
                    .put(
                        close_rect,
                        IconButton::new(AppIcon::Close).min_size(Vec2::new(28.0, btn_h)),
                    )
                    .on_hover_text("关闭");
                if close_resp.clicked() {
                    close_clicked = true;
                }
                let pin_resp = ui
                    .put(
                        pin_rect,
                        IconButton::new(AppIcon::Pin)
                            .active(pinned)
                            .min_size(Vec2::new(30.0, btn_h)),
                    )
                    .on_hover_text(if pinned {
                        "已置顶（点击取消）"
                    } else {
                        "置顶（点击外部不关闭）"
                    });
                if pin_resp.clicked() {
                    toggled_pin = true;
                }
                ui.add_space(6.0);

                if is_test || is_download {
                    // 测试连接 / 下载 OCR 模型：简洁自适应布局
                    let footer_h = 42.0;
                    let result_h = (ui.available_height() - footer_h).max(60.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(ui.available_width(), result_h),
                        Layout::top_down(egui::Align::LEFT),
                        |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("translate_popup_plain")
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    if let Some(err) = self.error.clone() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(err).size(14.0).color(pal.danger),
                                            )
                                            .selectable(true),
                                        );
                                    } else if self.loading {
                                        let text = if is_download {
                                            if self.progress_label.is_empty() {
                                                "正在准备下载…".to_string()
                                            } else if let Some(frac) = self.progress_frac {
                                                format!(
                                                    "{} · {:.0}%",
                                                    self.progress_label,
                                                    frac * 100.0
                                                )
                                            } else {
                                                self.progress_label.clone()
                                            }
                                        } else {
                                            "正在测试翻译连接…".to_string()
                                        };
                                        ui.horizontal(|ui| {
                                            ui.spinner();
                                            ui.label(
                                                RichText::new(text).size(14.0).color(pal.text),
                                            );
                                        });
                                        if is_download {
                                            if let Some(frac) = self.progress_frac {
                                                let bar_rect = egui::Rect::from_min_size(
                                                    ui.cursor().min + Vec2::new(0.0, 4.0),
                                                    Vec2::new(ui.available_width(), 6.0),
                                                );
                                                ui.painter().rect_filled(
                                                    bar_rect,
                                                    CornerRadius::same(3),
                                                    pal.input_bg,
                                                );
                                                let mut fill = bar_rect;
                                                fill.set_width(
                                                    fill.width() * frac.clamp(0.0, 1.0),
                                                );
                                                ui.painter().rect_filled(
                                                    fill,
                                                    CornerRadius::same(3),
                                                    pal.accent,
                                                );
                                                ui.add_space(14.0);
                                            }
                                        }
                                    } else if !self.result_text.is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&self.result_text)
                                                    .size(14.0)
                                                    .color(pal.text),
                                            )
                                            .selectable(true),
                                        );
                                    }
                                });
                        },
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if !is_download
                            && ui
                                .add_enabled(
                                    !self.loading
                                        && self.error.is_none()
                                        && can_copy,
                                    ActionButton::primary("复制结果")
                                        .min_size(Vec2::new(86.0, 28.0)),
                                )
                                .clicked()
                        {
                            copy_clicked = true;
                        }
                        if ui
                            .add(
                                ActionButton::new("关闭")
                                    .min_size(Vec2::new(60.0, 28.0))
                                    .icon(false),
                            )
                            .clicked()
                        {
                            close_clicked = true;
                        }
                        if copied_active {
                            ui.label(RichText::new("已复制").size(12.0).color(pal.success));
                        }
                        if let Some((err, t)) = &self.copy_error {
                            if t.elapsed().as_secs_f32() < 4.5 {
                                ui.label(
                                    RichText::new(format!(
                                        "复制失败：{}",
                                        shorten_status(err, 32)
                                    ))
                                    .size(12.0)
                                    .color(pal.danger),
                                );
                            }
                        }
                    });
                    return;
                }

                // 原文输入框（可编辑，回车翻译）；复制按钮紧跟在「原文」标题右侧
                ui.horizontal(|ui| {
                    ui.label(RichText::new("原文").size(11.5).color(pal.muted));
                    if ui
                        .add_enabled(
                            !self.source_text.trim().is_empty(),
                            IconButton::new(AppIcon::Copy).min_size(Vec2::new(24.0, 22.0)),
                        )
                        .on_hover_text("复制原文")
                        .clicked()
                    {
                        copy_source_clicked = true;
                    }
                    let playing_source = tts_playing_idx == Some(TTS_SOURCE_INDEX);
                    let source_tts_icon = if playing_source {
                        AppIcon::Stop
                    } else {
                        AppIcon::Volume2
                    };
                    if ui
                        .add_enabled(
                            !self.source_text.trim().is_empty(),
                            IconButton::new(source_tts_icon)
                                .active(playing_source)
                                .min_size(Vec2::new(24.0, 22.0)),
                        )
                        .on_hover_text(if playing_source { "停止朗读原文" } else { "朗读原文" })
                        .clicked()
                    {
                        source_tts_clicked = true;
                    }
                    if copied_source_active {
                        ui.label(RichText::new("已复制").size(11.0).color(pal.success));
                    }
                    if let Some((text, color)) = status_for(TTS_SOURCE_INDEX) {
                        ui.add(
                            egui::Label::new(RichText::new(text).size(11.0).color(color))
                                .truncate(),
                        );
                    }
                    if let Some((err, t)) = &self.copy_error {
                        if t.elapsed().as_secs_f32() < 4.5 {
                            ui.label(
                                RichText::new(format!(
                                    "复制失败：{}",
                                    shorten_status(err, 32)
                                ))
                                .size(11.0)
                                .color(pal.danger),
                            );
                        }
                    }
                    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new("回车翻译 · Shift+Enter 换行")
                                .size(11.0)
                                .color(pal.muted),
                        );
                    });
                });
                let source_max_h = ((ui.available_height() - 40.0) * 0.28).clamp(48.0, 160.0);
                if self.focus_source_pending {
                    ui.memory_mut(|m| m.request_focus(edit_id));
                    self.focus_source_pending = false;
                }
                if !loading && ui.memory(|m| m.has_focus(edit_id)) {
                    enter_pressed = ui.input_mut(|i| {
                        i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                    });
                }
                egui::ScrollArea::vertical()
                    .id_salt("translate_popup_source")
                    .max_height(source_max_h)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.source_text)
                                .id(edit_id)
                                .desired_width(f32::INFINITY)
                                .desired_rows(2)
                                .hint_text("输入要翻译的文字，回车翻译（Shift+Enter 换行）"),
                        );
                    });
                ui.add_space(6.0);

                // 语言方向 + 转换按钮
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(&direction_text)
                            .size(12.5)
                            .color(pal.muted),
                    );
                    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(
                                !loading,
                                ActionButton::new("⇄ 切换")
                                    .min_size(Vec2::new(68.0, 24.0))
                                    .icon(false),
                            )
                            .clicked()
                        {
                            swap_clicked = true;
                        }
                    });
                });
                ui.add_space(2.0);

                // 结果区域：自适应高度（底部服务选择保留空间，不会被截断）
                let footer_reserve = if compare_enabled { 60.0 } else { 36.0 };
                let result_h = (ui.available_height() - footer_reserve).max(44.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), result_h),
                    Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        if let Some(err) = self.error.clone() {
                            egui::ScrollArea::vertical()
                                .id_salt("translate_popup_error")
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(err).size(14.0).color(pal.danger),
                                        )
                                        .selectable(true),
                                    );
                                });
                        } else if self.loading {
                            let text = if self.is_ocr {
                                if self.progress_label.is_empty() {
                                    "正在识别文字…".to_string()
                                } else {
                                    self.progress_label.clone()
                                }
                            } else {
                                "翻译中…".to_string()
                            };
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(RichText::new(text).size(14.0).color(pal.text));
                            });
                        } else if self.results.len() > 1 {
                            let wide = ui.available_width() >= 620.0;
                            if wide {
                                ui.columns(2, |cols| {
                                    for (i, col) in cols.iter_mut().enumerate() {
                                        if let Some(result) = self.results.get(i) {
                                            egui::ScrollArea::vertical()
                                                .id_salt(("translate_compare_col", i))
                                                .auto_shrink([false, false])
                                                .max_height(result_h.max(100.0))
                                                .show(col, |ui| {
                                                    let (copied, spoken) = draw_provider_result(
                                                        ui,
                                                        dark,
                                                        result,
                                                        status_for(i),
                                                        tts_playing_idx == Some(i),
                                                    );
                                                    if copied {
                                                        copy_index = Some(i);
                                                    }
                                                    if spoken {
                                                        tts_click_index = Some(i);
                                                    }
                                                });
                                        }
                                    }
                                });
                            } else {
                                egui::ScrollArea::vertical()
                                    .id_salt("translate_compare_stack")
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        for (i, result) in self.results.iter().enumerate() {
                                            if i > 0 {
                                                ui.add_space(8.0);
                                                let sep = egui::Rect::from_min_size(
                                                    ui.cursor().min,
                                                    Vec2::new(ui.available_width(), 1.0),
                                                );
                                                ui.painter().rect_filled(
                                                    sep,
                                                    CornerRadius::ZERO,
                                                    pal.border,
                                                );
                                                ui.add_space(8.0);
                                            }
                                            let (copied, spoken) = draw_provider_result(
                                                ui,
                                                dark,
                                                result,
                                                status_for(i),
                                                tts_playing_idx == Some(i),
                                            );
                                            if copied {
                                                copy_index = Some(i);
                                            }
                                            if spoken {
                                                tts_click_index = Some(i);
                                            }
                                        }
                                    });
                            }
                        } else if let Some(result) = self.results.first() {
                            egui::ScrollArea::vertical()
                                .id_salt("translate_popup_result")
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    let (copied, spoken) = draw_provider_result(
                                        ui,
                                        dark,
                                        result,
                                        status_for(0),
                                        tts_playing_idx == Some(0),
                                    );
                                    if copied {
                                        copy_index = Some(0);
                                    }
                                    if spoken {
                                        tts_click_index = Some(0);
                                    }
                                });
                        } else if self.is_panel {
                            ui.label(
                                RichText::new("输入文字后按回车翻译")
                                    .size(12.5)
                                    .color(pal.muted),
                            );
                        }
                    },
                );

                // 服务选择 / 对比翻译
                ui.add_space(2.0);
                let combo_max_h = (ui.ctx().content_rect().height() - 80.0).clamp(120.0, 280.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("翻译服务").size(12.0).color(pal.muted));
                    let combo_w = (ui.available_width() - 102.0).clamp(88.0, 220.0);
                    ui.add_enabled_ui(!loading, |ui| {
                        egui::ComboBox::from_id_salt("popup_provider")
                            .selected_text(provider_label(&current_provider))
                            .width(combo_w)
                            .height(combo_max_h)
                            .show_ui(ui, |ui| {
                                for (id, label) in all_providers() {
                                    if ui
                                        .selectable_label(current_provider == id, label)
                                        .clicked()
                                        && current_provider != id
                                    {
                                        new_provider = Some(id.to_string());
                                    }
                                }
                            });
                    });
                    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = if compare_enabled {
                            "关闭对比"
                        } else {
                            "对比翻译"
                        };
                        if ui
                            .add_enabled(
                                !loading,
                                ActionButton::new(label)
                                    .min_size(Vec2::new(84.0, 26.0))
                                    .icon(false),
                            )
                            .clicked()
                        {
                            toggle_compare = true;
                        }
                    });
                });
                if compare_enabled {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("对比服务").size(12.0).color(pal.muted));
                        let combo_w = (ui.available_width() - 6.0).clamp(88.0, 260.0);
                        ui.add_enabled_ui(!loading, |ui| {
                            egui::ComboBox::from_id_salt("popup_compare_provider")
                                .selected_text(provider_label(&compare_provider))
                                .width(combo_w)
                                .height(combo_max_h)
                                .show_ui(ui, |ui| {
                                    for (id, label) in all_providers() {
                                        if ui
                                            .selectable_label(compare_provider == id, label)
                                            .clicked()
                                            && compare_provider != id
                                        {
                                            new_compare_provider = Some(id.to_string());
                                        }
                                    }
                                });
                        });
                    });
                }

            });

        if toggled_pin {
            self.toggle_pin(hwnd);
        }
        if close_clicked {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        } else {
            let mut need_translate = enter_pressed;
            let force_refresh = false;
            if toggle_compare {
                self.compare_enabled = !self.compare_enabled;
                if self.compare_enabled && self.compare_provider == self.cfg.provider_preset {
                    self.compare_provider = default_compare_provider(&self.cfg.provider_preset);
                }
                self.persist_state(None, None);
                if !self.loading && !self.source_text.trim().is_empty() {
                    need_translate = true;
                }
            }
            if let Some(id) = new_provider {
                let old = self.cfg.provider_preset.clone();
                self.cfg.provider_preset = id.clone();
                if self.compare_provider == id {
                    self.compare_provider = if !old.is_empty() && old != id {
                        old
                    } else {
                        default_compare_provider(&id)
                    };
                }
                self.refresh_title();
                self.persist_state(None, None);
                if !self.loading && !self.source_text.trim().is_empty() {
                    need_translate = true;
                }
            }
            if let Some(id) = new_compare_provider {
                self.compare_provider = id;
                self.persist_state(None, None);
                if !self.loading && !self.source_text.trim().is_empty() {
                    need_translate = true;
                }
            }
            if swap_clicked {
                self.swap_languages();
                if !self.loading && !self.source_text.trim().is_empty() {
                    need_translate = true;
                }
            }
            if copy_clicked {
                match clipboard::write_text(&self.copy_text()) {
                    Ok(()) => {
                        self.copied = Some(Instant::now());
                        self.copy_error = None;
                        ctx.request_repaint();
                    }
                    Err(err) => {
                        self.copied = None;
                        self.copy_error = Some((err, Instant::now()));
                        ctx.request_repaint();
                    }
                }
            }
            if let Some(idx) = copy_index {
                if let Some(text) = self.results.get(idx).map(|r| r.text.clone()) {
                    match clipboard::write_text(&text) {
                        Ok(()) => {
                            self.result_feedback =
                                Some((idx, ResultFeedback::Copied, Instant::now()));
                            self.copy_error = None;
                        }
                        Err(err) => {
                            self.result_feedback =
                                Some((idx, ResultFeedback::CopyFailed(err), Instant::now()));
                        }
                    }
                    ctx.request_repaint();
                }
            }
            if copy_source_clicked {
                match clipboard::write_text(&self.source_text) {
                    Ok(()) => {
                        self.copied_source = Some(Instant::now());
                        self.copy_error = None;
                        ctx.request_repaint();
                    }
                    Err(err) => {
                        self.copied_source = None;
                        self.copy_error = Some((err, Instant::now()));
                        ctx.request_repaint();
                    }
                }
            }
            if let Some(idx) = tts_click_index {
                self.toggle_tts(&ctx, idx);
            }
            if source_tts_clicked {
                self.toggle_tts(&ctx, TTS_SOURCE_INDEX);
            }
            if need_translate && !self.loading && !self.source_text.trim().is_empty() {
                self.start_translate_task(&ctx, force_refresh);
            }
        }
        self.draw_resize_grip(ui);
        self.handle_close_rules(hwnd, &ctx);
    }
}

impl PopupApp {
    fn draw_resize_grip(&self, ui: &mut egui::Ui) {
        let screen = ui.ctx().content_rect();
        let rect = Rect::from_min_size(
            Pos2::new(screen.left(), screen.bottom() - 20.0),
            Vec2::splat(20.0),
        );
        let pointer = ui.input(|i| {
            i.pointer
                .interact_pos()
                .or_else(|| i.pointer.hover_pos())
        });
        let hovered = pointer.is_some_and(|p| rect.contains(p));
        if hovered {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeNeSw);
        }
        if hovered && ui.input(|i| i.pointer.primary_pressed()) {
            ui.ctx()
                .send_viewport_cmd(ViewportCommand::BeginResize(
                    egui::ResizeDirection::SouthWest,
                ));
        }
        let pal = palette(ui.visuals().dark_mode);
        let col = if hovered { pal.accent } else { pal.muted };
        let layer = egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique("zephin_translate_popup_grip"),
        );
        let painter = ui.ctx().layer_painter(layer);
        for i in 0..3 {
            let d = 4.0 + i as f32 * 4.0;
            painter.line_segment(
                [
                    Pos2::new(rect.left() + d, rect.bottom()),
                    Pos2::new(rect.left(), rect.bottom() - d),
                ],
                Stroke::new(1.4, col),
            );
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
}

fn global_escape_pressed() -> bool {
    unsafe { (GetAsyncKeyState(0x1B) & 0x8000u16 as i16) != 0 }
}

fn global_left_button_down() -> bool {
    unsafe { (GetAsyncKeyState(VK_LBUTTON.0 as i32) & 0x8000u16 as i16) != 0 }
}

fn cursor_pos() -> Option<POINT> {
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            Some(pt)
        } else {
            None
        }
    }
}

fn window_rect(hwnd: isize) -> Option<[i32; 4]> {
    if hwnd == 0 {
        return None;
    }
    unsafe {
        let mut rect = RECT::default();
        if GetWindowRect(HWND(hwnd as *mut core::ffi::c_void), &mut rect).is_ok() {
            Some([rect.left, rect.top, rect.right, rect.bottom])
        } else {
            None
        }
    }
}

fn current_rect_pos(hwnd: isize) -> Option<[f32; 2]> {
    window_rect(hwnd).map(|r| [r[0] as f32, r[1] as f32])
}

fn set_window_position(hwnd: isize, x: i32, y: i32) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let _ = SetWindowPos(
            HWND(hwnd as *mut core::ffi::c_void),
            Some(HWND_TOPMOST),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

fn set_topmost(hwnd: isize, topmost: bool) {
    if hwnd == 0 {
        return;
    }
    let insert_after = if topmost {
        HWND_TOPMOST
    } else {
        windows::Win32::UI::WindowsAndMessaging::HWND_NOTOPMOST
    };
    unsafe {
        let _ = SetWindowPos(
            HWND(hwnd as *mut core::ffi::c_void),
            Some(insert_after),
            0,
            0,
            0,
            0,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                | SWP_NOSIZE
                | SWP_NOACTIVATE,
        );
    }
}

#[derive(Debug, Clone, Copy)]
struct PopupMonitor {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
}

#[derive(Debug, Clone, Copy)]
struct PopupLayout {
    logical_pos: Pos2,
    logical_size: Vec2,
    phys_pos: [f32; 2],
    target_scale: f32,
}

/// 把物理矩形夹进目标显示器工作区（尺寸超过工作区时同步缩小）。
fn clamp_phys_rect(pos: [f32; 2], size_phys: [f32; 2], monitor: PopupMonitor) -> ([f32; 2], [f32; 2]) {
    let w = size_phys[0].min(monitor.w as f32).max(1.0);
    let h = size_phys[1].min(monitor.h as f32).max(1.0);
    let max_x = (monitor.x as f32 + monitor.w as f32 - w).max(monitor.x as f32);
    let max_y = (monitor.y as f32 + monitor.h as f32 - h).max(monitor.y as f32);
    (
        [
            pos[0].clamp(monitor.x as f32, max_x),
            pos[1].clamp(monitor.y as f32, max_y),
        ],
        [w, h],
    )
}

/// 计算弹窗首次显示时的物理坐标/逻辑坐标/逻辑尺寸：
/// - 有保存位置时以保存点所在显示器的工作区和保存时记录的缩放系数为准（混合 DPI 不错位）；
/// - 否则按锚点所在显示器的缩放系数定位并夹紧。
fn compute_popup_layout(
    state_pos: Option<[f32; 2]>,
    state_size: Option<[f32; 2]>,
    state_scale: Option<f32>,
    anchor: Option<[f32; 2]>,
    popup_position: &str,
    anchor_monitor: PopupMonitor,
    saved_monitor: Option<PopupMonitor>,
) -> PopupLayout {
    let base_logical = state_size
        .map(|s| Vec2::new(s[0].max(MIN_W), s[1].max(MIN_H)))
        .unwrap_or(Vec2::new(DEFAULT_W, DEFAULT_H));
    if let Some(pos) = state_pos {
        let target = saved_monitor.unwrap_or(anchor_monitor);
        let target_scale = target.scale.max(0.25);
        // 尺寸逻辑值是在保存时的显示器缩放系数下记录的，先还原成物理尺寸再按目标显示器换算
        let size_scale = state_scale
            .filter(|s| s.is_finite() && *s >= 0.25)
            .unwrap_or(target_scale);
        let phys_size = [base_logical.x * size_scale, base_logical.y * size_scale];
        let (clamped_pos, fitted_size) = clamp_phys_rect(pos, phys_size, target);
        return PopupLayout {
            logical_pos: Pos2::new(clamped_pos[0] / target_scale, clamped_pos[1] / target_scale),
            logical_size: Vec2::new(fitted_size[0] / target_scale, fitted_size[1] / target_scale),
            phys_pos: clamped_pos,
            target_scale,
        };
    }
    let m = anchor_monitor;
    let scale = m.scale.max(0.25);
    let win_w_px = base_logical.x * scale;
    let win_h_px = base_logical.y * scale;
    let phys_pos: [f32; 2] = if popup_position == "screen_top_right" {
        [
            m.x as f32 + m.w as f32 - win_w_px - 16.0 * scale,
            m.y as f32 + 16.0 * scale,
        ]
    } else if let Some([ax, ay]) = anchor {
        let mut x = ax + 14.0 * scale;
        let mut y = ay - win_h_px - 14.0 * scale;
        if y < m.y as f32 + 8.0 * scale {
            y = ay + 18.0 * scale;
        }
        x = x.clamp(
            m.x as f32 + 8.0 * scale,
            (m.x as f32 + m.w as f32 - win_w_px - 8.0 * scale).max(m.x as f32 + 8.0 * scale),
        );
        y = y.clamp(
            m.y as f32 + 8.0 * scale,
            (m.y as f32 + m.h as f32 - win_h_px - 8.0 * scale).max(m.y as f32 + 8.0 * scale),
        );
        [x, y]
    } else {
        [
            m.x as f32 + m.w as f32 - win_w_px - 16.0 * scale,
            m.y as f32 + 16.0 * scale,
        ]
    };
    PopupLayout {
        logical_pos: Pos2::new(phys_pos[0] / scale, phys_pos[1] / scale),
        logical_size: base_logical,
        phys_pos,
        target_scale: scale,
    }
}

fn monitor_geometry_physical(anchor: Option<[f32; 2]>) -> (i32, i32, i32, i32, f32) {
    let anchor_pt = anchor.or_else(|| cursor_pos().map(|pt| [pt.x as f32, pt.y as f32]));
    let monitor = anchor_pt
        .and_then(|[x, y]| xcap::Monitor::from_point(x as i32, y as i32).ok())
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

pub fn run_popup() -> i32 {
    let (job, job_path) = match read_job_from_env() {
        Ok(v) => v,
        Err(err) => {
            eprintln!("Zephin 翻译弹窗: {err}");
            return 2;
        }
    };
    cleanup_job_file(job_path.as_deref());
    let state = load_ui_state(&job.data_dir);
    let anchor = job.anchor;
    let (mx, my, mw, mh, scale) = monitor_geometry_physical(anchor);
    let anchor_monitor = PopupMonitor {
        x: mx,
        y: my,
        w: mw,
        h: mh,
        scale: scale.max(0.25),
    };
    // 保存位置所在显示器的工作区（物理像素）与缩放系数：独立于本次锚点所在显示器
    let saved_monitor = state.popup_pos.map(|pos| {
        let (x, y, w, h, s) =
            zephin_core::win::monitor_work_area_at_point(pos[0] as i32, pos[1] as i32);
        PopupMonitor {
            x,
            y,
            w,
            h,
            scale: s.max(0.25),
        }
    });
    let layout = compute_popup_layout(
        state.popup_pos,
        state.popup_size,
        state.popup_scale,
        anchor,
        &job.config.popup_position,
        anchor_monitor,
        saved_monitor,
    );
    let initial_pos = layout.phys_pos;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Zephin 翻译")
            .with_decorations(false)
            .with_always_on_top()
            .with_resizable(true)
            .with_min_inner_size(Vec2::new(MIN_W, MIN_H))
            .with_taskbar(false)
            .with_position(layout.logical_pos)
            .with_inner_size(layout.logical_size)
            .with_active(true),
        ..Default::default()
    };
    let dark = ThemeSync::new().dark();
    match eframe::run_native(
        "Zephin 翻译",
        options,
        Box::new(move |cc| {
            apply_theme(&cc.egui_ctx, dark);
            install_fonts(&cc.egui_ctx);
            Ok(Box::new(PopupApp::new(
                &cc.egui_ctx,
                job,
                state,
                initial_pos,
                layout.target_scale,
            )))
        }),
    ) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("Zephin 翻译弹窗启动失败: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(x: i32, y: i32, w: i32, h: i32, scale: f32) -> PopupMonitor {
        PopupMonitor { x, y, w, h, scale }
    }

    #[test]
    fn restored_popup_uses_saved_monitor_scale_not_anchor_scale() {
        // 上次在 125% 副屏（物理尺寸 400x400 逻辑 → 500x500 物理；保存 scale=1.25）
        // 本次锚点在 150% 主屏，仍应按保存点所在副屏的 1.25 换算，不能用锚点的 1.5
        let saved = monitor(2560, 0, 2560, 1400, 1.25);
        let anchor_m = monitor(0, 0, 2560, 1440, 1.5);
        let layout = compute_popup_layout(
            Some([3000.0, 200.0]),
            Some([400.0, 400.0]),
            Some(1.25),
            Some([100.0, 100.0]),
            "cursor",
            anchor_m,
            Some(saved),
        );
        assert!((layout.target_scale - 1.25).abs() < 1e-6);
        assert_eq!(layout.phys_pos, [3000.0, 200.0]);
        assert!((layout.logical_pos.x - 2400.0).abs() < 1e-3);
        assert!((layout.logical_size.x - 400.0).abs() < 1e-3);
        assert!((layout.logical_size.y - 400.0).abs() < 1e-3);
    }

    #[test]
    fn restored_popup_clamps_offscreen_position_into_work_area() {
        let saved = monitor(2560, 0, 2560, 1400, 1.25);
        let anchor_m = monitor(0, 0, 2560, 1440, 1.5);
        let layout = compute_popup_layout(
            Some([9000.0, 9000.0]),
            Some([460.0, 460.0]),
            Some(1.25),
            None,
            "cursor",
            anchor_m,
            Some(saved),
        );
        let phys_w = 460.0 * 1.25;
        let phys_h = 460.0 * 1.25;
        assert!((layout.phys_pos[0] - (2560.0 + 2560.0 - phys_w)).abs() < 1e-2);
        assert!((layout.phys_pos[1] - (0.0 + 1400.0 - phys_h)).abs() < 1e-2);
        assert!((layout.logical_size.x - 460.0).abs() < 1e-3);
    }

    #[test]
    fn restored_size_converted_when_monitor_scale_changed() {
        // 保存在 150% 屏的 400 逻辑尺寸，恢复到 125% 屏应保持物理 600px
        let saved = monitor(0, 0, 2560, 1400, 1.25);
        let layout = compute_popup_layout(
            Some([100.0, 100.0]),
            Some([400.0, 400.0]),
            Some(1.5),
            None,
            "cursor",
            saved,
            Some(saved),
        );
        assert!((layout.logical_size.x - 480.0).abs() < 1e-3);
        assert!((layout.phys_pos[0] - 100.0).abs() < 1e-6);
    }

    #[test]
    fn anchor_placement_uses_anchor_monitor_scale() {
        let anchor_m = monitor(0, 0, 1920, 1080, 1.5);
        let layout = compute_popup_layout(
            None,
            None,
            None,
            Some([500.0, 500.0]),
            "cursor",
            anchor_m,
            None,
        );
        assert!((layout.logical_size.x - DEFAULT_W).abs() < 1e-6);
        assert!((layout.phys_pos[0] - (500.0 + 14.0 * 1.5)).abs() < 1e-3);
        assert!((layout.logical_pos.x - layout.phys_pos[0] / 1.5).abs() < 1e-3);
    }
}
