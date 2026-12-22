//! Zephin 翻译插件主进程：JSON-RPC 2.0 over stdio 与宿主通信；
//! 负责划词鼠标钩子、模型下载入口，以及拉起独立的弹窗 / 截图覆盖层子进程。

mod action_ui;
mod ai_models;
mod clipboard;
mod config;
mod edge_drm;
mod history;
mod hook;
mod host_theme;
mod http;
mod ipc_lock;
mod job;
mod md5;
mod models;
mod ocr;
mod overlay;
mod popup;
mod providers;
mod sha256;
mod silent_ocr;
mod toast;
mod translate;
mod tts;

use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use config::{Config, PLUGIN_ID};
use hook::PopupLaunch;
use job::JobSpec;

struct OverlayChild {
    child: Child,
    /// 覆盖层任务类型：选区完成后覆盖层写回结果文件，主进程按类型决定后续
    /// （"ocr_text" 拉译文弹窗；"screenshot_ocr_copy" 静默 OCR 直接复制）
    kind: String,
    followup_result: Option<PathBuf>,
}

struct PopupChild {
    child: Child,
    kind: String,
    inbox: PathBuf,
}

struct Runner {
    config: Arc<Mutex<Config>>,
    data_dir: PathBuf,
    /// 宿主共享资源目录（OCR 模型）；默认由 data_dir 推导，可由 initialize 的 shared_dir 覆盖
    shared_dir: PathBuf,
    children: Vec<Child>,
    popup_children: Vec<PopupChild>,
    overlay_children: Vec<OverlayChild>,
    popup_tx: mpsc::Sender<PopupLaunch>,
    popup_rx: mpsc::Receiver<PopupLaunch>,
    hook_started: bool,
}

impl Runner {
    fn new() -> Self {
        let (popup_tx, popup_rx) = mpsc::channel();
        Self {
            config: Arc::new(Mutex::new(Config::default())),
            data_dir: PathBuf::from("plugin-state"),
            shared_dir: PathBuf::from("shared"),
            children: Vec::new(),
            popup_children: Vec::new(),
            overlay_children: Vec::new(),
            popup_tx,
            popup_rx,
            hook_started: false,
        }
    }

    fn update_settings(&mut self, value: &Value) {
        let cfg = Config::from_value(value);
        let limit = cfg.history_limit;
        if let Ok(mut guard) = self.config.lock() {
            *guard = cfg;
        }
        // 存储数量调小后立即裁剪已有历史（跨进程锁 + 原子写，由 history 模块统一处理）
        let data_dir = self.data_dir.display().to_string();
        history::trim_history(&data_dir, limit);
    }

    fn ensure_hook(&mut self) {
        if self.hook_started {
            return;
        }
        self.hook_started = true;
        hook::spawn_selection_worker(self.config.clone(), self.popup_tx.clone());
    }

