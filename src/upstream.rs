use crate::config::env_provider_key_name;
use crate::routing::Target;
use crate::state::AppState;
use serde_json::Value;
use std::time::Duration;

pub struct DispatchError {
    pub status: Option<u16>,
    pub message: String,
}

pub fn resolve_api_key(st: &AppState, provider_id: &str) -> (Option<String>, bool) {
    let catalog = st.cat();
    let config = st.cfg();
    let provider = catalog.providers.get(provider_id);
    let configured = st
        .cfg()
        .provider_keys
        .get(provider_id)
        .cloned()
        .or_else(|| {
            provider
                .and_then(|p| p.alias.as_ref())
                .and_then(|a| config.provider_keys.get(a).cloned())
        });
    let keyless = catalog.is_keyless(provider_id);
    let key = configured.or_else(|| provider.and_then(|p| p.default_api_key.clone()));
    (key, keyless)
}

pub fn prepare_body(body: &Value, model: &str, stream: bool, tool_max_chars: usize) -> Value {
    let mut out = body.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.insert("model".to_string(), Value::String(model.to_string()));
        if stream {
            obj.insert("stream".to_string(), Value::Bool(true));
        }
        if tool_max_chars > 0 {
            if let Some(messages) = obj.get_mut("messages").and_then(|m| m.as_array_mut()) {
                for msg in messages.iter_mut() {
                    let is_tool = msg.get("role").and_then(|r| r.as_str()) == Some("tool");
                    if !is_tool {
                        continue;
                    }
                    let Some(content) = msg.get_mut("content") else { continue };
                    if let Some(s) = content.as_str() {
                        if s.len() > tool_max_chars {
                            let head = tool_max_chars / 2;
                            let tail = tool_max_chars - head;
                            let start: String = s.chars().take(head).collect();
                            let end: String = s.chars().rev().take(tail).collect::<String>().chars().rev().collect();
                            let omitted = s.chars().count().saturating_sub(head + tail);
                            *content = Value::String(format!(
                                "{}\n...[9rx-token-saver: {omitted} chars omitted]...\n{}",
                                start, end
                            ));
                        }
                    }
                }
            }
        }
    }
    out
}

pub async fn send(
    st: &AppState,
    target: &Target,
    body: &Value,
    stream: bool,
) -> Result<reqwest::Response, DispatchError> {
    send_with_url(st, target, None, body, stream).await
}

pub async fn send_with_url(
    st: &AppState,
    target: &Target,
    url_override: Option<&str>,
    body: &Value,
    stream: bool,
) -> Result<reqwest::Response, DispatchError> {
    let catalog = st.cat();
    let config = st.cfg();
    let provider = catalog.providers.get(&target.provider).ok_or_else(|| DispatchError {
        status: None,
        message: format!("unknown provider '{}'", target.provider),
    })?;
    let url = url_override.or(provider.base_url.as_deref()).unwrap_or("");
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(DispatchError {
            status: None,
            message: format!(
                "provider '{}' has no HTTP base URL ({}); it needs a native executor",
                target.provider, url
            ),
        });
    }
    if provider.format.as_deref() == Some("gemini-native") {
        return Err(DispatchError {
            status: None,
            message: format!("provider '{}' speaks native Gemini protocol", target.provider),
        });
    }
    if url.trim_end_matches('/').ends_with("/messages") {
        return Err(DispatchError {
            status: None,
            message: format!("provider '{}' speaks Anthropic Messages", target.provider),
        });
    }

    let (key, keyless) = resolve_api_key(st, &target.provider);
    if key.is_none() && !keyless && !provider.auth_optional {
        let env_name = env_provider_key_name(&target.provider);
        return Err(DispatchError {
            status: Some(401),
            message: format!(
                "no API key configured for provider '{}' (set {})",
                target.provider, env_name
            ),
        });
    }

    let payload = prepare_body(body, &target.model, stream, config.tool_max_chars);
    let payload_bytes = serde_json::to_vec(&payload).map_err(|e| DispatchError {
        status: Some(400),
        message: format!("failed to serialize request: {e}"),
    })?;

    let mut req = st
        .client
        .post(url)
        .header("content-type", "application/json")
        .header("accept", if stream { "text/event-stream" } else { "application/json" })
        .body(payload_bytes);

    if let Some(headers) = provider.static_headers.as_ref() {
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
    }

    if let Some(key) = key.as_ref() {
        let header_name = provider.auth_header.as_deref().unwrap_or("Authorization");
        let scheme = provider.auth_scheme.as_deref().unwrap_or("bearer");
        let value = if scheme.eq_ignore_ascii_case("raw")
            || header_name.eq_ignore_ascii_case("x-api-key")
            || header_name.eq_ignore_ascii_case("api-key")
        {
            key.clone()
        } else {
            format!("Bearer {key}")
        };
        req = req.header(header_name, value);
    }

    if provider.upstream_is_anthropic || target.provider == "anthropic" || target.provider == "claude" {
        req = req.header("anthropic-version", "2023-06-01");
    }
    if target.provider == "openrouter" {
        req = req
            .header("HTTP-Referer", "https://github.com/yanstd888/9routerx")
            .header("X-Title", "9routerx-rs");
    }
    if !stream {
        req = req.timeout(Duration::from_secs(config.request_timeout_secs));
    }

    st.stats.record_upstream_call();
    match req.send().await {
        Ok(resp) => Ok(resp),
        Err(e) => {
            let msg = if e.is_timeout() {
                format!("upstream timeout contacting {}: {e}", target.provider)
            } else {
                format!("upstream transport error contacting {}: {e}", target.provider)
            };
            Err(DispatchError {
                status: None,
                message: msg,
            })
        }
    }
}

