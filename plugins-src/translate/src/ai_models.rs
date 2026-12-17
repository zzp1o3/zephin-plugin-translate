//! AI 接口模型列表拉取与认证辅助（OpenAI 兼容 `/models`）。
//!
//! - DeepSeek / 智谱 GLM / 通义千问 / Kimi / 硅基流动 / OpenAI / Ollama / LM Studio 均走各自 Base URL 的 `/models`；
//! - 智谱 GLM 使用 API Key 的 `id.secret` 生成 HS256 JWT（与上游 STranslate 一致），其它提供方使用 Bearer Key；
//! - 仅拉取实时模型 ID 列表供设置页选择，不缓存、不执行模型。

use serde_json::{json, Value};

use crate::config::preset_by_id;
use crate::http;
use crate::sha256;

/// 为 AI 提供方构造 Authorization 头；未填写 API Key 时返回 None。
pub fn authorization_header(provider: &str, api_key: &str) -> Option<String> {
    let key = api_key.trim();
    if key.is_empty() {
        return None;
    }
    if provider == "zhipu" {
        if let Some((id, secret)) = key.split_once('.') {
            if !id.is_empty() && !secret.is_empty() {
                return Some(format!("Bearer {}", bigmodel_jwt(id, secret)));
            }
        }
    }
    Some(format!("Bearer {key}"))
}

fn bigmodel_jwt(id: &str, secret: &str) -> String {
    let mut key = secret.as_bytes().to_vec();
    if key.len() < 32 {
        key.resize(32, 0);
    }
    let now = chrono::Utc::now().timestamp_millis();
    let header = json!({
        "alg": "HS256",
        "typ": "JWT",
        "sign_type": "SIGN"
    });
    let payload = json!({
        "api_key": id,
        "exp": now + 3600 * 1000,
        "timestamp": now
    });
    let header_b64 = sha256::base64url_encode(header.to_string().as_bytes());
    let payload_b64 = sha256::base64url_encode(payload.to_string().as_bytes());
    let signing_input = format!("{header_b64}.{payload_b64}");
    let signature = sha256::hmac_sha256(&key, signing_input.as_bytes());
    format!("{signing_input}.{}", sha256::base64url_encode(&signature))
}

/// 根据提供方预设与自定义地址解析模型列表 URL。
pub fn models_url(provider: &str, api_url_override: &str) -> Result<String, String> {
    let preset = preset_by_id(provider)
        .ok_or_else(|| format!("未知 AI 提供方：{provider}"))?;
    let base = if !api_url_override.trim().is_empty() {
        api_url_override.trim().to_string()
    } else {
        preset.base_url.to_string()
    };
    if base.trim().is_empty() {
        return Err("未配置 AI 接口地址".into());
    }
    let mut trimmed = base.trim().trim_end_matches('/').to_string();
    for suffix in ["/chat/completions", "/responses"] {
        if trimmed.to_ascii_lowercase().ends_with(suffix) {
            let keep = trimmed.len() - suffix.len();
            trimmed.truncate(keep);
            break;
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("/models") {
        return Ok(trimmed);
    }
    // 智谱 GLM：用户可能只填了 https://open.bigmodel.cn 或 .../api
    if provider == "zhipu" {
        let (host_part, path_part) = split_origin_path(&trimmed);
        if path_part.is_empty() || path_part == "/" || path_part.eq_ignore_ascii_case("/api") {
            return Ok(format!("{host_part}/api/paas/v4/models"));
        }
    }
    Ok(format!("{trimmed}/models"))
}

fn split_origin_path(url: &str) -> (&str, &str) {
    let Some(scheme_end) = url.find("://") else {
        return (url, "");
    };
    let after_scheme = scheme_end + 3;
    match url[after_scheme..].find('/') {
        Some(idx) => {
            let cut = after_scheme + idx;
            (&url[..cut], &url[cut..])
        }
        None => (url, ""),
    }
}

fn body_snippet(body: &[u8]) -> String {
    String::from_utf8_lossy(body)
        .trim()
        .chars()
        .take(180)
        .collect()
}

/// 解析 OpenAI 兼容 `/models` 响应（也兼容 Ollama `/api/tags` 的 `models[].name`）。
pub fn parse_models_response(body: &[u8]) -> Result<Vec<String>, String> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| format!("模型列表响应不是有效 JSON：{e}"))?;
    let mut ids: Vec<String> = Vec::new();
    for key in ["data", "models"] {
        if let Some(arr) = value.get(key).and_then(Value::as_array) {
            for item in arr {
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("name").and_then(Value::as_str))
                    .or_else(|| item.as_str());
                if let Some(id) = id {
                    let id = id.trim();
                    if !id.is_empty() {
                        ids.push(id.to_string());
                    }
                }
            }
        }
    }
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return Err(format!("响应中没有模型列表：{}", body_snippet(body)));
    }
    Ok(ids)
}

