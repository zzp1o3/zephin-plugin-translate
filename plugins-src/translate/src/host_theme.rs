//! 宿主主题同步：读取 Zephin 主程序 `<config_dir>/config.json` 中的 `general.theme`
//! （light / dark / system），让翻译插件各窗口跟随软件设置而不是只看系统主题。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use zephin_ui::theme::system_prefers_dark;

fn host_config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("ZEPHIN_CONFIG_DIR") {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("LOCALAPPDATA").map(|local| PathBuf::from(local).join("ZephinTool"))
}

pub fn host_prefers_dark() -> bool {
    if let Some(dir) = host_config_dir() {
        if let Ok(text) = std::fs::read_to_string(dir.join("config.json")) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                match value
                    .pointer("/general/theme")
                    .and_then(serde_json::Value::as_str)
                {
                    Some("dark") => return true,
                    Some("light") => return false,
                    _ => {}
                }
            }
        }
    }
    system_prefers_dark()
}

/// 周期检查宿主主题是否变化并同步 egui 视觉主题。
pub struct ThemeSync {
    dark: bool,
    last_check: Instant,
}

impl ThemeSync {
    pub fn new() -> Self {
        Self {
            dark: host_prefers_dark(),
            last_check: Instant::now(),
        }
    }

    pub fn dark(&self) -> bool {
        self.dark
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> bool {
        if self.last_check.elapsed() < Duration::from_millis(700) {
            return false;
        }
        self.last_check = Instant::now();
        let next = host_prefers_dark();
        if next != self.dark {
            self.dark = next;
            zephin_ui::theme::apply_theme(ctx, next);
            ctx.request_repaint();
            return true;
        }
        false
    }
}
