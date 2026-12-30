use crate::auth;
use crate::http_util::{anthropic_error, json_response};
use crate::openai::reqwest_status_to_axum;
use crate::routing::{self, Route, Target};
use crate::state::AppState;
use crate::upstream::{self, extract_error, record_usage_from_json};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::Json;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

pub fn gen_id(prefix: &str) -> String {
    let n = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    format!("{prefix}_{t:x}{n:x}")
}

fn blocks_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|b| {
                b.get("text")
                    .and_then(|t| t.as_str())
                    .map(|s| s.to_string())
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

pub fn to_openai_request(req: &Value) -> Result<Value, String> {
    if !req.is_object() {
        return Err("request body must be a JSON object".to_string());
    }
    let model = req
        .get("model")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "model is required".to_string())?;
    let mut messages: Vec<Value> = Vec::new();

    if let Some(sys) = req.get("system") {
        let text = blocks_text(sys);
        if !text.is_empty() {
            messages.push(json!({"role": "system", "content": text}));
        }
    }

    let input_messages = req
        .get("messages")
        .and_then(|m| m.as_array())
        .ok_or_else(|| "messages must be an array".to_string())?;
    for msg in input_messages {
        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        match msg.get("content") {
            Some(Value::String(s)) => {
                messages.push(json!({"role": role, "content": s}));
            }
            Some(Value::Array(blocks)) => {
                if role == "assistant" {
                    let mut text = String::new();
                    let mut tool_calls: Vec<Value> = Vec::new();
                    for b in blocks {
                        match b.get("type").and_then(|v| v.as_str()) {
                            Some("text") => {
                                if let Some(t) = b.get("text").and_then(|v| v.as_str()) {
                                    text.push_str(t);
                                }
                            }
                            Some("tool_use") => {
                                let id = b
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| gen_id("call"));
                                let name = b
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let args = b.get("input").cloned().unwrap_or_else(|| json!({}));
                                let args_str =
                                    serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
                                tool_calls.push(json!({
                                    "id": id,
                                    "type": "function",
                                    "function": {"name": name, "arguments": args_str}
                                }));
                            }
                            _ => {}
                        }
                    }
                    let mut m = serde_json::Map::new();
                    m.insert("role".into(), json!("assistant"));
                    if text.is_empty() && !tool_calls.is_empty() {
                        m.insert("content".into(), Value::Null);
                    } else {
                        m.insert("content".into(), Value::String(text));
                    }
                    if !tool_calls.is_empty() {
                        m.insert("tool_calls".into(), Value::Array(tool_calls));
                    }
                    messages.push(Value::Object(m));
                } else {
                    let mut parts: Vec<Value> = Vec::new();
                    for b in blocks {
                        match b.get("type").and_then(|v| v.as_str()) {
                            Some("text") => {
                                parts.push(json!({
                                    "type": "text",
                                    "text": b.get("text").and_then(|v| v.as_str()).unwrap_or("")
                                }));
                            }
                            Some("image") => {
                                if let Some(src) = b.get("source") {
                                    if src.get("type").and_then(|v| v.as_str()) == Some("base64") {
                                        let mt = src
                                            .get("media_type")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("image/png");
                                        let data =
                                            src.get("data").and_then(|v| v.as_str()).unwrap_or("");
                                        parts.push(json!({
                                            "type": "image_url",
                                            "image_url": {"url": format!("data:{mt};base64,{data}")}
                                        }));
                                    } else if let Some(u) = src.get("url").and_then(|v| v.as_str()) {
                                        parts.push(json!({
                                            "type": "image_url",
                                            "image_url": {"url": u}
                                        }));
                                    }
                                }
                            }
                            Some("tool_result") => {
                                let id = b
                                    .get("tool_use_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let content = b
                                    .get("content")
                                    .map(blocks_text)
                                    .unwrap_or_default();
                                messages.push(json!({
                                    "role": "tool",
                                    "tool_call_id": id,
                                    "content": content
                                }));
                            }
                            _ => {}
                        }
                    }
                    if !parts.is_empty() {
                        if parts.len() == 1 && parts[0].get("type").and_then(|v| v.as_str()) == Some("text") {
                            messages.push(json!({
                                "role": "user",
                                "content": parts[0].get("text").cloned().unwrap_or(json!(""))
                            }));
                        } else {
                            messages.push(json!({"role": "user", "content": parts}));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut out = json!({"model": model, "messages": messages});
    for key in ["max_tokens", "temperature", "top_p"] {
        if let Some(v) = req.get(key) {
            out[key] = v.clone();
        }
    }
    if let Some(stop) = req.get("stop_sequences") {
        out["stop"] = stop.clone();
    }
    if let Some(stream) = req.get("stream") {
        out["stream"] = stream.clone();
    }
    if let Some(tools) = req.get("tools").and_then(|v| v.as_array()) {
        let converted: Vec<Value> = tools
            .iter()
            .filter(|t| t.get("type").and_then(|v| v.as_str()).map(|x| x == "custom" || x.is_empty()).unwrap_or(true))
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                        "description": t.get("description").cloned().unwrap_or(json!("")),
                        "parameters": t.get("input_schema").cloned().unwrap_or_else(|| json!({"type":"object","properties":{}})),
                    }
                })
            })
            .collect();
        if !converted.is_empty() {
            out["tools"] = Value::Array(converted);
        }
    }
    if let Some(tc) = req.get("tool_choice") {
        let ty = tc.get("type").and_then(|v| v.as_str()).unwrap_or("auto");
        match ty {
            "auto" => out["tool_choice"] = json!("auto"),
            "any" => out["tool_choice"] = json!("required"),
            "none" => out["tool_choice"] = json!("none"),
            "tool" => {
                if let Some(name) = tc.get("name").and_then(|v| v.as_str()) {
                    out["tool_choice"] = json!({"type": "function", "function": {"name": name}});
                }
            }
            _ => {}
        }
    }
    if let Some(meta) = req.get("metadata").and_then(|m| m.get("user_id")).and_then(|v| v.as_str()) {
        out["user"] = json!(meta);
    }
    if req.get("stream").and_then(|v| v.as_bool()).unwrap_or(false) {
        out["stream_options"] = json!({"include_usage": true});
    }
    Ok(out)
}

fn map_stop_reason(finish: Option<&str>) -> &'static str {
    match finish {
        Some("length") => "max_tokens",
        Some("tool_calls") | Some("function_call") => "tool_use",
        Some("stop") | Some(_) | None => "end_turn",
    }
}

