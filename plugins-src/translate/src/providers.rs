//! 第三方免费翻译服务适配：微软翻译、谷歌翻译、Yandex、爱词霸、腾讯 TranSmart；
//! 其余 provider_preset 走 OpenAI 兼容 Chat Completions（DeepSeek 等 AI 模型）。

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{Datelike, Timelike, Utc};
use serde_json::{json, Value};

use crate::config::Config;
use crate::http;
use crate::md5;
use crate::sha256;

pub const UA_BROWSER: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/127.0.0.0 Safari/537.36";

pub const FREE_PROVIDERS: &[&str] = &["microsoft", "google", "yandex", "iciba", "transmart"];

pub fn is_free_provider(id: &str) -> bool {
    FREE_PROVIDERS.contains(&id)
}

/// 一次带兜底的翻译结果：实际生效的提供方与兜底说明。
#[derive(Debug, Clone)]
pub struct TranslateAttempt {
    pub text: String,
    pub provider: String,
    pub note: String,
}

/// 单个提供方失败后的缓存时长：批量翻译时后续文本块不再重复尝试已明确失败的服务。
const FAILED_PROVIDER_TTL: Duration = Duration::from_secs(45);

/// 一轮批量翻译共享的失败探测结果（避免每个文本块都把整条免费兜底链重走一遍）。
#[derive(Default)]
pub struct FallbackSession {
    failed: Mutex<HashMap<String, (Instant, String)>>,
}

impl FallbackSession {
    pub fn new() -> Self {
        Self::default()
    }

    fn failure_reason(&self, id: &str) -> Option<String> {
        let mut map = self.failed.lock().ok()?;
        match map.get(id) {
            Some((until, reason)) if Instant::now() < *until => Some(reason.clone()),
            Some(_) => {
                map.remove(id);
                None
            }
            None => None,
        }
    }

    fn mark_failed(&self, id: &str, err: &str) {
        if let Ok(mut map) = self.failed.lock() {
            map.insert(
                id.to_string(),
                (Instant::now() + FAILED_PROVIDER_TTL, short_error(err)),
            );
        }
    }

    fn mark_ok(&self, id: &str) {
        if let Ok(mut map) = self.failed.lock() {
            map.remove(id);
        }
    }
}

/// 一次翻译调用的控制选项：共享失败探测、取消标志与总截止时间。
pub struct TranslateOptions<'a> {
    pub session: Option<&'a FallbackSession>,
    pub cancel: Option<&'a AtomicBool>,
    pub deadline: Option<Instant>,
}

impl<'a> TranslateOptions<'a> {
    /// 不限制超时/取消（用于普通弹窗等既有调用）。
    pub fn none() -> Self {
        Self {
            session: None,
            cancel: None,
            deadline: None,
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// 请求前检查取消/总超时，并返回本次 HTTP 请求可用的超时（不超过剩余总时间）。
    fn remaining_timeout_ms(&self) -> Result<u32, String> {
        if self.is_cancelled() {
            return Err("已取消翻译".into());
        }
        if let Some(deadline) = self.deadline {
            let now = Instant::now();
            if now >= deadline {
                return Err("翻译超时".into());
            }
            let remain = deadline.duration_since(now).as_millis();
            return Ok(remain.clamp(1, 30_000) as u32);
        }
        Ok(30_000)
    }
}

fn abort_reason(opts: &TranslateOptions) -> Option<String> {
    if opts.is_cancelled() {
        Some("已取消翻译".into())
    } else if opts.deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        Some("翻译超时".into())
    } else {
        None
    }
}

fn is_abort_error(err: &str) -> bool {
    matches!(err, "已取消翻译" | "翻译超时")
}

/// 免费提供方的兜底顺序：当前选中的免费服务排最前，其后按内置顺序尝试其余免费服务。
pub fn free_fallback_order(selected: &str) -> Vec<&'static str> {
    let mut order = Vec::with_capacity(FREE_PROVIDERS.len());
    if let Some(first) = FREE_PROVIDERS.iter().find(|id| **id == selected) {
        order.push(*first);
    }
    for id in FREE_PROVIDERS {
        if !order.contains(id) {
            order.push(*id);
        }
    }
    order
}

