//! 功能按钮：浅色模式沿用 DawnUI SoftButton；深色模式使用深色内凹高光胶囊样式
//! （参考 Uiverse.io by dexter-st：星芒图标 + 顶部高光 + 底部主题色微光 + 悬停发光），
//! 并按按钮尺寸自适应图标/字号/内边距，避免小尺寸或窄面板下被截断。

use eframe::egui::{
    Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2, Widget,
};
use zephin_ui::theme::palette;
use zephin_ui::widgets::SoftButton;

#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    Normal,
    Primary,
    Danger,
}

pub struct ActionButton {
    text: String,
    kind: ActionKind,
    min_size: Vec2,
    icon: Option<bool>,
}

impl ActionButton {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: ActionKind::Normal,
            min_size: Vec2::ZERO,
            icon: None,
        }
    }

    pub fn primary(text: impl Into<String>) -> Self {
        Self {
            kind: ActionKind::Primary,
            ..Self::new(text)
        }
    }

    #[allow(dead_code)]
    pub fn danger(text: impl Into<String>) -> Self {
        Self {
            kind: ActionKind::Danger,
            ..Self::new(text)
        }
    }

    pub fn min_size(mut self, size: Vec2) -> Self {
        self.min_size = size;
        self
    }

    /// 强制显示/隐藏星芒图标；不调用时按尺寸自动决定。
    pub fn icon(mut self, show: bool) -> Self {
        self.icon = Some(show);
        self
    }
}

fn paint_sparkle(painter: &egui::Painter, center: Pos2, radius: f32, color: Color32) {
    if radius <= 1.0 {
        return;
    }
    let inner = radius * 0.28;
    let vertical = vec![
        Pos2::new(center.x, center.y - radius),
        Pos2::new(center.x + inner, center.y),
        Pos2::new(center.x, center.y + radius),
        Pos2::new(center.x - inner, center.y),
    ];
    let horizontal = vec![
        Pos2::new(center.x - radius, center.y),
        Pos2::new(center.x, center.y - inner),
        Pos2::new(center.x + radius, center.y),
        Pos2::new(center.x, center.y + inner),
    ];
    painter.add(egui::Shape::convex_polygon(vertical, color, Stroke::NONE));
    painter.add(egui::Shape::convex_polygon(horizontal, color, Stroke::NONE));
}