pub fn to_anthropic_response(openai: &Value, requested_model: &str) -> Value {
    let choice = openai
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|c| c.first());
    let msg = choice
        .and_then(|c| c.get("message"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut content: Vec<Value> = Vec::new();
    if let Some(r) = msg.get("reasoning_content").and_then(|v| v.as_str()) {
        if !r.is_empty() {
            content.push(json!({"type": "thinking", "thinking": r}));
        }
    }
    if let Some(t) = msg.get("content").and_then(|v| v.as_str()) {
        if !t.is_empty() {
            content.push(json!({"type": "text", "text": t}));
        }
    }
    if let Some(tcs) = msg.get("tool_calls").and_then(|v| v.as_array()) {
        for tc in tcs {
            let id = tc
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| gen_id("toolu"));
            let name = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let args = tc
                .get("function")
                .and_then(|f| f.get("arguments"))
                .and_then(|v| v.as_str())
                .unwrap_or("{}");
            let input: Value = serde_json::from_str(args).unwrap_or_else(|_| json!({"_raw": args}));
            content.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
        }
    }
    if content.is_empty() {
        content.push(json!({"type": "text", "text": ""}));
    }
    let finish = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(|v| v.as_str());
    let prompt_tokens = openai
        .get("usage")
        .and_then(|u| u.get("prompt_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let completion_tokens = openai
        .get("usage")
        .and_then(|u| u.get("completion_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let id = openai
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| gen_id("msg"));
    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": requested_model,
        "content": content,
        "stop_reason": map_stop_reason(finish),
        "stop_sequence": null,
        "usage": {
            "input_tokens": prompt_tokens,
            "output_tokens": completion_tokens
        }
    })
}

fn sse_event(event: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

struct StreamState {
    requested_model: String,
    message_id: String,
    next_index: usize,
    thinking_idx: Option<usize>,
    text_idx: Option<usize>,
    tool_idx: HashMap<u64, usize>,
    open: Vec<usize>,
    finish_reason: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    finished: bool,
}

impl StreamState {
    fn new(requested_model: String) -> Self {
        StreamState {
            requested_model,
            message_id: gen_id("msg"),
            next_index: 0,
            thinking_idx: None,
            text_idx: None,
            tool_idx: HashMap::new(),
            open: Vec::new(),
            finish_reason: None,
            input_tokens: 0,
            output_tokens: 0,
            finished: false,
        }
    }

    fn alloc_block(&mut self) -> usize {
        let i = self.next_index;
        self.next_index += 1;
        self.open.push(i);
        i
    }

    fn close_block(&mut self, index: usize, events: &mut Vec<(&'static str, Value)>) {
        if self.open.iter().position(|x| *x == index).is_some() {
            self.open.retain(|x| *x != index);
            events.push((
                "content_block_stop",
                json!({"type": "content_block_stop", "index": index}),
            ));
        }
    }

    fn start_events(&self) -> Vec<(&'static str, Value)> {
        vec![(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.requested_model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {"input_tokens": 0, "output_tokens": 0}
                }
            }),
        )]
    }

    fn process(&mut self, chunk: &Value) -> Vec<(&'static str, Value)> {
        let mut events: Vec<(&'static str, Value)> = Vec::new();
        if let Some(usage) = chunk.get("usage") {
            if let Some(v) = usage.get("prompt_tokens").and_then(|v| v.as_u64()) {
                self.input_tokens = v;
            }
            if let Some(v) = usage.get("completion_tokens").and_then(|v| v.as_u64()) {
                self.output_tokens = v;
            }
        }
        let Some(choices) = chunk.get("choices").and_then(|c| c.as_array()) else {
            return events;
        };
        for choice in choices {
            let delta = choice.get("delta").cloned().unwrap_or_else(|| json!({}));
            if let Some(r) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(|v| v.as_str())
            {
                if !r.is_empty() {
                    if self.thinking_idx.is_none() {
                        let idx = self.alloc_block();
                        self.thinking_idx = Some(idx);
                        events.push((
                            "content_block_start",
                            json!({
                                "type": "content_block_start",
                                "index": idx,
                                "content_block": {"type": "thinking", "thinking": ""}
                            }),
                        ));
                    }
                    let idx = self.thinking_idx.unwrap();
                    events.push((
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": {"type": "thinking_delta", "thinking": r}
                        }),
                    ));
                }
            }
            if let Some(t) = delta.get("content").and_then(|v| v.as_str()) {
                if !t.is_empty() {
                    if self.text_idx.is_none() {
                        if let Some(ti) = self.thinking_idx.take() {
                            self.close_block(ti, &mut events);
                        }
                        let idx = self.alloc_block();
                        self.text_idx = Some(idx);
                        events.push((
                            "content_block_start",
                            json!({
                                "type": "content_block_start",
                                "index": idx,
                                "content_block": {"type": "text", "text": ""}
                            }),
                        ));
                    }
                    let idx = self.text_idx.unwrap();
                    events.push((
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": {"type": "text_delta", "text": t}
                        }),
                    ));
                }
            }
            if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                for tc in tcs {
                    let key = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                    if !self.tool_idx.contains_key(&key) {
                        if let Some(ti) = self.thinking_idx.take() {
                            self.close_block(ti, &mut events);
                        }
                        if let Some(tx) = self.text_idx.take() {
                            self.close_block(tx, &mut events);
                        }
                        let idx = self.alloc_block();
                        self.tool_idx.insert(key, idx);
                        let id = tc
                            .get("id")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| gen_id("toolu"));
                        let name = tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        events.push((
                            "content_block_start",
                            json!({
                                "type": "content_block_start",
                                "index": idx,
                                "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}
                            }),
                        ));
                    }
                    if let Some(args) = tc
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(|v| v.as_str())
                    {
                        if !args.is_empty() {
                            let idx = self.tool_idx[&key];
                            events.push((
                                "content_block_delta",
                                json!({
                                    "type": "content_block_delta",
                                    "index": idx,
                                    "delta": {"type": "input_json_delta", "partial_json": args}
                                }),
                            ));
                        }
                    }
                }
            }
            if let Some(fr) = choice.get("finish_reason").and_then(|v| v.as_str()) {
                self.finish_reason = Some(fr.to_string());
            }
        }
        events
    }

    fn finish(&mut self) -> Vec<(&'static str, Value)> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        let mut events: Vec<(&'static str, Value)> = Vec::new();
        let open = std::mem::take(&mut self.open);
        for idx in open {
            events.push((
                "content_block_stop",
                json!({"type": "content_block_stop", "index": idx}),
            ));
        }
        let stop_reason = map_stop_reason(self.finish_reason.as_deref());
        events.push((
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": stop_reason, "stop_sequence": null},
                "usage": {"output_tokens": self.output_tokens}
            }),
        ));
        events.push(("message_stop", json!({"type": "message_stop"})));
        events
    }
}