fn short_error(err: &str) -> String {
    const MAX_CHARS: usize = 90;
    let trimmed = err.trim();
    if trimmed.chars().count() <= MAX_CHARS {
        return trimmed.replace(['\r', '\n'], " ");
    }
    let mut out: String = trimmed.chars().take(MAX_CHARS.saturating_sub(1)).collect();
    out.push('…');
    out.replace(['\r', '\n'], " ")
}

fn all_failed_message(failures: &[(String, String)], ai_attempted: bool) -> String {
    let mut msg = String::from("全部免费翻译服务均不可用：");
    for (label, err) in failures {
        msg.push_str(&format!("\n· {label}：{}", short_error(err)));
    }
    if ai_attempted {
        msg.push_str("\n请检查网络连接，或在「翻译设置 → AI 模型」中确认 AI 接口 / Key / 模型是否可用。");
    } else {
        msg.push_str(
            "\n可在「翻译设置 → AI 模型」中配置 DeepSeek / 智谱 GLM 等 AI 服务，全部免费方案失效时会自动改用 AI 兜底。",
        );
    }
    msg
}

/// 直接调用指定提供方（不兜底）。`source`/`target` 为内部规范语言码。
pub fn translate_direct(
    provider_id: &str,
    cfg: &Config,
    text: &str,
    source: &str,
    target: &str,
) -> Result<String, String> {
    translate_direct_opts(
        provider_id,
        cfg,
        text,
        source,
        target,
        &TranslateOptions::none(),
    )
}

fn translate_direct_opts(
    provider_id: &str,
    cfg: &Config,
    text: &str,
    source: &str,
    target: &str,
    opts: &TranslateOptions,
) -> Result<String, String> {
    match provider_id {
        "microsoft" => translate_microsoft(cfg, text, source, target, opts),
        "google" => translate_google(cfg, text, source, target, opts),
        "yandex" => translate_yandex(cfg, text, source, target, opts),
        "iciba" => translate_iciba(cfg, text, source, target, opts),
        "transmart" => translate_transmart(cfg, text, source, target, opts),
        other => {
            let timeout_ms = opts.remaining_timeout_ms()?;
            let mut scoped = cfg.clone();
            scoped.provider_preset = other.to_string();
            crate::translate::request_completion_with(
                &scoped,
                text,
                source,
                target,
                timeout_ms,
            )
        }
    }
}

/// 按配置选择提供方执行翻译（不兜底，用于测试连接等需要精确诊断的场景）。
pub fn translate(cfg: &Config, text: &str, source: &str, target: &str) -> Result<String, String> {
    let selected = if cfg.provider_preset.trim().is_empty() {
        "microsoft"
    } else {
        cfg.provider_preset.trim()
    };
    translate_direct(selected, cfg, text, source, target)
}

/// 翻译并提供免费服务自动兜底：
/// 1. 当前选中的免费服务失败时，依次尝试其余免费服务；
/// 2. 全部免费服务失败时，若设置页「AI 模型」已配置可用 AI，则用 AI 作为最终兜底；
/// 3. 仍失败则返回聚合错误（列出每项失败原因与配置提示）。
pub fn translate_with_fallback(
    cfg: &Config,
    text: &str,
    source: &str,
    target: &str,
) -> Result<TranslateAttempt, String> {
    translate_with_fallback_opts(cfg, text, source, target, &TranslateOptions::none())
}