    fn config_snapshot(&self) -> Config {
        self.config
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    fn poll_children(&mut self) {
        let retain_dead = |children: &mut Vec<Child>| {
            children.retain_mut(|child| match child.try_wait() {
                Ok(Some(_)) => false,
                Ok(None) => true,
                Err(_) => false,
            });
        };
        self.prune_popup_children();
        retain_dead(&mut self.children);

        // 截图选区覆盖层退出后：若写回了结果文件，说明用户框选了区域；
        // 主进程按覆盖层任务类型分发（"ocr_text" 拉译文弹窗，"screenshot_ocr_copy" 静默复制）。
        let mut followups: Vec<(String, PathBuf)> = Vec::new();
        let mut i = 0;
        while i < self.overlay_children.len() {
            let exited = match self.overlay_children[i].child.try_wait() {
                Ok(Some(_)) => true,
                Ok(None) => false,
                Err(_) => true,
            };
            if exited {
                let entry = self.overlay_children.remove(i);
                if let Some(path) = entry.followup_result {
                    followups.push((entry.kind, path));
                }
            } else {
                i += 1;
            }
        }
        for (kind, path) in followups {
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let _ = std::fs::remove_file(&path);
            let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let Some(image_path) = value.get("image_path").and_then(Value::as_str) else {
                continue;
            };
            let anchor = value
                .get("anchor")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    Some([
                        arr.first()?.as_f64()? as f32,
                        arr.get(1)?.as_f64()? as f32,
                    ])
                });
            if kind == "screenshot_ocr_copy" {
                // 静默 OCR：不弹任何窗口，后台线程 OCR 后直接写剪贴板；失败时弹小提示条
                silent_ocr::spawn(
                    image_path.to_string(),
                    anchor,
                    self.config_snapshot(),
                    self.shared_dir.display().to_string(),
                    self.data_dir.display().to_string(),
                );
                continue;
            }
            let job = JobSpec {
                kind: "ocr_text".into(),
                text: None,
                anchor,
                image_path: Some(image_path.to_string()),
                data_dir: self.data_dir.display().to_string(),
                shared_dir: self.shared_dir.display().to_string(),
                config: self.config_snapshot(),
                error: None,
                result_path: None,
            };
            if let Err(err) = self.spawn_popup(job) {
                let _ = std::fs::remove_file(image_path);
                eprintln!("截图 OCR 译文弹窗启动失败: {err}");
            }
        }
    }

    fn kill_list(children: &mut Vec<Child>) {
        for child in children.iter_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        children.clear();
    }

    fn kill_popup_list(children: &mut Vec<PopupChild>) {
        for entry in children.drain(..) {
            let mut entry = entry;
            let _ = entry.child.kill();
            let _ = entry.child.wait();
            let _ = std::fs::remove_file(&entry.inbox);
        }
    }

    fn prune_popup_children(&mut self) {
        let mut i = 0;
        while i < self.popup_children.len() {
            let dead = match self.popup_children[i].child.try_wait() {
                Ok(None) => false,
                _ => true,
            };
            if dead {
                let entry = self.popup_children.remove(i);
                let _ = std::fs::remove_file(&entry.inbox);
            } else {
                i += 1;
            }
        }
    }

    /// 打开或复用译文弹窗：已有划词/OCR/直接面板窗口时，将新任务投递到其 inbox 原地刷新，
    /// 避免置顶面板被重新打开成第二个窗口。
    fn spawn_popup(&mut self, job: JobSpec) -> Result<String, String> {
        self.prune_popup_children();
        let kind = job.kind.clone();
        let reusable = matches!(kind.as_str(), "translate" | "ocr_text" | "panel");
        if reusable {
            if let Some(existing) = self.popup_children.iter().find(|p| {
                matches!(p.kind.as_str(), "translate" | "ocr_text" | "panel")
            }) {
                return job::write_inbox_job(&existing.inbox, &job).map(|_| String::new());
            }
        }
        Self::kill_popup_list(&mut self.popup_children);
        let inbox = job::new_inbox_path()?;
        let path = job::write_job(&job).map_err(|e| {
            let _ = std::fs::remove_file(&inbox);
            e
        })?;
        let exe = std::env::current_exe().map_err(|e| format!("获取插件路径失败：{e}"))?;
        let mut cmd = Command::new(exe);
        cmd.arg("--popup")
            .env(job::JOB_ENV, &path)
            .env(job::INBOX_ENV, &inbox)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let child = cmd.spawn().map_err(|e| {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(&inbox);
            format!("启动窗口进程失败：{e}")
        })?;
        self.popup_children.push(PopupChild {
            child,
            kind,
            inbox,
        });
        Ok(String::new())
    }

    fn kill_overlay_list(children: &mut Vec<OverlayChild>) {
        for mut entry in children.drain(..) {
            let _ = entry.child.kill();
            let _ = entry.child.wait();
            if let Some(path) = entry.followup_result {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn spawn_worker(&mut self, mode: &str, job: JobSpec) -> Result<String, String> {
        let followup = job.result_path.as_ref().map(PathBuf::from);
        if mode == "--overlay" {
            // 先结束旧的覆盖层再启动新进程，避免新进程抓屏时把旧覆盖层一起截进去
            Self::kill_overlay_list(&mut self.overlay_children);
        }
        let path = job::write_job(&job)?;
        let exe = std::env::current_exe().map_err(|e| format!("获取插件路径失败：{e}"))?;
        let mut cmd = Command::new(exe);
        cmd.arg(mode)
            .env(job::JOB_ENV, &path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let child = cmd.spawn().map_err(|e| {
            let _ = std::fs::remove_file(&path);
            if let Some(path) = &followup {
                let _ = std::fs::remove_file(path);
            }
            format!("启动窗口进程失败：{e}")
        })?;
        match mode {
            "--overlay" => {
                self.overlay_children.push(OverlayChild {
                    child,
                    kind: job.kind.clone(),
                    followup_result: followup,
                });
            }
            _ => self.children.push(child),
        }
        Ok(String::new())
    }

    fn launch_popup(&mut self, launch: PopupLaunch) -> Result<String, String> {
        if launch.error.is_none() && launch.text.trim().is_empty() {
            return Ok("没有可翻译的文字".into());
        }
        let job = JobSpec {
            kind: "translate".into(),
            text: if launch.text.trim().is_empty() {
                None
            } else {
                Some(launch.text)
            },
            anchor: launch.anchor,
            image_path: None,
            data_dir: self.data_dir.display().to_string(),
            shared_dir: self.shared_dir.display().to_string(),
            config: self.config_snapshot(),
            error: launch.error,
            result_path: None,
        };
        self.spawn_popup(job)?;
        Ok(String::new())
    }

    fn invoke(&mut self, command: &str) -> Value {
        let cfg = self.config_snapshot();
        let data_dir = self.data_dir.display().to_string();
        let shared_dir = self.shared_dir.display().to_string();
        match command {
            "translate_selection" => {
                hook::trigger_selection_translate(self.config.clone(), self.popup_tx.clone());
                json!({ "ok": true, "message": "正在翻译选中文字" })
            }
            "open_panel" => {
                self.poll_children();
                let job = JobSpec {
                    kind: "panel".into(),
                    text: None,
                    anchor: None,
                    image_path: None,
                    data_dir,
                    shared_dir,
                    config: cfg,
                    error: None,
                    result_path: None,
                };
                match self.spawn_popup(job) {
                    Ok(_) => json!({ "ok": true, "message": "翻译面板已打开" }),
                    Err(err) => json!({ "ok": false, "message": err }),
                }
            }
            "screenshot_translate" => {
                self.poll_children();
                if !self.overlay_children.is_empty() {
                    return json!({ "ok": true, "message": "截图翻译窗口已打开" });
                }
                let job = JobSpec {
                    kind: "overlay_translate".into(),
                    text: None,
                    anchor: None,
                    image_path: None,
                    data_dir,
                    shared_dir,
                    config: cfg,
                    error: None,
                    result_path: None,
                };
                match self.spawn_worker("--overlay", job) {
                    Ok(_) => json!({ "ok": true, "message": "请在截图上框选要翻译的区域" }),
                    Err(err) => json!({ "ok": false, "message": err }),
                }
            }
            "screenshot_ocr" => {
                self.poll_children();
                if !self.overlay_children.is_empty() {
                    return json!({ "ok": true, "message": "截图翻译窗口已打开" });
                }
                let result_path = match job::new_result_path() {
                    Ok(p) => p.display().to_string(),
                    Err(err) => return json!({ "ok": false, "message": err }),
                };
                let job = JobSpec {
                    kind: "ocr_text".into(),
                    text: None,
                    anchor: None,
                    image_path: None,
                    data_dir,
                    shared_dir,
                    config: cfg,
                    error: None,
                    result_path: Some(result_path),
                };
                match self.spawn_worker("--overlay", job) {
                    Ok(_) => json!({ "ok": true, "message": "请在截图上框选要 OCR 翻译的区域" }),
                    Err(err) => json!({ "ok": false, "message": err }),
                }
            }
            "screenshot_ocr_copy" => {
                // 静默 OCR：框选后识别文字直接复制进剪贴板，不弹翻译界面
                self.poll_children();
                if !self.overlay_children.is_empty() {
                    return json!({ "ok": true, "message": "截图窗口已打开" });
                }
                let result_path = match job::new_result_path() {
                    Ok(p) => p.display().to_string(),
                    Err(err) => return json!({ "ok": false, "message": err }),
                };
                let job = JobSpec {
                    kind: "screenshot_ocr_copy".into(),
                    text: None,
                    anchor: None,
                    image_path: None,
                    data_dir,
                    shared_dir,
                    config: cfg,
                    error: None,
                    result_path: Some(result_path),
                };
                match self.spawn_worker("--overlay", job) {
                    Ok(_) => json!({ "ok": true, "message": "请在截图上框选要复制的文字" }),
                    Err(err) => json!({ "ok": false, "message": err }),
                }
            }
            "test_connection" => {
                let job = JobSpec {
                    kind: "test".into(),
                    text: None,
                    anchor: None,
                    image_path: None,
                    data_dir,
                    shared_dir,
                    config: cfg,
                    error: None,
                    result_path: None,
                };
                match self.spawn_popup(job) {
                    Ok(_) => json!({ "ok": true, "message": "正在测试翻译连接…" }),
                    Err(err) => json!({ "ok": false, "message": err }),
                }
            }
            "download_ocr" => {
                let job = JobSpec {
                    kind: "download_ocr".into(),
                    text: None,
                    anchor: None,
                    image_path: None,
                    data_dir,
                    shared_dir,
                    config: cfg,
                    error: None,
                    result_path: None,
                };
                match self.spawn_popup(job) {
                    Ok(_) => json!({ "ok": true, "message": "开始下载 / 校验 OCR 模型" }),
                    Err(err) => json!({ "ok": false, "message": err }),
                }
            }
            "selftest" => {
                let model = self.config_snapshot().ocr_model_key();
                let presence = models::model_present(&shared_dir, &data_dir, model);
                json!({
                    "ok": models::is_worker_present(&shared_dir),
                    "worker": models::worker_path(&shared_dir).map(|p| p.display().to_string()).unwrap_or_default(),
                    "ocr_model": model,
                    "ocr_model_present": presence,
                    "plugin_id": PLUGIN_ID,
                })
            }
            other => json!({ "ok": false, "message": format!("未知命令: {other}") }),
        }
    }
}

fn respond_result(id: &Value, result: Value) {
    let msg = json!({ "jsonrpc": "2.0", "id": id, "result": result });
    println!("{msg}");
    let _ = std::io::stdout().flush();
}

fn respond_error(id: &Value, code: i32, message: &str) {
    let msg = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } });
    println!("{msg}");
    let _ = std::io::stdout().flush();
}