pub fn translate_stream(resp: reqwest::Response, requested_model: String) -> Body {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    tokio::spawn(async move {
        let mut state = StreamState::new(requested_model);
        for (name, data) in state.start_events() {
            if tx.send(Ok(sse_event(name, &data))).await.is_err() {
                return;
            }
        }
        let mut upstream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        'outer: while let Some(chunk) = upstream.next().await {
            let Ok(bytes) = chunk else { break };
            buf.extend_from_slice(&bytes);
            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line_bytes[..line_bytes.len() - 1]);
                let line = line.trim_end_matches('\r');
                let Some(rest) = line.strip_prefix("data:") else { continue };
                let data = rest.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                let Ok(json) = serde_json::from_str::<Value>(data) else { continue };
                for (name, ev) in state.process(&json) {
                    if tx.send(Ok(sse_event(name, &ev))).await.is_err() {
                        break 'outer;
                    }
                }
            }
        }
        for (name, ev) in state.finish() {
            if tx.send(Ok(sse_event(name, &ev))).await.is_err() {
                return;
            }
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Body::from_stream(stream)
}

pub async fn count_tokens(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(_resp) = auth::check(&st, &headers) {
        return _resp;
    }
    let text = body.to_string();
    let input_tokens = ((text.len() as u64) / 4).max(1);
    json_response(StatusCode::OK, json!({"input_tokens": input_tokens}))
}

