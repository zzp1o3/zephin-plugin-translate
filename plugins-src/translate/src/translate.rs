//! OpenAI 兼容翻译客户端与结果模型。

use crate::config::{build_system_prompt, language_label, resolve_languages, Config};
use crate::http;
use crate::providers;
use serde_json::{json, Value};

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TranslationOutcome {
    pub source: &'static str,
    pub target: &'static str,
    pub translated: Option<String>,
    pub note: Option<String>,
}

pub fn translate_text_opts(
    cfg: &Config,
    text: &str,
    opts: &providers::TranslateOptions,
) -> Result<TranslationOutcome, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("没有可翻译的文字".into());
    }
    let plan = resolve_languages(cfg, text);
    if plan.skip {
        return Ok(TranslationOutcome {
            source: plan.source,
            target: plan.target,
            translated: None,
            note: Some(format!(
                "原文已是{}，未翻译",
                language_label(plan.target)
            )),
        });
    }
    let attempt =
        providers::translate_with_fallback_opts(cfg, text, plan.source, plan.target, opts)?;
    Ok(TranslationOutcome {
        source: plan.source,
        target: plan.target,
        translated: Some(attempt.text),
        note: None,
    })
}

pub fn request_completion_with(
    cfg: &Config,
    text: &str,
    source: &str,
    target: &str,
    timeout_ms: u32,
) -> Result<String, String> {
    let endpoint = cfg.resolved_endpoint()?;
    let system = build_system_prompt(source, target);
    let body = json!({
        "model": endpoint.model,
        "stream": false,
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": text }
        ]
    });
    let body_bytes = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
    let mut headers: Vec<(&str, String)> = vec![
        ("Content-Type", "application/json".into()),
        ("Accept", "application/json".into()),
    ];
    let provider_id = if cfg.provider_preset.trim().is_empty() {
        "custom"
    } else {
        cfg.provider_preset.trim()
    };
    if let Some(auth) = crate::ai_models::authorization_header(provider_id, &endpoint.api_key) {
        headers.push(("Authorization", auth));
    }
    let header_refs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(k, v)| (*k, v.as_str()))
        .collect();
    let response = http::request(
        "POST",
        &endpoint.url,
        &header_refs,
        Some(&body_bytes),
        timeout_ms,
    )?;
    let body_text = String::from_utf8_lossy(&response.body).to_string();
    if !(200..300).contains(&response.status) {
        let detail = extract_error_message(&body_text);
        return Err(format!(
            "翻译服务返回 HTTP {}{}",
            response.status,
            detail
                .map(|d| format!("：{d}"))
                .unwrap_or_else(|| {
                    let snippet = body_text.trim();
                    if snippet.is_empty() {
                        String::new()
                    } else {
                        format!("：{}", snippet.chars().take(180).collect::<String>())
                    }
                })
        ));
    }
    parse_completion(&body_text)
}

pub fn parse_completion(body_text: &str) -> Result<String, String> {
    let value: Value = serde_json::from_str(body_text)
        .map_err(|e| format!("翻译服务响应不是有效 JSON：{e}"))?;
    let choice = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .ok_or_else(|| {
            let detail = extract_error_message(body_text)
                .unwrap_or_else(|| "响应缺少 choices".to_string());
            format!("翻译服务响应异常：{detail}")
        })?;
    let content = choice
        .get("message")
        .and_then(|m| m.get("content"))
        .or_else(|| choice.get("text"));
    let text = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut joined = String::new();
            for part in parts {
                if let Some(s) = part.get("text").and_then(Value::as_str) {
                    joined.push_str(s);
                } else if let Some(s) = part.as_str() {
                    joined.push_str(s);
                }
            }
            joined
        }
        Some(other) => other.to_string(),
        None => {
            let detail = extract_error_message(body_text)
                .unwrap_or_else(|| "响应缺少 message.content".to_string());
            return Err(format!("翻译服务响应异常：{detail}"));
        }
    };
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        return Err("翻译服务返回了空译文".into());
    }
    Ok(trimmed)
}

fn extract_error_message(body_text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body_text).ok()?;
    if let Some(msg) = value
        .get("error")
        .and_then(|e| e.get("message").or(Some(e)))
        .and_then(Value::as_str)
    {
        return Some(msg.to_string());
    }
    if let Some(msg) = value.get("message").and_then(Value::as_str) {
        return Some(msg.to_string());
    }
    None
}

/// 测试连接：用一句简短文本验证接口地址 / API Key / 模型是否可用。
pub fn test_connection(cfg: &Config) -> Result<String, String> {
    let target = crate::config::canonical_lang(&cfg.target_lang);
    let source = if target == "en" { "zh-Hans" } else { "en" };
    let sample = if source == "zh-Hans" {
        "你好，世界"
    } else {
        "Hello, world!"
    };
    let translated = providers::translate(cfg, sample, source, target)?;
    Ok(translated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_completion() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":" 你好，世界 "}}]}"#;
        assert_eq!(parse_completion(body).unwrap(), "你好，世界");
    }

    #[test]
    fn parses_content_parts_and_errors() {
        let body = r#"{"choices":[{"message":{"content":[{"type":"text","text":"Hello "},{"type":"text","text":"world"}]}}]}"#;
        assert_eq!(parse_completion(body).unwrap(), "Hello world");
        let err = parse_completion(r#"{"error":{"message":"invalid api key"}}"#).unwrap_err();
        assert!(err.contains("invalid api key"));
        assert!(parse_completion(r#"{"choices":[{"message":{"content":"   "}}]}"#).is_err());
    }
}