/// 带共享失败探测、取消与总截止时间的兜底翻译。
pub fn translate_with_fallback_opts(
    cfg: &Config,
    text: &str,
    source: &str,
    target: &str,
    opts: &TranslateOptions,
) -> Result<TranslateAttempt, String> {
    let selected = if cfg.provider_preset.trim().is_empty() {
        "microsoft"
    } else {
        cfg.provider_preset.trim()
    };
    if !is_free_provider(selected) {
        if let Some(reason) = abort_reason(opts) {
            return Err(reason);
        }
        return translate_direct_opts(selected, cfg, text, source, target, opts).map(|text| {
            TranslateAttempt {
                text,
                provider: selected.to_string(),
                note: String::new(),
            }
        });
    }

    let mut failures: Vec<(String, String)> = Vec::new();
    for id in free_fallback_order(selected) {
        if let Some(reason) = abort_reason(opts) {
            return Err(reason);
        }
        if let Some(session) = opts.session {
            if let Some(reason) = session.failure_reason(id) {
                // 本轮批量翻译里该服务已确定失败，跳过，避免每个文本块重复等待同一次超时
                failures.push((
                    crate::config::provider_label(id).to_string(),
                    format!("本轮已失败，跳过（{reason}）"),
                ));
                continue;
            }
        }
        match translate_direct_opts(id, cfg, text, source, target, opts) {
            Ok(translated) => {
                if let Some(session) = opts.session {
                    session.mark_ok(id);
                }
                let note = if id == selected {
                    String::new()
                } else {
                    format!(
                        "{} 暂时不可用，已自动切换到 {} 兜底",
                        crate::config::provider_label(selected),
                        crate::config::provider_label(id)
                    )
                };
                return Ok(TranslateAttempt {
                    text: translated,
                    provider: id.to_string(),
                    note,
                });
            }
            Err(err) => {
                // 取消/总超时不是服务故障：不写入共享探测结果，直接结束整批翻译
                if let Some(reason) = abort_reason(opts).or_else(|| {
                    is_abort_error(&err).then(|| err.clone())
                }) {
                    return Err(reason);
                }
                if let Some(session) = opts.session {
                    session.mark_failed(id, &err);
                }
                failures.push((crate::config::provider_label(id).to_string(), err));
            }
        }
    }

    // 全部免费方案失效：尝试已配置的 AI 模型作为最终兜底
    if let Some(reason) = abort_reason(opts) {
        return Err(reason);
    }
    let ai_id = cfg.ai_provider_id().to_string();
    let mut ai_attempted = false;
    if let Some(preset) = crate::config::preset_by_id(&ai_id) {
        let mut ai_cfg = cfg.clone();
        ai_cfg.provider_preset = ai_id.clone();
        if ai_cfg.resolved_ai_endpoint(&ai_id).is_ok() {
            if let Some(session) = opts.session {
                if let Some(reason) = session.failure_reason(&ai_id) {
                    failures.push((
                        format!("AI 模型（{}）", preset.label),
                        format!("本轮已失败，跳过（{reason}）"),
                    ));
                    return Err(all_failed_message(&failures, true));
                }
            }
            ai_attempted = true;
            match translate_direct_opts(&ai_id, &ai_cfg, text, source, target, opts) {
                Ok(translated) => {
                    if let Some(session) = opts.session {
                        session.mark_ok(&ai_id);
                    }
                    return Ok(TranslateAttempt {
                        text: translated,
                        provider: ai_id,
                        note: format!(
                            "全部免费翻译服务不可用，已自动改用 AI 模型（{}）兜底",
                            preset.label
                        ),
                    });
                }
                Err(err) => {
                    if let Some(reason) = abort_reason(opts).or_else(|| {
                        is_abort_error(&err).then(|| err.clone())
                    }) {
                        return Err(reason);
                    }
                    if let Some(session) = opts.session {
                        session.mark_failed(&ai_id, &err);
                    }
                    failures.push((format!("AI 模型（{}）", preset.label), err));
                }
            }
        }
    }
    Err(all_failed_message(&failures, ai_attempted))
}