impl Widget for ActionButton {
    fn ui(self, ui: &mut egui::Ui) -> egui::Response {
        if !ui.visuals().dark_mode {
            let mut button = match self.kind {
                ActionKind::Normal => SoftButton::new(self.text),
                ActionKind::Primary => SoftButton::primary(self.text),
                ActionKind::Danger => SoftButton::danger(self.text),
            };
            button = button
                .small()
                .min_size(self.min_size)
                .corner_radius(CornerRadius::same(6));
            return button.ui(ui);
        }

        let dark = true;
        let pal = palette(dark);
        let enabled = ui.is_enabled();
        let avail = ui.available_size();
        let compact = (self.min_size.y > 0.0 && self.min_size.y <= 28.0)
            || (avail.y > 0.0 && avail.y <= 28.0);
        let show_icon = self.icon.unwrap_or_else(|| {
            self.min_size.x >= 56.0
                && self.text.chars().count() > 1
                && !self.text.starts_with('✕')
        });
        let font_size = if compact { 12.0 } else { 12.5 };
        let height = if self.min_size.y > 0.0 {
            self.min_size.y
        } else if compact {
            26.0
        } else {
            30.0
        };
        let pad_x = if compact { 9.0 } else { 12.0 };
        let icon_size = if show_icon {
            (height * 0.52).clamp(11.0, 16.0)
        } else {
            0.0
        };
        let icon_gap = if show_icon { 5.0 } else { 0.0 };

        // 宽度不足时优先缩小字号，避免文字/按钮被截断
        let base_color = if enabled {
            Color32::from_rgb(240, 241, 246)
        } else {
            pal.muted
        };
        let text_resp = self.text.clone();
        let make_galley = |ui: &egui::Ui, size: f32| {
            ui.painter().layout_no_wrap(
                text_resp.clone(),
                FontId::proportional(size),
                base_color,
            )
        };
        let mut galley = make_galley(ui, font_size);
        let mut desired_w = (galley.size().x + pad_x * 2.0 + icon_size + icon_gap)
            .max(self.min_size.x);
        if avail.x > 0.0 && avail.x.is_finite() && desired_w > avail.x {
            desired_w = avail.x;
        }
        let max_text_w = (desired_w - pad_x * 2.0 - icon_size - icon_gap).max(8.0);
        if galley.size().x > max_text_w {
            let mut size = font_size - 0.5;
            while size >= 9.0 {
                let g = make_galley(ui, size);
                galley = g;
                if galley.size().x <= max_text_w {
                    break;
                }
                size -= 0.5;
            }
        }
        desired_w = (galley.size().x + pad_x * 2.0 + icon_size + icon_gap)
            .max(self.min_size.x);
        if avail.x > 0.0 && avail.x.is_finite() && desired_w > avail.x {
            desired_w = avail.x;
        }
        let desired = Vec2::new(desired_w, height);
        let (rect, response) = ui.allocate_exact_size(desired, Sense::click());
        if !ui.is_rect_visible(rect) {
            return response;
        }

        let hovered = response.hovered() && enabled;
        let pressed = response.is_pointer_button_down_on() && enabled;
        if hovered {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let painter = ui.painter();
        let radius = rect.height() * 0.5;
        let accent = match self.kind {
            ActionKind::Danger => pal.danger,
            _ => pal.accent,
        };

        // 外层投影 + 悬停发光
        painter.add(
            egui::epaint::Shadow {
                offset: [0, 3],
                blur: 7,
                spread: 0,
                color: Color32::from_black_alpha(120),
            }
            .as_shape(rect, radius),
        );
        if hovered && enabled {
            let pulse = 0.5 + 0.5 * (ui.input(|i| i.time) as f32 * 4.0).sin();
            let glow_a = (26.0 + pulse * 26.0) as u8;
            painter.add(
                egui::epaint::Shadow {
                    offset: [0, 0],
                    blur: 10,
                    spread: 0,
                    color: Color32::from_rgba_unmultiplied(
                        accent.r(),
                        accent.g(),
                        accent.b(),
                        glow_a,
                    ),
                }
                .as_shape(rect, radius),
            );
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(80));
        }

        let base_fill = if !enabled {
            Color32::from_rgb(20, 21, 25)
        } else if pressed {
            Color32::from_rgb(18, 30, 42)
        } else if hovered {
            match self.kind {
                ActionKind::Danger => Color32::from_rgb(32, 18, 22),
                _ => Color32::from_rgb(21, 24, 31),
            }
        } else {
            Color32::from_rgb(16, 16, 18)
        };
        let border = if !enabled {
            Color32::from_white_alpha(18)
        } else if pressed {
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 190)
        } else if hovered {
            match self.kind {
                ActionKind::Primary | ActionKind::Danger => {
                    Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 170)
                }
                ActionKind::Normal => Color32::from_white_alpha(90),
            }
        } else {
            match self.kind {
                ActionKind::Primary => {
                    Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 110)
                }
                ActionKind::Danger => {
                    Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 85)
                }
                ActionKind::Normal => Color32::from_white_alpha(36),
            }
        };

        let inner = rect.shrink(1.0);
        painter.rect_filled(inner, radius, base_fill);
        // 顶部高光带
        let sheen_rect = Rect::from_min_max(
            inner.min,
            Pos2::new(inner.max.x, inner.min.y + inner.height() * 0.45),
        );
        let sheen = if !enabled {
            Color32::from_white_alpha(6)
        } else if hovered {
            Color32::from_white_alpha(18)
        } else {
            Color32::from_white_alpha(10)
        };
        painter
            .with_clip_rect(sheen_rect)
            .rect_filled(inner, radius, sheen);
        // 底部主题色微光
        let wash_rect = Rect::from_min_max(
            Pos2::new(inner.min.x, inner.max.y - inner.height() * 0.42),
            inner.max,
        );
        let wash_alpha = if !enabled {
            0
        } else if pressed {
            46
        } else if hovered {
            30
        } else {
            14
        };
        if wash_alpha > 0 {
            painter.with_clip_rect(wash_rect).rect_filled(
                inner,
                radius,
                Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), wash_alpha),
            );
        }
        painter.rect_stroke(
            inner,
            radius,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );

        let content_left = rect.left() + pad_x;
        if show_icon {
            let star_center = Pos2::new(content_left + icon_size * 0.5, rect.center().y);
            let star_color = if !enabled {
                pal.muted
            } else if hovered {
                Color32::WHITE
            } else {
                Color32::from_rgb(232, 233, 240)
            };
            let r = icon_size * 0.5;
            paint_sparkle(painter, star_center, r, star_color);
            // 两个小星点（对应参考样式的双小星）
            paint_sparkle(
                painter,
                Pos2::new(star_center.x + r * 0.72, star_center.y - r * 0.62),
                r * 0.32,
                Color32::from_rgba_unmultiplied(
                    star_color.r(),
                    star_color.g(),
                    star_color.b(),
                    216,
                ),
            );
            paint_sparkle(
                painter,
                Pos2::new(star_center.x - r * 0.62, star_center.y + r * 0.68),
                r * 0.24,
                Color32::from_rgba_unmultiplied(
                    star_color.r(),
                    star_color.g(),
                    star_color.b(),
                    190,
                ),
            );
        }
        let text_left = content_left + icon_size + icon_gap;
        let text_pos = Pos2::new(
            text_left,
            rect.center().y - galley.size().y * 0.5,
        );
        let text_color = if !enabled {
            pal.muted
        } else if hovered {
            Color32::WHITE
        } else {
            base_color
        };
        painter
            .with_clip_rect(rect.shrink(2.0))
            .galley(text_pos, galley, text_color);
        response
    }
}