pub fn extract_error(status: u16, body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        if let Some(m) = v
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(|m| m.as_str())
        {
            return m.to_string();
        }
        if let Some(m) = v.get("message").and_then(|m| m.as_str()) {
            return m.to_string();
        }
    }
    let trimmed: String = text.chars().take(300).collect();
    if trimmed.trim().is_empty() {
        format!("upstream returned HTTP {status}")
    } else {
        trimmed
    }
}

pub fn record_usage_from_json(st: &AppState, provider: &str, json: &Value) {
    let usage = json.get("usage");
    let prompt = usage
        .and_then(|u| u.get("prompt_tokens").or_else(|| u.get("input_tokens")))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let completion = usage
        .and_then(|u| u.get("completion_tokens").or_else(|| u.get("output_tokens")))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    st.stats.record_success(provider, prompt, completion);
}

pub struct RaceResult {
    pub winner: Option<(reqwest::Response, usize)>,
    pub last_status: Option<u16>,
    pub last_message: String,
}

/// Hedged racing: start target 0 immediately and each next target after
/// `delay_ms` if no earlier target has answered. The first 2xx response wins.
pub async fn race_targets(
    st: &AppState,
    targets: &[Target],
    body: &Value,
    stream: bool,
    delay_ms: u64,
) -> RaceResult {
    use tokio::sync::mpsc;
    let total = targets.len();
    let (tx, mut rx) = mpsc::channel::<(usize, Result<reqwest::Response, DispatchError>)>(total.max(1));
    let mut handles = Vec::with_capacity(total);
    for (i, target) in targets.iter().enumerate() {
        let st_c = st.clone();
        let t = target.clone();
        let body_c = body.clone();
        let tx_c = tx.clone();
        let delay = delay_ms.saturating_mul(i as u64);
        handles.push(tokio::spawn(async move {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let res = send(&st_c, &t, &body_c, stream).await;
            let _ = tx_c.send((i, res)).await;
        }));
    }
    drop(tx);
    let mut last_status: Option<u16> = None;
    let mut last_message = String::from("no upstream targets available");
    let mut received = 0usize;
    while received < total {
        match rx.recv().await {
            Some((i, Ok(resp))) => {
                if resp.status().is_success() {
                    for h in handles.iter() {
                        h.abort();
                    }
                    return RaceResult {
                        winner: Some((resp, i)),
                        last_status,
                        last_message,
                    };
                }
                let status = resp.status();
                let bytes = resp.bytes().await.unwrap_or_default();
                let msg = extract_error(status.as_u16(), &bytes);
                st.breaker.record_failure(&targets[i].provider, Some(status.as_u16()), &msg);
                st.stats.record_failure(&targets[i].provider);
                last_status = Some(status.as_u16());
                last_message = msg;
                received += 1;
            }
            Some((i, Err(e))) => {
                st.breaker.record_failure(&targets[i].provider, e.status, &e.message);
                st.stats.record_failure(&targets[i].provider);
                if last_status.is_none() {
                    last_status = e.status;
                }
                last_message = e.message;
                received += 1;
            }
            None => break,
        }
    }
    RaceResult {
        winner: None,
        last_status,
        last_message,
    }
}