fn run_server() -> i32 {
    let mut runner = Runner::new();
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    loop {
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(line) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let has_id = msg.get("id").is_some();
                match method {
                    "initialize" => {
                        let mut data_changed = false;
                        if let Some(dir) = params.get("data_dir").and_then(Value::as_str) {
                            if !dir.trim().is_empty() {
                                runner.data_dir = PathBuf::from(dir);
                                data_changed = true;
                            }
                        }
                        match params.get("shared_dir").and_then(Value::as_str) {
                            Some(dir) if !dir.trim().is_empty() => {
                                runner.shared_dir = PathBuf::from(dir);
                            }
                            _ if data_changed => {
                                // 旧宿主未传 shared_dir：默认 <data_dir>/../shared
                                runner.shared_dir = PathBuf::from(job::default_shared_dir(
                                    &runner.data_dir.display().to_string(),
                                ));
                            }
                            _ => {}
                        }
                        if let Some(settings) = params.get("settings") {
                            runner.update_settings(settings);
                        }
                        runner.ensure_hook();
                        if has_id {
                            respond_result(
                                &id,
                                json!({
                                    "ok": true,
                                    "protocol_version": 1,
                                    "plugin_id": PLUGIN_ID,
                                    "version": env!("CARGO_PKG_VERSION")
                                }),
                            );
                        }
                    }
                    "activate" => {
                        runner.ensure_hook();
                        if has_id {
                            respond_result(&id, json!({ "ok": true }));
                        }
                    }
                    "deactivate" => {
                        Runner::kill_popup_list(&mut runner.popup_children);
                        Runner::kill_overlay_list(&mut runner.overlay_children);
                        if has_id {
                            respond_result(&id, json!({ "ok": true }));
                        }
                    }
                    "settings_changed" => {
                        if let Some(settings) = params.get("settings") {
                            runner.update_settings(settings);
                        }
                        if has_id {
                            respond_result(&id, json!({ "ok": true }));
                        }
                    }
                    "invoke" => {
                        let command = params
                            .get("command")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let result = runner.invoke(command);
                        if has_id {
                            respond_result(&id, result);
                        }
                    }
                    "shutdown" => {
                        Runner::kill_popup_list(&mut runner.popup_children);
                        Runner::kill_overlay_list(&mut runner.overlay_children);
                        if has_id {
                            respond_result(&id, json!({ "ok": true }));
                        }
                        break;
                    }
                    _ => {
                        if has_id {
                            respond_error(&id, -32601, &format!("Method not found: {method}"));
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                runner.poll_children();
                while let Ok(launch) = runner.popup_rx.try_recv() {
                    if let Err(err) = runner.launch_popup(launch) {
                        eprintln!("划词翻译弹窗启动失败: {err}");
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Runner::kill_popup_list(&mut runner.popup_children);
                Runner::kill_overlay_list(&mut runner.overlay_children);
                break;
            }
        }
    }
    Runner::kill_popup_list(&mut runner.popup_children);
    Runner::kill_overlay_list(&mut runner.overlay_children);
    Runner::kill_list(&mut runner.children);
    0
}

fn selftest_cli() -> i32 {
    let mut runner = Runner::new();
    let result = runner.invoke("selftest");
    println!("{result}");
    if result.get("ok").and_then(Value::as_bool) == Some(true) {
        0
    } else {
        2
    }
}

/// 内部诊断：直接对图片跑一次「OCR worker 客户端 + 段落分块」，不涉及截屏/窗口。
fn ocr_test_cli(args: &[String]) -> i32 {
    let mut image: Option<PathBuf> = None;
    let mut data_dir = PathBuf::from("plugin-state");
    let mut shared_dir: Option<PathBuf> = None;
    let mut model = String::from("tiny");
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--image" => image = it.next().map(PathBuf::from),
            "--data-dir" => {
                if let Some(dir) = it.next() {
                    data_dir = PathBuf::from(dir);
                }
            }
            "--shared-dir" => {
                if let Some(dir) = it.next() {
                    shared_dir = Some(PathBuf::from(dir));
                }
            }
            "--model" => {
                if let Some(m) = it.next() {
                    model = m.clone();
                }
            }
            other => {
                eprintln!("未知参数：{other}");
                return 2;
            }
        }
    }
    let Some(image) = image else {
        eprintln!("用法：plugin.exe --ocr-test --image <png> [--data-dir <dir>] [--shared-dir <dir>] [--model tiny|small]");
        return 2;
    };
    let data_dir_str = data_dir.display().to_string();
    let shared_dir_str = shared_dir
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| job::default_shared_dir(&data_dir_str));
    let models = match models::ensure_model(&shared_dir_str, &data_dir_str, &model, |_, _, _| {}) {
        Ok(m) => m,
        Err(err) => {
            println!("{}", json!({ "ok": false, "error": err }));
            return 2;
        }
    };
    let worker = match models::ensure_worker(&shared_dir_str) {
        Ok(w) => w,
        Err(err) => {
            println!("{}", json!({ "ok": false, "error": err }));
            return 2;
        }
    };
    match ocr::run_ocr(&worker, &models, &image) {
        Ok(result) => {
            let blocks = ocr::group_blocks(&result.lines);
            let block_json: Vec<Value> = blocks
                .iter()
                .map(|b| {
                    json!({
                        "text": b.text(),
                        "bounds": b.bounds,
                    })
                })
                .collect();
            println!(
                "{}",
                json!({
                    "ok": true,
                    "line_count": result.lines.len(),
                    "lines": result.lines,
                    "blocks": block_json,
                })
            );
            0
        }
        Err(err) => {
            println!("{}", json!({ "ok": false, "error": err }));
            2
        }
    }
}