pub async fn messages(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    st.stats.record_request();
    if auth::check(&st, &headers).is_err() {
        st.stats.record_error();
        return anthropic_error(StatusCode::UNAUTHORIZED, "Invalid API key", "authentication_error");
    }
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut openai_body = match to_openai_request(&body) {
        Ok(b) => b,
        Err(e) => {
            st.stats.record_error();
            return anthropic_error(StatusCode::BAD_REQUEST, &e, "invalid_request_error");
        }
    };
    let prep = crate::vision::prepare_chat(&st, &model, &mut openai_body).await;
    let mut resp = messages_core(st, model, stream, openai_body).await;
    crate::vision::apply_headers(&mut resp, &prep);
    resp
}

async fn messages_core(st: AppState, model: String, stream: bool, openai_body: Value) -> Response {
    let catalog = st.cat();
    let config = st.cfg();
    if config.log_requests {
        eprintln!("[req] POST /v1/messages model={} stream={}", model, stream);
    }
    let route = match routing::resolve(&model, &catalog, &config) {
        Ok(r) => r,
        Err(e) => {
            st.stats.record_error();
            let status = match e {
                routing::ResolveError::NotRoutable { .. } => StatusCode::BAD_GATEWAY,
                _ => StatusCode::NOT_FOUND,
            };
            return anthropic_error(status, &e.message(), "invalid_request_error");
        }
    };
    let targets = routing::order_targets(&route, &st.breaker, &st.combo_rr);
    let is_combo = route.combo.is_some();
    let total = targets.len();

    let is_hedged = is_combo
        && total > 1
        && matches!(route.strategy.as_str(), "hedge" | "hedged" | "race");
    if is_hedged {
        let delay = route
            .combo
            .as_ref()
            .and_then(|c| config.combos.get(c))
            .and_then(|c| c.hedge_delay_ms)
            .unwrap_or(config.hedge_delay_ms);
        let race = upstream::race_targets(&st, &targets, &openai_body, stream, delay).await;
        if let Some((resp, idx)) = race.winner {
            let target = &targets[idx];
            st.breaker.record_success(&target.provider);
            if stream {
                st.stats.record_success(&target.provider, 0, 0);
                let out = translate_stream(resp, model.clone());
                let mut b = Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                    .header(header::CACHE_CONTROL, "no-cache")
                    .header("x-accel-buffering", "no");
                b = anthropic_headers(b, target, idx + 1, total, &route);
                return b.body(out).unwrap_or_else(|_| {
                    anthropic_error(StatusCode::INTERNAL_SERVER_ERROR, "failed to build stream", "api_error")
                });
            }
            return anthropic_from_bytes(resp, &st, target, idx + 1, total, &route, &model).await;
        }
        st.stats.record_error();
        let status = race
            .last_status
            .and_then(|s| StatusCode::from_u16(s).ok())
            .unwrap_or(StatusCode::BAD_GATEWAY);
        return anthropic_error(status, &race.last_message, "api_error");
    }

    let mut last_status = StatusCode::BAD_GATEWAY;
    let mut last_msg = String::from("no upstream targets available");

    for (i, target) in targets.iter().enumerate() {
        if i > 0 {
            st.stats.record_failover();
        }
        match upstream::send(&st, target, &openai_body, stream).await {
            Ok(resp) => {
                let status = reqwest_status_to_axum(resp.status());
                if resp.status().is_success() {
                    st.breaker.record_success(&target.provider);
                    if stream {
                        st.stats.record_success(&target.provider, 0, 0);
                        let body = translate_stream(resp, model.clone());
                        let mut b = Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                            .header(header::CACHE_CONTROL, "no-cache")
                            .header("x-accel-buffering", "no");
                        b = anthropic_headers(b, target, i + 1, total, &route);
                        return b.body(body).unwrap_or_else(|_| {
                            anthropic_error(StatusCode::INTERNAL_SERVER_ERROR, "failed to build stream", "api_error")
                        });
                    }
                    let bytes = match resp.bytes().await {
                        Ok(b) => b,
                        Err(e) => {
                            let msg = format!("failed to read upstream body: {e}");
                            st.breaker.record_failure(&target.provider, None, &msg);
                            st.stats.record_failure(&target.provider);
                            last_msg = msg;
                            continue;
                        }
                    };
                    let json_val: Value = match serde_json::from_slice(&bytes) {
                        Ok(v) => v,
                        Err(e) => {
                            let msg = format!("upstream returned invalid JSON: {e}");
                            st.breaker.record_failure(&target.provider, None, &msg);
                            st.stats.record_failure(&target.provider);
                            if !is_combo {
                                st.stats.record_error();
                                return anthropic_error(StatusCode::BAD_GATEWAY, &msg, "api_error");
                            }
                            last_msg = msg;
                            continue;
                        }
                    };
                    record_usage_from_json(&st, &target.provider, &json_val);
                    let anthropic = to_anthropic_response(&json_val, &model);
                    let mut b = Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json");
                    b = anthropic_headers(b, target, i + 1, total, &route);
                    return b
                        .body(Body::from(serde_json::to_vec(&anthropic).unwrap_or_default()))
                        .unwrap_or_else(|_| {
                            anthropic_error(StatusCode::INTERNAL_SERVER_ERROR, "failed to build response", "api_error")
                        });
                } else {
                    let bytes = resp.bytes().await.unwrap_or_default();
                    let msg = extract_error(status.as_u16(), &bytes);
                    st.breaker.record_failure(&target.provider, Some(status.as_u16()), &msg);
                    st.stats.record_failure(&target.provider);
                    if !is_combo {
                        st.stats.record_error();
                        let ty = match status.as_u16() {
                            429 => "rate_limit_error",
                            401 | 403 => "authentication_error",
                            400 => "invalid_request_error",
                            529 | 503 => "overloaded_error",
                            _ => "api_error",
                        };
                        return anthropic_error(status, &msg, ty);
                    }
                    last_status = status;
                    last_msg = msg;
                }
            }
            Err(e) => {
                let status = e
                    .status
                    .and_then(|s| StatusCode::from_u16(s).ok())
                    .unwrap_or(StatusCode::BAD_GATEWAY);
                st.breaker.record_failure(&target.provider, e.status, &e.message);
                st.stats.record_failure(&target.provider);
                if !is_combo {
                    st.stats.record_error();
                    let ty = if status == StatusCode::TOO_MANY_REQUESTS {
                        "rate_limit_error"
                    } else {
                        "api_error"
                    };
                    return anthropic_error(status, &e.message, ty);
                }
                last_status = status;
                last_msg = e.message;
            }
        }
    }
    st.stats.record_error();
    anthropic_error(last_status, &last_msg, "api_error")
}

