use crate::routing::{self, Target};
use crate::state::AppState;
use crate::upstream::{self, extract_error};
use axum::http::{HeaderName, HeaderValue};
use axum::response::Response;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub const VISION_ALIASES: &[&str] = &["vision", "blood-vision"];

const VISION_CACHE_MAX: usize = 256;
const VISION_CACHE_TTL_SECS: u64 = 24 * 3600;
const CONTEXT_MAX_CHARS: usize = 2500;
const VISION_MAX_TOKENS: u64 = 3000;

const CAPABILITY_PATTERNS: &[&str] = &[
    "vision",
    "-vl",
    "vl-",
    ":vl",
    "omni",
    "llava",
    "pixtral",
    "internvl",
    "minicpm-v",
    "moondream",
    "gpt-4o",
    "gpt-4.1",
    "gpt-4.5",
    "gpt-5",
    "claude-3",
    "claude-4",
    "claude-sonnet-4",
    "claude-opus-4",
    "claude-haiku-4",
    "gemini",
    "llama-4",
    "grok-2-vision",
    "grok-4",
    "inkling",
    "qwen4",
];

const VISION_PROMPT: &str = "You are the vision module of an LLM router. Describe the attached image exhaustively so a text-only model can answer any follow-up question about it.\nInclude:\n1. Verbatim transcription of ALL visible text (OCR), preserving line breaks, tables and reading order.\n2. Scene, layout, people, objects, colors and spatial relationships.\n3. For screenshots/UI: application or window name, menus, buttons, inputs, labels, icons, states, and approximate coordinates (pixels if the image size is apparent, otherwise percentages of width x height) for every interactive element, plus any visible cursor/selection/focus.\n4. Charts, diagrams or tables: axes, values, legends and trends.\n5. Any code, errors, logs or numbers exactly as shown.\nBe thorough and literal. Output plain text with short section headings and no preamble.";

pub struct VisionCacheEntry {
    pub text: String,
    pub at: Instant,
}