fn fill_template(template: &str, pairs: &[(&str, String)]) -> String {
    let mut out = template.to_string();
    for (key, value) in pairs {
        out = out.replace(key, value);
    }
    out
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

fn form_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            b' ' => out.push('+'),
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

pub fn random_hex32() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let c = COUNTER.fetch_add(1, Ordering::Relaxed) as u128;
    let pid = std::process::id() as u128;
    let value = nanos ^ (pid << 64) ^ (c.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    format!("{value:032x}")
}

fn http_body_text(response: &http::HttpResponse) -> String {
    String::from_utf8_lossy(&response.body).into_owned()
}

fn http_error(provider: &str, response: &http::HttpResponse) -> String {
    let body = http_body_text(response);
    let snippet: String = body.trim().chars().take(180).collect();
    if snippet.is_empty() {
        format!("{provider}返回 HTTP {}", response.status)
    } else {
        format!("{provider}返回 HTTP {}：{snippet}", response.status)
    }
}

fn ensure_status_ok(provider: &str, response: &http::HttpResponse) -> Result<(), String> {
    if (200..300).contains(&response.status) {
        Ok(())
    } else {
        Err(http_error(provider, response))
    }
}

fn parse_json(provider: &str, response: &http::HttpResponse) -> Result<Value, String> {
    serde_json::from_slice(&response.body)
        .map_err(|e| format!("{provider}响应不是有效 JSON：{e}"))
}

// ───────────────────────────── 微软翻译（X-MT-Signature 方案）

const MS_PRIVATE_KEY: [u8; 64] = [
    0xa2, 0x29, 0x3a, 0x3d, 0xd0, 0xdd, 0x32, 0x73, 0x97, 0x7a, 0x64, 0xdb, 0xc2, 0xf3, 0x27,
    0xf5, 0xd7, 0xbf, 0x87, 0xd9, 0x45, 0x9d, 0xf0, 0x5a, 0x09, 0x66, 0xc6, 0x30, 0xc6, 0x6a,
    0xaa, 0x84, 0x9a, 0x41, 0xaa, 0x94, 0x3a, 0xa8, 0xd5, 0x1a, 0x6e, 0x4d, 0xaa, 0xc9, 0xa3,
    0x70, 0x12, 0x35, 0xc7, 0xeb, 0x12, 0xf6, 0xe8, 0x23, 0x07, 0x9e, 0x47, 0x10, 0x95, 0x91,
    0x88, 0x55, 0xd8, 0x17,
];

fn gmt_date_now() -> String {
    let now = Utc::now();
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let wd = WEEKDAYS[now.weekday().num_days_from_sunday() as usize];
    let mon = MONTHS[now.month0() as usize];
    format!(
        "{wd}, {:02} {mon} {} {:02}:{:02}:{:02}GMT",
        now.day(),
        now.year(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

fn microsoft_signature(url_without_scheme: &str) -> String {
    let guid = random_hex32();
    let escaped = percent_encode(url_without_scheme);
    let date_time = gmt_date_now();
    let raw = format!("MSTranslatorAndroidApp{escaped}{date_time}{guid}").to_lowercase();
    let digest = sha256::hmac_sha256(&MS_PRIVATE_KEY, raw.as_bytes());
    let signature = sha256::base64_encode(&digest);
    format!("MSTranslatorAndroidApp::{signature}::{date_time}::{guid}")
}

fn microsoft_lang(code: &str) -> String {
    // 微软翻译语言码与内部码一致（zh-Hans / zh-Hant / en / ja ...）
    code.to_string()
}

fn translate_microsoft(
    cfg: &Config,
    text: &str,
    source: &str,
    target: &str,
    opts: &TranslateOptions,
) -> Result<String, String> {
    let sl = microsoft_lang(source);
    let tl = microsoft_lang(target);
    let template = if cfg.free_url_microsoft.trim().is_empty() {
        crate::config::DEFAULT_FREE_URL_MICROSOFT
    } else {
        cfg.free_url_microsoft.trim()
    };
    let url = fill_template(template, &[("{source}", sl), ("{target}", tl)]);
    let parsed = http::parse_url(&url)?;
    let default_port = if parsed.https { 443 } else { 80 };
    let host_part = if parsed.port == default_port {
        parsed.host.clone()
    } else {
        format!("{}:{}", parsed.host, parsed.port)
    };
    let sign_path = format!("{host_part}{}", parsed.path);
    let signature = microsoft_signature(&sign_path);
    let body = serde_json::to_vec(&vec![json!({ "Text": text })]).map_err(|e| e.to_string())?;
    let headers = [
        ("User-Agent", UA_BROWSER),
        ("Content-Type", "application/json"),
        ("X-MT-Signature", signature.as_str()),
    ];
    let timeout_ms = opts.remaining_timeout_ms()?;
    let response = http::request("POST", &url, &headers, Some(&body), timeout_ms)?;
    ensure_status_ok("微软翻译", &response)?;
    let value = parse_json("微软翻译", &response)?;
    value
        .get(0)
        .and_then(|item| item.get("translations"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|t| t.get("text"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!(
                "微软翻译响应缺少译文：{}",
                http_body_text(&response).chars().take(160).collect::<String>()
            )
        })
}

// ───────────────────────────── 谷歌翻译（免费 web 接口）

fn google_lang(code: &str) -> String {
    match code {
        "zh-Hans" => "zh-CN".into(),
        "zh-Hant" => "zh-TW".into(),
        _ => code.to_string(),
    }
}

fn translate_google(
    cfg: &Config,
    text: &str,
    source: &str,
    target: &str,
    opts: &TranslateOptions,
) -> Result<String, String> {
    let sl = google_lang(source);
    let tl = google_lang(target);
    let template = if cfg.free_url_google.trim().is_empty() {
        crate::config::DEFAULT_FREE_URL_GOOGLE
    } else {
        cfg.free_url_google.trim()
    };
    let effective = if template.contains("{text}") {
        template.to_string()
    } else if template.contains('?') {
        format!("{template}&q={{text}}")
    } else {
        format!("{template}?q={{text}}")
    };
    let url = fill_template(
        &effective,
        &[
            ("{source}", percent_encode(&sl)),
            ("{target}", percent_encode(&tl)),
            ("{text}", percent_encode(text)),
        ],
    );
    let timeout_ms = opts.remaining_timeout_ms()?;
    let response = http::request(
        "GET",
        &url,
        &[("User-Agent", UA_BROWSER), ("Accept", "application/json")],
        None,
        timeout_ms,
    )?;
    ensure_status_ok("谷歌翻译", &response)?;
    let value = parse_json("谷歌翻译", &response)?;
    let sentences = value
        .get("sentences")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            format!(
                "谷歌翻译响应缺少 sentences：{}",
                http_body_text(&response).chars().take(160).collect::<String>()
            )
        })?;
    let mut out = String::new();
    for sentence in sentences {
        if let Some(trans) = sentence.get("trans").and_then(Value::as_str) {
            out.push_str(trans);
        }
    }
    let out = out.trim().to_string();
    if out.is_empty() {
        return Err("谷歌翻译返回了空译文".into());
    }
    Ok(out)
}

// ───────────────────────────── Yandex 翻译（免费移动端接口）

fn yandex_lang(code: &str) -> String {
    match code {
        "zh-Hans" | "zh-Hant" => "zh".into(),
        _ => code.to_string(),
    }
}

fn translate_yandex(
    cfg: &Config,
    text: &str,
    source: &str,
    target: &str,
    opts: &TranslateOptions,
) -> Result<String, String> {
    let sl = yandex_lang(source);
    let tl = yandex_lang(target);
    if sl == tl {
        return Err("Yandex 翻译不支持该语言方向（简体/繁体等）".into());
    }
    let ucid = random_hex32();
    let template = if cfg.free_url_yandex.trim().is_empty() {
        crate::config::DEFAULT_FREE_URL_YANDEX
    } else {
        cfg.free_url_yandex.trim()
    };
    let url = fill_template(
        template,
        &[
            ("{ucid}", ucid.clone()),
            ("{source}", percent_encode(&sl)),
            ("{target}", percent_encode(&tl)),
        ],
    );
    let body = format!("text={}&lang={sl}-{tl}", form_encode(text));
    let headers = [
        ("User-Agent", "ru.yandex.translate/3.20.2024"),
        ("Content-Type", "application/x-www-form-urlencoded"),
        ("Accept", "application/json"),
    ];
    let timeout_ms = opts.remaining_timeout_ms()?;
    let response = http::request(
        "POST",
        &url,
        &headers,
        Some(body.as_bytes()),
        timeout_ms,
    )?;
    ensure_status_ok("Yandex 翻译", &response)?;
    let value = parse_json("Yandex 翻译", &response)?;
    if let Some(code) = value.get("code").and_then(Value::as_i64) {
        if code != 200 {
            let msg = value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            return Err(format!("Yandex 翻译失败（{code}）：{msg}"));
        }
    }
    value
        .get("text")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!(
                "Yandex 翻译响应缺少译文：{}",
                http_body_text(&response).chars().take(160).collect::<String>()
            )
        })
}

// ───────────────────────────── 爱词霸翻译（免费批量接口）

const ICIBA_SALT: &str = "7ece94d9f9c202b0d2ec557dg4r9bc";

fn iciba_lang(code: &str) -> String {
    match code {
        "zh-Hans" => "zh".into(),
        "zh-Hant" => "cht".into(),
        _ => code.to_string(),
    }
}

fn translate_iciba(
    cfg: &Config,
    text: &str,
    source: &str,
    target: &str,
    opts: &TranslateOptions,
) -> Result<String, String> {
    let sl = iciba_lang(source);
    let tl = iciba_lang(target);
    if sl == tl {
        return Err("爱词霸翻译不支持该语言方向".into());
    }
    let template = if cfg.free_url_iciba.trim().is_empty() {
        crate::config::DEFAULT_FREE_URL_ICIBA
    } else {
        cfg.free_url_iciba.trim()
    };
    let parsed = http::parse_url(template)?;
    let path = parsed
        .path
        .split('?')
        .next()
        .unwrap_or(parsed.path.as_str())
        .to_string();
    let timestamp = Utc::now().timestamp_millis().to_string();
    let raw = format!("{path}61000006{timestamp}{ICIBA_SALT}");
    let signature = md5::md5_hex(raw.as_bytes());
    let sep = if template.contains('?') { '&' } else { '?' };
    let url = format!(
        "{template}{sep}client=6&key=1000006&timestamp={timestamp}&signature={signature}"
    );
    let payload = json!({ "from": sl, "to": tl, "textList": [text] });
    let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let headers = [
        ("Origin", "https://www.iciba.com"),
        ("Referer", "https://www.iciba.com/"),
        ("User-Agent", UA_BROWSER),
        ("Content-Type", "application/json"),
    ];
    let timeout_ms = opts.remaining_timeout_ms()?;
    let response = http::request("POST", &url, &headers, Some(&body), timeout_ms)?;
    ensure_status_ok("爱词霸翻译", &response)?;
    let value = parse_json("爱词霸翻译", &response)?;
    let ok_code = match value.get("code") {
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        Some(Value::String(s)) => s == "1",
        _ => false,
    };
    if !ok_code {
        let msg = value.get("msg").and_then(Value::as_str).unwrap_or("未知错误");
        return Err(format!("爱词霸翻译失败：{msg}"));
    }
    let mut lines: Vec<String> = Vec::new();
    if let Some(data) = value.get("data").and_then(Value::as_array) {
        for item in data {
            let text = if let Some(s) = item.as_str() {
                Some(s.to_string())
            } else {
                item.get("out").and_then(Value::as_str).map(str::to_string)
            };
            if let Some(t) = text {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    lines.push(trimmed.to_string());
                }
            }
        }
    }
    let out = lines.join("\n");
    if out.is_empty() {
        return Err("爱词霸翻译返回了空译文".into());
    }
    Ok(out)
}