fn anthropic_headers(
    mut b: axum::http::response::Builder,
    target: &Target,
    attempt: usize,
    total: usize,
    route: &Route,
) -> axum::http::response::Builder {
    b = b
        .header("x-routerx-provider", target.provider.as_str())
        .header("x-routerx-model", target.model.as_str())
        .header("x-routerx-attempts", attempt.to_string());
    if total > 1 {
        b = b.header("x-routerx-targets", total.to_string());
    }
    if let Some(combo) = route.combo.as_ref() {
        b = b.header("x-routerx-combo", combo.as_str());
    }
    b
}


async fn anthropic_from_bytes(
    resp: reqwest::Response,
    st: &AppState,
    target: &Target,
    attempt: usize,
    total: usize,
    route: &Route,
    model: &str,
) -> Response {
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            let msg = format!("failed to read upstream body: {e}");
            st.breaker.record_failure(&target.provider, None, &msg);
            st.stats.record_failure(&target.provider);
            return anthropic_error(StatusCode::BAD_GATEWAY, &msg, "api_error");
        }
    };
    let json_val: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("upstream returned invalid JSON: {e}");
            st.breaker.record_failure(&target.provider, None, &msg);
            st.stats.record_failure(&target.provider);
            return anthropic_error(StatusCode::BAD_GATEWAY, &msg, "api_error");
        }
    };
    record_usage_from_json(st, &target.provider, &json_val);
    let anthropic = to_anthropic_response(&json_val, model);
    let mut b = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json");
    b = anthropic_headers(b, target, attempt, total, route);
    b.body(Body::from(serde_json::to_vec(&anthropic).unwrap_or_default()))
        .unwrap_or_else(|_| {
            anthropic_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to build response",
                "api_error",
            )
        })
}