/// 实时拉取提供方的模型列表（需要有效 API Key；本地服务可留空 Key）。
pub fn list_models(
    provider: &str,
    api_url_override: &str,
    api_key: &str,
) -> Result<Vec<String>, String> {
    let preset = preset_by_id(provider)
        .ok_or_else(|| format!("未知 AI 提供方：{provider}"))?;
    if preset.key_required && api_key.trim().is_empty() {
        return Err("请先填写 AI API Key".into());
    }
    let url = models_url(provider, api_url_override)?;
    let auth = authorization_header(provider, api_key);
    let mut headers: Vec<(&str, String)> = vec![
        ("User-Agent", crate::providers::UA_BROWSER.to_string()),
        ("Accept", "application/json".to_string()),
    ];
    if let Some(auth) = auth {
        headers.push(("Authorization", auth));
    }
    let header_refs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(k, v)| (*k, v.as_str()))
        .collect();
    let response = http::request("GET", &url, &header_refs, None, 12_000)?;
    if (200..300).contains(&response.status) {
        return parse_models_response(&response.body);
    }
    // 某些服务（例如 DeepSeek）兼容 /v1/models 与 /models，404/405 时回退去掉 /v1 再试一次
    let lower = url.to_ascii_lowercase();
    if matches!(response.status, 404 | 405) && lower.ends_with("/v1/models") {
        let fallback_url = format!("{}/models", &url[..url.len() - "/v1/models".len()]);
        let retry = http::request("GET", &fallback_url, &header_refs, None, 12_000)?;
        if (200..300).contains(&retry.status) {
            return parse_models_response(&retry.body);
        }
        return Err(format!(
            "拉取模型列表失败：HTTP {}：{}",
            retry.status,
            body_snippet(&retry.body)
        ));
    }
    Err(format!(
        "拉取模型列表失败：HTTP {}：{}",
        response.status,
        body_snippet(&response.body)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_models_endpoint_for_presets() {
        assert_eq!(
            models_url("deepseek", "").unwrap(),
            "https://api.deepseek.com/v1/models"
        );
        assert_eq!(
            models_url("zhipu", "").unwrap(),
            "https://open.bigmodel.cn/api/paas/v4/models"
        );
        assert_eq!(
            models_url("zhipu", "https://open.bigmodel.cn").unwrap(),
            "https://open.bigmodel.cn/api/paas/v4/models"
        );
        assert_eq!(
            models_url("deepseek", "https://api.deepseek.com/v1/chat/completions").unwrap(),
            "https://api.deepseek.com/v1/models"
        );
        assert_eq!(
            models_url("custom", "https://example.com/v1").unwrap(),
            "https://example.com/v1/models"
        );
        assert!(models_url("custom", "").is_err());
    }

    #[test]
    fn parses_openai_and_ollama_lists() {
        let openai = br#"{"object":"list","data":[{"id":"deepseek-chat"},{"id":"deepseek-reasoner"},{"id":"deepseek-chat"}]}"#;
        let models = parse_models_response(openai).unwrap();
        assert_eq!(models, vec!["deepseek-chat", "deepseek-reasoner"]);
        let ollama = br#"{"models":[{"name":"qwen2.5:7b"},{"name":"llama3:8b"}]}"#;
        let models = parse_models_response(ollama).unwrap();
        assert_eq!(models, vec!["llama3:8b", "qwen2.5:7b"]);
    }

    #[test]
    fn authorization_header_handles_zhipu_jwt() {
        let header = authorization_header("zhipu", "12345.abcdef").unwrap();
        assert!(header.starts_with("Bearer "));
        assert_eq!(header.split('.').count(), 3);
        assert_eq!(
            authorization_header("deepseek", "sk-test").unwrap(),
            "Bearer sk-test"
        );
        assert!(authorization_header("deepseek", "  ").is_none());
    }
}