/// 内部诊断：直接用指定 provider 翻译一段文本并输出 JSON（不依赖宿主/弹窗）。
fn provider_test_cli(args: &[String]) -> i32 {
    let mut provider = String::from("microsoft");
    let mut text = String::from("Hello, world!");
    let mut source = String::from("en");
    let mut target = String::from("zh-Hans");
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--provider" => {
                if let Some(v) = it.next() {
                    provider = v.clone();
                }
            }
            "--text" => {
                if let Some(v) = it.next() {
                    text = v.clone();
                }
            }
            "--source" => {
                if let Some(v) = it.next() {
                    source = v.clone();
                }
            }
            "--target" => {
                if let Some(v) = it.next() {
                    target = v.clone();
                }
            }
            other => {
                eprintln!("未知参数：{other}");
                return 2;
            }
        }
    }
    let cfg = Config {
        provider_preset: provider.clone(),
        source_lang: source.clone(),
        target_lang: target.clone(),
        ..Config::default()
    };
    let plan = config::resolve_languages(&cfg, &text);
    let result = if plan.skip {
        Ok(config::language_label(plan.target).to_string())
    } else {
        providers::translate(&cfg, &text, plan.source, plan.target)
    };
    match result {
        Ok(translated) => {
            println!(
                "{}",
                json!({
                    "ok": true,
                    "provider": provider,
                    "source": plan.source,
                    "target": plan.target,
                    "text": text,
                    "translated": translated,
                })
            );
            0
        }
        Err(err) => {
            println!(
                "{}",
                json!({
                    "ok": false,
                    "provider": provider,
                    "source": plan.source,
                    "target": plan.target,
                    "error": err,
                })
            );
            2
        }
    }
}