#[derive(Default)]
pub struct VisionPrep {
    pub headers: Vec<(&'static str, String)>,
}

pub fn is_vision_alias(model: &str) -> bool {
    let m = model.trim();
    VISION_ALIASES.iter().any(|a| a.eq_ignore_ascii_case(m))
}

pub fn is_vision_capable(model: &str, extra: &[String]) -> bool {
    let m = model.to_ascii_lowercase();
    if CAPABILITY_PATTERNS.iter().any(|p| m.contains(p)) {
        return true;
    }
    extra.iter().any(|p| {
        let p = p.trim().to_ascii_lowercase();
        !p.is_empty() && m.contains(&p)
    })
}

struct ImageSlot {
    msg: usize,
    part: usize,
    url: String,
}

fn part_image_url(part: &Value) -> Option<String> {
    let ty = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match ty {
        "image_url" | "input_image" => {
            let field = part.get("image_url").or_else(|| part.get("url"))?;
            if let Some(s) = field.as_str() {
                return Some(s.to_string());
            }
            field
                .get("url")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        }
        "image" => {
            let src = part.get("source")?;
            if let Some(u) = src.get("url").and_then(|v| v.as_str()) {
                return Some(u.to_string());
            }
            if src.get("type").and_then(|v| v.as_str()) == Some("base64") {
                let mt = src
                    .get("media_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("image/png");
                let data = src.get("data").and_then(|v| v.as_str()).unwrap_or("");
                if !data.is_empty() {
                    return Some(format!("data:{mt};base64,{data}"));
                }
            }
            None
        }
        _ => None,
    }
}

fn collect_images(body: &Value) -> Vec<ImageSlot> {
    let mut slots = Vec::new();
    let Some(messages) = body.get("messages").and_then(|m| m.as_array()) else {
        return slots;
    };
    for (mi, msg) in messages.iter().enumerate() {
        let Some(parts) = msg.get("content").and_then(|c| c.as_array()) else {
            continue;
        };
        for (pi, part) in parts.iter().enumerate() {
            if let Some(url) = part_image_url(part) {
                if !url.is_empty() {
                    slots.push(ImageSlot {
                        msg: mi,
                        part: pi,
                        url,
                    });
                }
            }
        }
    }
    slots
}

fn conversation_context(body: &Value) -> String {
    let mut texts: Vec<String> = Vec::new();
    if let Some(msgs) = body.get("messages").and_then(|m| m.as_array()) {
        for m in msgs {
            match m.get("content") {
                Some(Value::String(s)) => {
                    if !s.trim().is_empty() {
                        texts.push(s.clone());
                    }
                }
                Some(Value::Array(parts)) => {
                    for p in parts {
                        if p.get("type").and_then(|t| t.as_str()) == Some("text") {
                            if let Some(t) = p.get("text").and_then(|t| t.as_str()) {
                                if !t.trim().is_empty() {
                                    texts.push(t.to_string());
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let joined = texts.join("\n");
    let chars: Vec<char> = joined.chars().collect();
    if chars.len() > CONTEXT_MAX_CHARS {
        chars[chars.len() - CONTEXT_MAX_CHARS..].iter().collect()
    } else {
        joined
    }
}

fn build_prompt(context: &str) -> String {
    if context.trim().is_empty() {
        VISION_PROMPT.to_string()
    } else {
        format!("{VISION_PROMPT}\n\nConversation context so far (use it to focus on what matters):\n{context}")
    }
}

fn cache_key(url: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"routerx-vision-v1:");
    h.update(url.as_bytes());
    let digest = h.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn extract_description(v: &Value) -> String {
    let Some(choice) = v
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|c| c.first())
    else {
        return String::new();
    };
    let msg = choice.get("message").cloned().unwrap_or(Value::Null);
    match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

async fn call_vision(st: &AppState, url: &str, context: &str) -> Result<(String, String), String> {
    let config = st.cfg();
    let catalog = st.cat();
    let targets: Vec<Target> = routing::resolve_targets(&config.vision_models, &catalog, &config);
    if targets.is_empty() {
        return Err("no routable vision models configured".to_string());
    }
    let mut ordered: Vec<Target> = Vec::new();
    let mut open: Vec<Target> = Vec::new();
    for t in targets {
        if st.breaker.is_open(&t.provider) {
            open.push(t);
        } else {
            ordered.push(t);
        }
    }
    ordered.extend(open);
    let prompt = build_prompt(context);
    let mut last_err = String::from("vision call failed");
    let mut attempts: Vec<Target> = Vec::with_capacity(ordered.len() * 2);
    attempts.extend(ordered.iter().cloned());
    if ordered.len() > 1 {
        attempts.extend(ordered.iter().cloned());
    }
    for (attempt_idx, target) in attempts.into_iter().enumerate() {
        if attempt_idx == ordered.len() {
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
        let vbody = json!({
            "model": target.model,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": url}},
                    {"type": "text", "text": prompt}
                ]
            }],
            "max_tokens": VISION_MAX_TOKENS,
            "temperature": 0.1,
            "stream": false
        });
        st.stats.vision_calls.fetch_add(1, Ordering::Relaxed);
        let timeout = Duration::from_millis(config.vision_timeout_ms.max(1000));
        let attempt = tokio::time::timeout(timeout, async {
            match upstream::send(st, &target, &vbody, false).await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let bytes = resp.bytes().await.unwrap_or_default();
                    (status, bytes)
                }
                Err(e) => (
                    e.status.unwrap_or(0),
                    bytes::Bytes::from(e.message.into_bytes()),
                ),
            }
        })
        .await;
        match attempt {
            Ok((status, bytes)) if (200..300).contains(&status) => {
                let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
                    last_err = format!(
                        "vision upstream {}/{} returned invalid JSON",
                        target.provider, target.model
                    );
                    st.breaker.record_failure(&target.provider, Some(status), &last_err);
                    st.stats.record_failure(&target.provider);
                    continue;
                };
                let text = extract_description(&v);
                if text.trim().is_empty() {
                    last_err = format!(
                        "vision upstream {}/{} returned an empty description",
                        target.provider, target.model
                    );
                    st.breaker.record_failure(&target.provider, Some(status), &last_err);
                    st.stats.record_failure(&target.provider);
                    continue;
                }
                st.breaker.record_success(&target.provider);
                st.stats.record_success(&target.provider, 0, 0);
                st.stats.vision_descriptions.fetch_add(1, Ordering::Relaxed);
                return Ok((
                    text.trim().to_string(),
                    format!("{}/{}", target.provider, target.model),
                ));
            }
            Ok((status, bytes)) => {
                last_err = if status == 0 {
                    String::from_utf8_lossy(&bytes).to_string()
                } else {
                    extract_error(status, &bytes)
                };
                st.breaker.record_failure(
                    &target.provider,
                    if status == 0 { None } else { Some(status) },
                    &last_err,
                );
                st.stats.record_failure(&target.provider);
            }
            Err(_) => {
                last_err = format!(
                    "vision call to {}/{} timed out after {} ms",
                    target.provider, target.model, config.vision_timeout_ms
                );
                st.breaker.record_failure(&target.provider, None, &last_err);
                st.stats.record_failure(&target.provider);
            }
        }
    }
    st.stats.vision_failures.fetch_add(1, Ordering::Relaxed);
    Err(last_err)
}

/// Detect image parts, convert them into `[vision: ...]` text blocks when the
/// requested model is not known vision-capable, and return response headers
/// describing what happened. Fails open: if every vision call fails the request
/// is forwarded unchanged and `x-routerx-vision: failed-open` is set.
pub async fn prepare_chat(st: &AppState, model: &str, body: &mut Value) -> VisionPrep {
    let mut prep = VisionPrep::default();
    let slots = collect_images(body);
    if slots.is_empty() {
        return prep;
    }
    prep.headers
        .push(("x-routerx-vision-images", slots.len().to_string()));
    let config = st.cfg();
    if is_vision_alias(model) {
        prep.headers.push(("x-routerx-vision", "direct".to_string()));
        prep.headers
            .push(("x-routerx-vision-model", config.vision_models.join(",")));
        return prep;
    }
    if !config.vision_enable {
        prep.headers.push(("x-routerx-vision", "disabled".to_string()));
        return prep;
    }
    let catalog = st.cat();
    let route = match routing::resolve(model, &catalog, &config) {
        Ok(r) => r,
        Err(_) => return prep,
    };
    let ordered = routing::order_targets(&route, &st.breaker, &st.combo_rr);
    let primary_vision = ordered
        .first()
        .map(|t| is_vision_capable(&t.model, &config.vision_capable))
        .unwrap_or(false);
    if primary_vision {
        prep.headers
            .push(("x-routerx-vision", "passthrough".to_string()));
        return prep;
    }

    let context = conversation_context(body);
    let cache_enabled = config.vision_cache;
    let mut results: Vec<Option<(String, String)>> = vec![None; slots.len()];
    let mut pending: Vec<(usize, String)> = Vec::new();
    let mut cache_hits = 0usize;
    {
        let mut cache = st.vision_cache.lock().unwrap();
        let now = Instant::now();
        cache.retain(|_, e| now.duration_since(e.at).as_secs() < VISION_CACHE_TTL_SECS);
        for (i, slot) in slots.iter().enumerate() {
            if cache_enabled {
                let key = cache_key(&slot.url);
                if let Some(entry) = cache.get(&key) {
                    results[i] = Some((entry.text.clone(), "cache".to_string()));
                    cache_hits += 1;
                    st.stats.vision_cache_hits.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
            pending.push((i, slot.url.clone()));
        }
    }
    if cache_hits > 0 {
        let label = if cache_hits == slots.len() { "hit" } else { "partial" };
        prep.headers.push(("x-routerx-vision-cache", label.to_string()));
    }

    if !pending.is_empty() {
        let mut unique_urls: Vec<String> = Vec::new();
        for (_, url) in &pending {
            if !unique_urls.contains(url) {
                unique_urls.push(url.clone());
            }
        }
        let futs = unique_urls.iter().map(|u| call_vision(st, u, &context));
        let outputs = futures_util::future::join_all(futs).await;
        let mut by_url: HashMap<String, Result<(String, String), String>> = HashMap::new();
        for (url, res) in unique_urls.into_iter().zip(outputs.into_iter()) {
            if let Ok((text, _)) = &res {
                if cache_enabled {
                    let key = cache_key(&url);
                    let mut cache = st.vision_cache.lock().unwrap();
                    if cache.len() >= VISION_CACHE_MAX {
                        if let Some(oldest) = cache
                            .iter()
                            .min_by_key(|(_, e)| e.at)
                            .map(|(k, _)| k.clone())
                        {
                            cache.remove(&oldest);
                        }
                    }
                    cache.insert(
                        key,
                        VisionCacheEntry {
                            text: text.clone(),
                            at: Instant::now(),
                        },
                    );
                }
            }
            by_url.insert(url, res);
        }
        for (i, url) in pending {
            if let Some(Ok((text, model_used))) = by_url.get(&url) {
                results[i] = Some((text.clone(), model_used.clone()));
            }
        }
    }

    let mut rewritten = 0usize;
    let mut failed = 0usize;
    let mut models_used: Vec<String> = Vec::new();
    for (i, slot) in slots.iter().enumerate() {
        if let Some((desc, model_used)) = &results[i] {
            let replaced = body
                .get_mut("messages")
                .and_then(|m| m.get_mut(slot.msg))
                .and_then(|m| m.get_mut("content"))
                .and_then(|c| c.get_mut(slot.part));
            if let Some(part) = replaced {
                *part = json!({"type": "text", "text": format!("[vision: {desc}]")});
                rewritten += 1;
                if !models_used.contains(model_used) {
                    models_used.push(model_used.clone());
                }
            } else {
                failed += 1;
            }
        } else {
            failed += 1;
        }
    }
    if rewritten > 0 {
        st.stats
            .vision_rewrites
            .fetch_add(rewritten as u64, Ordering::Relaxed);
    }
    let label = if failed == 0 {
        "rewritten"
    } else if rewritten == 0 {
        "failed-open"
    } else {
        "partial"
    };
    prep.headers.push(("x-routerx-vision", label.to_string()));
    if !models_used.is_empty() {
        prep.headers
            .push(("x-routerx-vision-model", models_used.join(",")));
    }
    prep
}

fn sanitize_header(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .take(240)
        .collect()
}

pub fn apply_headers(resp: &mut Response, prep: &VisionPrep) {
    for (name, value) in &prep.headers {
        if let (Ok(n), Ok(v)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&sanitize_header(value)),
        ) {
            resp.headers_mut().insert(n, v);
        }
    }
}