// ───────────────────────────── 腾讯 TranSmart（免费接口）

fn transmart_lang(code: &str) -> String {
    match code {
        "zh-Hans" => "zh".into(),
        "zh-Hant" => "zh-TW".into(),
        _ => code.to_string(),
    }
}

fn translate_transmart(
    cfg: &Config,
    text: &str,
    source: &str,
    target: &str,
    opts: &TranslateOptions,
) -> Result<String, String> {
    let sl = transmart_lang(source);
    let tl = transmart_lang(target);
    if sl == tl {
        return Err("腾讯 TranSmart 不支持该语言方向".into());
    }
    let template = if cfg.free_url_transmart.trim().is_empty() {
        crate::config::DEFAULT_FREE_URL_TRANSMART
    } else {
        cfg.free_url_transmart.trim()
    };
    let url = fill_template(
        template,
        &[
            ("{source}", percent_encode(&sl)),
            ("{target}", percent_encode(&tl)),
        ],
    );
    let payload = json!({
        "header": {
            "fn": "auto_translation_block",
            "client_key": "browser-chrome-110.0.0-Mac OS-df4bd4c5-a65d-44b2-a40f-42f34f3535f2-1677486696487"
        },
        "type": "plain",
        "model_category": "normal",
        "source": { "lang": sl, "text_block": text },
        "target": { "lang": tl }
    });
    let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let headers = [
        (
            "User-Agent",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/110.0.0.0 Safari/537.36",
        ),
        ("Referer", "https://yi.qq.com/zh-CN/index"),
        ("Content-Type", "application/json"),
    ];
    let timeout_ms = opts.remaining_timeout_ms()?;
    let response = http::request("POST", &url, &headers, Some(&body), timeout_ms)?;
    ensure_status_ok("腾讯 TranSmart", &response)?;
    let value = parse_json("腾讯 TranSmart", &response)?;
    if let Some(err) = value.get("error").and_then(Value::as_str) {
        if !err.is_empty() {
            return Err(format!("腾讯 TranSmart 失败：{err}"));
        }
    }
    value
        .get("auto_translation")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!(
                "腾讯 TranSmart 响应缺少译文：{}",
                http_body_text(&response).chars().take(160).collect::<String>()
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_mapping_basics() {
        assert_eq!(google_lang("zh-Hans"), "zh-CN");
        assert_eq!(google_lang("zh-Hant"), "zh-TW");
        assert_eq!(google_lang("en"), "en");
        assert_eq!(yandex_lang("zh-Hans"), "zh");
        assert_eq!(transmart_lang("zh-Hant"), "zh-TW");
        assert_eq!(iciba_lang("zh-Hant"), "cht");
        assert!(is_free_provider("microsoft"));
        assert!(!is_free_provider("deepseek"));
    }

    #[test]
    fn percent_and_form_encoding() {
        assert_eq!(percent_encode("Hello 世界!"), "Hello%20%E4%B8%96%E7%95%8C%21");
        assert_eq!(form_encode("Hello 世界"), "Hello+%E4%B8%96%E7%95%8C");
    }

    #[test]
    fn microsoft_signature_shape() {
        let header = microsoft_signature("api.cognitive.microsofttranslator.com/translate?api-version=3.0&to=zh-Hans");
        let parts: Vec<&str> = header.split("::").collect();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], "MSTranslatorAndroidApp");
        assert!(!parts[1].is_empty());
        assert!(parts[2].ends_with("GMT"));
        assert_eq!(parts[3].len(), 32);
    }

    #[test]
    fn fallback_order_prioritizes_selected_free_provider() {
        assert_eq!(
            free_fallback_order("google"),
            vec!["google", "microsoft", "yandex", "iciba", "transmart"]
        );
        assert_eq!(
            free_fallback_order("transmart"),
            vec!["transmart", "microsoft", "google", "yandex", "iciba"]
        );
    }

    #[test]
    fn translate_options_rejects_expired_or_cancelled() {
        let expired = TranslateOptions {
            session: None,
            cancel: None,
            deadline: Some(Instant::now() - Duration::from_millis(1)),
        };
        assert_eq!(expired.remaining_timeout_ms().unwrap_err(), "翻译超时");
        let flag = AtomicBool::new(true);
        let cancelled = TranslateOptions {
            session: None,
            cancel: Some(&flag),
            deadline: None,
        };
        assert_eq!(cancelled.remaining_timeout_ms().unwrap_err(), "已取消翻译");
        let open = TranslateOptions {
            session: None,
            cancel: None,
            deadline: Some(Instant::now() + Duration::from_secs(120)),
        };
        assert_eq!(open.remaining_timeout_ms().unwrap(), 30_000);
        assert!(TranslateOptions::none().remaining_timeout_ms().unwrap() == 30_000);
    }

    #[test]
    fn fallback_session_caches_failure_and_clears_on_success() {
        let session = FallbackSession::new();
        assert!(session.failure_reason("google").is_none());
        session.mark_failed("google", "connection timeout");
        assert!(session.failure_reason("google").is_some());
        session.mark_ok("google");
        assert!(session.failure_reason("google").is_none());
    }

    #[test]
    fn all_failed_message_lists_each_provider() {
        let failures = vec![
            ("微软翻译".to_string(), "HTTP 500".to_string()),
            ("谷歌翻译".to_string(), "连接超时".to_string()),
        ];
        let msg = all_failed_message(&failures, false);
        assert!(msg.contains("微软翻译"));
        assert!(msg.contains("谷歌翻译"));
        assert!(msg.contains("AI 模型"));
        let msg2 = all_failed_message(&failures, true);
        assert!(msg2.contains("检查网络连接"));
        assert!(!msg2.contains("DeepSeek / 智谱 GLM"));
    }

    #[test]
    fn hmac_and_base64_vectors() {
        // RFC 4231 test case 2
        let mac = sha256::hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            sha256::base64_encode(&mac),
            "W9zBRr9gdU5qBCQmCJV1x1oAPwidJzmDnexYuWTsOEM="
        );
        assert_eq!(sha256::base64_encode(b"Man"), "TWFu");
    }
}