/// 平滑线性图标（Lucide 风格 SVG，经 resvg 栅格化缓存）。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum AppIcon {
    Pin,
    Copy,
    Close,
    Volume2,
    Stop,
}

impl AppIcon {
    fn svg(self) -> &'static str {
        match self {
            AppIcon::Pin => r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 17v5"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z"/></svg>"##,
            AppIcon::Copy => r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="14" height="14" x="8" y="8" rx="2" ry="2"/><path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2"/></svg>"##,
            AppIcon::Close => r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6 6 18"/><path d="m6 6 12 12"/></svg>"##,
            AppIcon::Volume2 => r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M11 4.702a.705.705 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.705.705 0 0 0 11 19.298z"/><path d="M16 9a5 5 0 0 1 0 6"/><path d="M19.364 18.364a9 9 0 0 0 0-12.728"/></svg>"##,
            AppIcon::Stop => r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="18" height="18" x="3" y="3" rx="2"/></svg>"##,
        }
    }

    fn texture_id(self) -> egui::Id {
        egui::Id::unique(("zephin_translate_action_icon", self as u8))
    }
}

fn icon_texture(ctx: &egui::Context, icon: AppIcon) -> Option<egui::TextureHandle> {
    let id = icon.texture_id();
    if let Some(tex) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return Some(tex);
    }
    let svg = icon.svg().replace("currentColor", "#ffffff");
    let tree = resvg::usvg::Tree::from_str(&svg, &resvg::usvg::Options::default()).ok()?;
    let size = 96u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size)?;
    let ts = resvg::tiny_skia::Transform::from_scale(size as f32 / 24.0, size as f32 / 24.0);
    resvg::render(&tree, ts, &mut pixmap.as_mut());
    let image = egui::ColorImage::from_rgba_premultiplied(
        [size as usize, size as usize],
        pixmap.data(),
    );
    let texture = ctx.load_texture(
        format!("zephin_translate_icon_{:?}", icon),
        image,
        egui::TextureOptions::LINEAR,
    );
    ctx.data_mut(|d| d.insert_temp(id, texture.clone()));
    Some(texture)
}

pub struct IconButton {
    icon: AppIcon,
    min_size: Vec2,
    active: bool,
    danger: bool,
}

impl IconButton {
    pub fn new(icon: AppIcon) -> Self {
        Self {
            icon,
            min_size: Vec2::new(26.0, 24.0),
            active: false,
            danger: false,
        }
    }