/// 内部诊断/设置页调用：从 stdin 读取 `{provider, api_url, api_key}`，实时拉取模型列表并输出 JSON。
fn list_models_cli() -> i32 {
    let mut input = String::new();
    if let Err(err) = std::io::stdin().read_to_string(&mut input) {
        println!("{}", json!({ "ok": false, "error": format!("读取请求失败：{err}") }));
        return 2;
    }
    let value: Value = match serde_json::from_str(&input) {
        Ok(v) => v,
        Err(err) => {
            println!("{}", json!({ "ok": false, "error": format!("解析请求失败：{err}") }));
            return 2;
        }
    };
    let provider = value.get("provider").and_then(Value::as_str).unwrap_or("deepseek");
    let api_url = value.get("api_url").and_then(Value::as_str).unwrap_or("");
    let api_key = value.get("api_key").and_then(Value::as_str).unwrap_or("");
    match ai_models::list_models(provider, api_url, api_key) {
        Ok(models) => {
            println!("{}", json!({ "ok": true, "models": models }));
            0
        }
        Err(err) => {
            println!("{}", json!({ "ok": false, "error": err }));
            2
        }
    }
}

/// 设置页测试免费翻译接口：从 stdin 读取 `{provider, config}`，直连该提供方翻译一句样例并输出 JSON。
fn test_provider_cli() -> i32 {
    let mut input = String::new();
    if let Err(err) = std::io::stdin().read_to_string(&mut input) {
        println!("{}", json!({ "ok": false, "error": format!("读取请求失败：{err}") }));
        return 2;
    }
    let value: Value = match serde_json::from_str(&input) {
        Ok(v) => v,
        Err(err) => {
            println!("{}", json!({ "ok": false, "error": format!("解析请求失败：{err}") }));
            return 2;
        }
    };
    let provider = value
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("microsoft")
        .trim()
        .to_string();
    let config_value = value.get("config").cloned().unwrap_or_else(|| json!({}));
    let mut cfg = Config::from_value(&config_value);
    cfg.provider_preset = provider.clone();
    let target = config::canonical_lang(&cfg.target_lang);
    let source = if target == "en" { "zh-Hans" } else { "en" };
    let sample = if source == "zh-Hans" {
        "你好，世界"
    } else {
        "Hello, world!"
    };
    let started = std::time::Instant::now();
    match providers::translate_direct(&provider, &cfg, sample, source, target) {
        Ok(translated) => {
            println!(
                "{}",
                json!({
                    "ok": true,
                    "provider": provider,
                    "source": source,
                    "target": target,
                    "translated": translated,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                })
            );
            0
        }
        Err(err) => {
            println!(
                "{}",
                json!({
                    "ok": false,
                    "provider": provider,
                    "source": source,
                    "target": target,
                    "error": err,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                })
            );
            2
        }
    }
}

/// 内部诊断：直接合成一段朗读音频（默认 Edge 直连），可落盘并播放。
fn tts_test_cli(args: &[String]) -> i32 {
    let mut text = String::from("你好，这是 Zephin 朗读测试。");
    let mut voice = String::from("zh-CN-XiaoxiaoNeural");
    let mut rate = 1.0_f64;
    let mut pitch = 0_i32;
    let mut style = String::from("general");
    let mut endpoint = String::new();
    let mut out: Option<PathBuf> = None;
    let mut play = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--text" => {
                if let Some(v) = it.next() {
                    text = v.clone();
                }
            }
            "--voice" => {
                if let Some(v) = it.next() {
                    voice = v.clone();
                }
            }
            "--rate" => {
                if let Some(v) = it.next() {
                    rate = v.parse().unwrap_or(1.0);
                }
            }
            "--pitch" => {
                if let Some(v) = it.next() {
                    pitch = v.parse().unwrap_or(0);
                }
            }
            "--style" => {
                if let Some(v) = it.next() {
                    style = v.clone();
                }
            }
            "--endpoint" => {
                if let Some(v) = it.next() {
                    endpoint = v.clone();
                }
            }
            "--out" => out = it.next().map(PathBuf::from),
            "--play" => play = true,
            other => {
                eprintln!("未知参数：{other}");
                return 2;
            }
        }
    }
    let cfg = Config {
        tts_voice: voice.clone(),
        tts_rate: rate,
        tts_pitch: pitch,
        tts_style: style.clone(),
        tts_endpoint: endpoint.clone(),
        ..Config::default()
    };
    let started = std::time::Instant::now();
    match tts::synthesize(&cfg, &text, &|| false) {
        Ok(audio) => {
            let mut saved = String::new();
            if let Some(path) = &out {
                if let Err(err) = std::fs::write(path, &audio) {
                    println!("{}", json!({ "ok": false, "error": format!("写入音频失败：{err}") }));
                    return 2;
                }
                saved = path.display().to_string();
            }
            let mut played_ok = false;
            let mut play_error = String::new();
            if play {
                match tts::play_audio(&audio, &std::env::temp_dir().display().to_string(), &|| false) {
                    Ok(_) => played_ok = true,
                    Err(err) => play_error = err,
                }
            }
            println!(
                "{}",
                json!({
                    "ok": true,
                    "voice": voice,
                    "rate": rate,
                    "pitch": pitch,
                    "style": style,
                    "endpoint": endpoint,
                    "bytes": audio.len(),
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "out": saved,
                    "played": played_ok,
                    "play_error": play_error,
                })
            );
            0
        }
        Err(err) => {
            println!(
                "{}",
                json!({
                    "ok": false,
                    "voice": voice,
                    "error": err,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                })
            );
            2
        }
    }
}

fn main() {
    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("--popup") => popup::run_popup(),
        Some("--overlay") => overlay::run_overlay(),
        Some("--toast") => toast::run_toast(),
        Some("--selftest") => selftest_cli(),
        Some("--ocr-test") => ocr_test_cli(&args[1..]),
        Some("--provider-test") => provider_test_cli(&args[1..]),
        Some("--list-models") => list_models_cli(),
        Some("--tts-test") => tts_test_cli(&args[1..]),
        Some("--test-provider") => test_provider_cli(),
        _ => run_server(),
    };
    std::process::exit(code);
}