    pub fn min_size(mut self, size: Vec2) -> Self {
        self.min_size = size;
        self
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    #[allow(dead_code)]
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
}

impl Widget for IconButton {
    fn ui(self, ui: &mut egui::Ui) -> egui::Response {
        let dark = ui.visuals().dark_mode;
        let pal = palette(dark);
        let enabled = ui.is_enabled();
        let desired = Vec2::new(
            self.min_size.x.max(24.0),
            self.min_size.y.max(22.0),
        );
        let (rect, response) = ui.allocate_exact_size(desired, Sense::click());
        if !ui.is_rect_visible(rect) {
            return response;
        }
        let hovered = response.hovered() && enabled;
        let pressed = response.is_pointer_button_down_on() && enabled;
        if hovered {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let painter = ui.painter();
        let radius = rect.height() * 0.5;
        let accent = if self.danger { pal.danger } else { pal.accent };

        if dark {
            painter.add(
                egui::epaint::Shadow {
                    offset: [0, 3],
                    blur: 7,
                    spread: 0,
                    color: Color32::from_black_alpha(120),
                }
                .as_shape(rect, radius),
            );
            if (hovered || self.active) && enabled {
                let pulse = 0.5 + 0.5 * (ui.input(|i| i.time) as f32 * 4.0).sin();
                let glow_a = if self.active {
                    (34.0 + pulse * 24.0) as u8
                } else {
                    (24.0 + pulse * 22.0) as u8
                };
                painter.add(
                    egui::epaint::Shadow {
                        offset: [0, 0],
                        blur: 10,
                        spread: 0,
                        color: Color32::from_rgba_unmultiplied(
                            accent.r(),
                            accent.g(),
                            accent.b(),
                            glow_a,
                        ),
                    }
                    .as_shape(rect, radius),
                );
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(80));
            }
            let base_fill = if !enabled {
                Color32::from_rgb(20, 21, 25)
            } else if pressed {
                Color32::from_rgb(18, 30, 42)
            } else if hovered {
                Color32::from_rgb(21, 24, 31)
            } else {
                Color32::from_rgb(16, 16, 18)
            };
            let border = if !enabled {
                Color32::from_white_alpha(18)
            } else if self.active {
                Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 190)
            } else if pressed {
                Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 190)
            } else if hovered {
                Color32::from_white_alpha(90)
            } else {
                Color32::from_white_alpha(36)
            };
            let inner = rect.shrink(1.0);
            painter.rect_filled(inner, radius, base_fill);
            let sheen_rect = Rect::from_min_max(
                inner.min,
                Pos2::new(inner.max.x, inner.min.y + inner.height() * 0.45),
            );
            painter.with_clip_rect(sheen_rect).rect_filled(
                inner,
                radius,
                Color32::from_white_alpha(if hovered { 18 } else { 10 }),
            );
            let wash_rect = Rect::from_min_max(
                Pos2::new(inner.min.x, inner.max.y - inner.height() * 0.42),
                inner.max,
            );
            let wash_alpha = if !enabled {
                0
            } else if self.active {
                34
            } else if hovered {
                26
            } else {
                12
            };
            if wash_alpha > 0 {
                painter.with_clip_rect(wash_rect).rect_filled(
                    inner,
                    radius,
                    Color32::from_rgba_unmultiplied(
                        accent.r(),
                        accent.g(),
                        accent.b(),
                        wash_alpha,
                    ),
                );
            }
            painter.rect_stroke(
                inner,
                radius,
                Stroke::new(1.0, border),
                StrokeKind::Inside,
            );
        } else {
            let fill = if !enabled {
                pal.input_bg
            } else if self.active {
                pal.accent
            } else if pressed {
                pal.card_hover
            } else {
                Color32::from_rgb(228, 235, 246)
            };
            painter.rect_filled(rect, radius, fill);
            if hovered && !self.active {
                painter.rect_stroke(
                    rect,
                    radius,
                    Stroke::new(
                        1.0,
                        Color32::from_rgba_unmultiplied(
                            pal.accent.r(),
                            pal.accent.g(),
                            pal.accent.b(),
                            150,
                        ),
                    ),
                    StrokeKind::Inside,
                );
            }
        }

        let icon_color = if !enabled {
            pal.muted
        } else if dark {
            if self.active {
                accent
            } else if hovered {
                Color32::WHITE
            } else {
                Color32::from_rgb(232, 233, 240)
            }
        } else if self.active {
            pal.on_accent
        } else {
            pal.text
        };
        let icon_size = (rect.height() * 0.56).clamp(11.0, 17.0);
        let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(icon_size));
        if let Some(tex) = icon_texture(ui.ctx(), self.icon) {
            painter.image(
                tex.id(),
                icon_rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                icon_color,
            );
        }
        response
    }
}
