use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use bytes::Bytes;
use futures_util::stream;
use routerx_rs::catalog::Catalog;
use routerx_rs::config::{ComboConfig, Config, ExtraProvider};
use routerx_rs::server;
use routerx_rs::state::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct MockState {
    captured: Arc<Mutex<Vec<(Value, HashMap<String, String>)>>>,
}

fn record(state: &MockState, headers: &HeaderMap, body: &Value) {
    let mut h = HashMap::new();
    for (k, v) in headers.iter() {
        h.insert(k.as_str().to_string(), v.to_str().unwrap_or("").to_string());
    }
    state.captured.lock().unwrap().push((body.clone(), h));
}

async fn mock_ok(State(s): State<MockState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    record(&s, &headers, &body);
    Json(json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion",
        "created": 1798700000,
        "model": body.get("model").and_then(|v| v.as_str()).unwrap_or(""),
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "hello from mock"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18}
    }))
    .into_response()
}

async fn mock_fail(State(s): State<MockState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    record(&s, &headers, &body);
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": {"message": "mock upstream boom", "type": "server_error"}})),
    )
        .into_response()
}

async fn mock_ratelimit(State(s): State<MockState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    record(&s, &headers, &body);
    (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({"error": {"message": "mock rate limited", "type": "rate_limit_error"}})),
    )
        .into_response()
}

fn sse_response(chunks: Vec<String>) -> Response {
    let body_stream = stream::iter(
        chunks
            .into_iter()
            .map(|c| Ok::<Bytes, std::io::Error>(Bytes::from(c))),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(body_stream))
        .unwrap()
}

async fn mock_stream(State(s): State<MockState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    record(&s, &headers, &body);
    sse_response(vec![
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n".to_string(),
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hel\"}}]}\n\n".to_string(),
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"}}]}\n\n".to_string(),
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
        "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n".to_string(),
        "data: [DONE]\n\n".to_string(),
    ])
}

async fn mock_tool(State(s): State<MockState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    record(&s, &headers, &body);
    Json(json!({
        "id": "chatcmpl-tool",
        "object": "chat.completion",
        "model": "tool-model",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "get_weather", "arguments": "{\"city\":\"Lahore\"}"}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 21, "completion_tokens": 9}
    }))
    .into_response()
}

async fn mock_toolstream(State(s): State<MockState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    record(&s, &headers, &body);
    sse_response(vec![
        "data: {\"id\":\"ts1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n".to_string(),
        "data: {\"id\":\"ts1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_9\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"q\\\":\"}}]}}]}\n\n".to_string(),
        "data: {\"id\":\"ts1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"rust\\\"}\"}}]}}]}\n\n".to_string(),
        "data: {\"id\":\"ts1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_string(),
        "data: {\"id\":\"ts1\",\"choices\":[],\"usage\":{\"prompt_tokens\":13,\"completion_tokens\":4}}\n\n".to_string(),
        "data: [DONE]\n\n".to_string(),
    ])
}


async fn mock_slow(State(s): State<MockState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    record(&s, &headers, &body);
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    Json(json!({
        "id": "chatcmpl-slow",
        "object": "chat.completion",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "slow response"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 2}
    }))
    .into_response()
}

async fn mock_embed(State(s): State<MockState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    record(&s, &headers, &body);
    Json(json!({
        "object": "list",
        "data": [{"object": "embedding", "index": 0, "embedding": [0.125, 0.25]}],
        "model": "embed-model",
        "usage": {"prompt_tokens": 3, "total_tokens": 3}
    }))
    .into_response()
}

async fn mock_vision(State(s): State<MockState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    record(&s, &headers, &body);
    Json(json!({
        "id": "chatcmpl-vision",
        "object": "chat.completion",
        "created": 1798700000,
        "model": "vision-model",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "OCR: HELLO 42; red square at (40,180)"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
    }))
    .into_response()
}

fn mock_router() -> (Router, MockState) {
    let state = MockState::default();
    let router = Router::new()
        .route("/vision", post(mock_vision))
        .route("/ok", post(mock_ok))
        .route("/fail", post(mock_fail))
        .route("/ratelimit", post(mock_ratelimit))
        .route("/stream", post(mock_stream))
        .route("/tool", post(mock_tool))
        .route("/toolstream", post(mock_toolstream))
        .route("/slow", post(mock_slow))
        .route("/v1/embeddings", post(mock_embed))
        .with_state(state.clone());
    (router, state)
}

async fn spawn(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

fn extra(id: &str, url: String, model: &str) -> ExtraProvider {
    ExtraProvider {
        id: id.to_string(),
        base_url: url,
        models: vec![model.to_string()],
        static_headers: HashMap::new(),
        default_api_key: None,
        no_auth: true,
    }
}

struct Harness {
    base: String,
    captured: Arc<Mutex<Vec<(Value, HashMap<String, String>)>>>,
    client: reqwest::Client,
}

async fn harness(combos: HashMap<String, ComboConfig>, api_keys: Vec<String>) -> Harness {
    harness_full(combos, api_keys, HashMap::new()).await
}

async fn harness_full(
    combos: HashMap<String, ComboConfig>,
    api_keys: Vec<String>,
    model_aliases: HashMap<String, String>,
) -> Harness {
    harness_vision(combos, api_keys, model_aliases, vec!["mock_vision/vision-model".to_string()]).await
}

async fn harness_vision(
    combos: HashMap<String, ComboConfig>,
    api_keys: Vec<String>,
    model_aliases: HashMap<String, String>,
    vision_models: Vec<String>,
) -> Harness {
    let (mock, mock_state) = mock_router();
    let mock_base = spawn(mock).await;
    let mut keyed = extra("mock_keyed", format!("{mock_base}/ok"), "keyed-model");
    keyed.default_api_key = Some("sk-test-key".to_string());
    keyed.no_auth = false;
    keyed
        .static_headers
        .insert("X-Custom".to_string(), "yes".to_string());
    let extras = vec![
        extra("mock_ok", format!("{mock_base}/ok"), "ok-model"),
        extra("mock_fail", format!("{mock_base}/fail"), "fail-model"),
        extra("mock_rl", format!("{mock_base}/ratelimit"), "rl-model"),
        extra("mock_stream", format!("{mock_base}/stream"), "stream-model"),
        extra("mock_tool", format!("{mock_base}/tool"), "tool-model"),
        extra(
            "mock_toolstream",
            format!("{mock_base}/toolstream"),
            "toolstream-model",
        ),
        keyed,
        extra("mock_slow", format!("{mock_base}/slow"), "slow-model"),
        extra("mock_embed", format!("{mock_base}/v1/chat/completions"), "embed-model"),
        extra("mock_vision", format!("{mock_base}/vision"), "vision-model"),
        extra("mock_vl", format!("{mock_base}/ok"), "qwen2.5-vl-72b"),
        extra("mock_toolvl", format!("{mock_base}/tool"), "tool-vl"),
    ];
    let catalog = Catalog::load(&extras);
    let config = Config {
        host: "127.0.0.1".to_string(),
        port: 0,
        api_keys,
        provider_keys: HashMap::new(),
        combos,
        connect_timeout_secs: 5,
        request_timeout_secs: 20,
        breaker_threshold: 2,
        breaker_cooldown_secs: 30,
        max_body_bytes: 1024 * 1024,
        rate_limit_rpm: 0,
        tool_max_chars: 0,
        log_requests: false,
        extra_providers: extras,
        default_combo: None,
        model_aliases,
        hedge_delay_ms: 300,
        vision_enable: true,
        vision_models,
        vision_timeout_ms: 5000,
        vision_cache: true,
        vision_capable: vec![],
    };
    let state = AppState::new(config, catalog);
    let app = server::router(state).fallback(server::fallback);
    let base = spawn(app).await;
    Harness {
        base,
        captured: mock_state.captured,
        client: reqwest::Client::new(),
    }
}

#[test]
fn catalog_has_parity_counts() {
    let catalog = Catalog::load(&[]);
    assert!(
        catalog.providers.len() >= 416,
        "expected >=416 provider entries, got {}",
        catalog.providers.len()
    );
    assert!(
        catalog.free_count() >= 248,
        "expected >=248 free models, got {}",
        catalog.free_count()
    );
    assert!(
        catalog.keyless_model_count() >= 24,
        "expected >=24 keyless models, got {}",
        catalog.keyless_model_count()
    );
    assert!(catalog.models.iter().any(|m| m.id == "oc/big-pickle"));
    assert!(catalog
        .models
        .iter()
        .any(|m| m.id == "pollinations/openai-fast" && m.keyless));
    assert_eq!(
        catalog.resolve_provider_token("oc").as_deref(),
        Some("opencode")
    );
    assert_eq!(
        catalog.resolve_provider_token("bb").as_deref(),
        Some("blackbox")
    );
}

#[test]
fn routing_resolves_provider_prefix_and_combo_fallback() {
    let mut combos = HashMap::new();
    combos.insert(
        "resilient".to_string(),
        ComboConfig {
            strategy: "fallback".to_string(),
            targets: vec![
                "oc/big-pickle".to_string(),
                "pollinations/openai-fast".to_string(),
            ],
            hedge_delay_ms: None,
        },
    );
    let catalog = Catalog::load(&[]);
    let config = Config {
        host: "127.0.0.1".to_string(),
        port: 0,
        api_keys: vec![],
        provider_keys: HashMap::new(),
        combos,
        connect_timeout_secs: 5,
        request_timeout_secs: 20,
        breaker_threshold: 3,
        breaker_cooldown_secs: 30,
        max_body_bytes: 1024 * 1024,
        rate_limit_rpm: 0,
        tool_max_chars: 0,
        log_requests: false,
        extra_providers: vec![],
        default_combo: None,
        model_aliases: HashMap::new(),
        hedge_delay_ms: 300,
        vision_enable: true,
        vision_models: vec!["mock_vision/vision-model".to_string()],
        vision_timeout_ms: 5000,
        vision_cache: true,
        vision_capable: vec![],
    };
    let r = routerx_rs::routing::resolve("oc/big-pickle", &catalog, &config).unwrap();
    assert_eq!(r.targets[0].provider, "opencode");
    assert_eq!(r.targets[0].model, "big-pickle");
    let r = routerx_rs::routing::resolve("resilient", &catalog, &config).unwrap();
    assert_eq!(r.combo.as_deref(), Some("resilient"));
    assert_eq!(r.targets.len(), 2);
    assert_eq!(r.targets[1].provider, "pollinations");
    // Unprefixed free model lookup
    let r = routerx_rs::routing::resolve("big-pickle", &catalog, &config).unwrap();
    assert_eq!(r.targets[0].provider, "opencode");
    assert!(routerx_rs::routing::resolve("does-not-exist-xyz", &catalog, &config).is_err());
}

#[test]
fn breaker_opens_after_threshold_and_resets() {
    let breaker = routerx_rs::breaker::Breaker::new(2, 30);
    assert!(!breaker.is_open("p"));
    breaker.record_failure("p", Some(500), "boom");
    assert!(!breaker.is_open("p"));
    breaker.record_failure("p", Some(500), "boom");
    assert!(breaker.is_open("p"));
    breaker.record_success("p");
    assert!(!breaker.is_open("p"));
    let snap = breaker.snapshot();
    assert_eq!(snap["p"]["successes"], 1);
    assert_eq!(snap["p"]["failures"], 2);
}

#[tokio::test]
async fn openai_non_stream_passthrough_and_auth_forwarding() {
    let h = harness(HashMap::new(), vec![]).await;
    let resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .json(&json!({
            "model": "mock_keyed/keyed-model",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("x-routerx-provider").unwrap(), "mock_keyed");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "hello from mock");
    let captured = h.captured.lock().unwrap().clone();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].0["model"], "keyed-model");
    assert_eq!(
        captured[0].1.get("authorization").map(|s| s.as_str()),
        Some("Bearer sk-test-key")
    );
    assert_eq!(
        captured[0].1.get("x-custom").map(|s| s.as_str()),
        Some("yes")
    );
}

#[tokio::test]
async fn openai_combo_failover_skips_failing_provider() {
    let mut combos = HashMap::new();
    combos.insert(
        "fallback-test".to_string(),
        ComboConfig {
            strategy: "fallback".to_string(),
            targets: vec![
                "mock_fail/fail-model".to_string(),
                "mock_ok/ok-model".to_string(),
            ],
            hedge_delay_ms: None,
        },
    );
    let h = harness(combos, vec![]).await;
    let resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .json(&json!({
            "model": "fallback-test",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("x-routerx-provider").unwrap(), "mock_ok");
    assert_eq!(resp.headers().get("x-routerx-attempts").unwrap(), "2");
    assert_eq!(resp.headers().get("x-routerx-combo").unwrap(), "fallback-test");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "hello from mock");

    // Second call should also fail over; breaker for mock_fail is now open.
    let resp2 = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .json(&json!({"model": "fallback-test", "messages": [{"role": "user", "content": "again"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), 200);
    let breaker: Value = h
        .client
        .get(format!("{}/api/breaker", h.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(breaker["providers"]["mock_fail"]["open"], true);
}

#[tokio::test]
async fn openai_single_provider_error_passthrough() {
    let h = harness(HashMap::new(), vec![]).await;
    let resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .json(&json!({"model": "mock_rl/rl-model", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 429);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["message"], "mock rate limited");
}

#[tokio::test]
async fn openai_stream_zero_copy_passthrough() {
    let h = harness(HashMap::new(), vec![]).await;
    let resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .json(&json!({
            "model": "mock_stream/stream-model",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("text/event-stream"));
    let text = resp.text().await.unwrap();
    assert!(text.contains("\"content\":\"Hel\""));
    assert!(text.contains("\"content\":\"lo\""));
    assert!(text.contains("[DONE]"));
    // Upstream model is rewritten, stream flag preserved.
    let captured = h.captured.lock().unwrap().clone();
    assert_eq!(captured[0].0["model"], "stream-model");
    assert_eq!(captured[0].0["stream"], true);
}

#[tokio::test]
async fn anthropic_non_stream_translation_with_tools() {
    let h = harness(HashMap::new(), vec![]).await;
    let resp = h
        .client
        .post(format!("{}/v1/messages", h.base))
        .json(&json!({
            "model": "mock_toolvl/tool-vl",
            "max_tokens": 256,
            "system": "You are helpful.",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "What is the weather?"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
                ]
            }],
            "tools": [{
                "name": "get_weather",
                "description": "Get weather",
                "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("x-routerx-provider").unwrap(), "mock_toolvl");
    assert_eq!(resp.headers().get("x-routerx-vision").unwrap(), "passthrough");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["type"], "message");
    assert_eq!(body["role"], "assistant");
    assert_eq!(body["model"], "mock_toolvl/tool-vl");
    assert_eq!(body["stop_reason"], "tool_use");
    assert_eq!(body["usage"]["input_tokens"], 21);
    assert_eq!(body["usage"]["output_tokens"], 9);
    let tool_use = body["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "tool_use")
        .unwrap();
    assert_eq!(tool_use["id"], "call_1");
    assert_eq!(tool_use["name"], "get_weather");
    assert_eq!(tool_use["input"]["city"], "Lahore");

    let captured = h.captured.lock().unwrap().clone();
    let upstream = &captured[0].0;
    assert_eq!(upstream["model"], "tool-vl");
    assert_eq!(upstream["max_tokens"], 256);
    assert_eq!(upstream["messages"][0]["role"], "system");
    assert_eq!(upstream["messages"][0]["content"], "You are helpful.");
    let user_content = &upstream["messages"][1]["content"];
    assert_eq!(user_content[1]["type"], "image_url");
    assert!(user_content[1]["image_url"]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));
    assert_eq!(upstream["tools"][0]["type"], "function");
    assert_eq!(upstream["tools"][0]["function"]["name"], "get_weather");
    assert_eq!(
        upstream["tools"][0]["function"]["parameters"]["properties"]["city"]["type"],
        "string"
    );
}

#[tokio::test]
async fn anthropic_stream_text_and_tool_events() {
    let h = harness(HashMap::new(), vec![]).await;

    let resp = h
        .client
        .post(format!("{}/v1/messages", h.base))
        .json(&json!({
            "model": "mock_stream/stream-model",
            "max_tokens": 64,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(text.contains("event: message_start"));
    assert!(text.contains("\"type\":\"text_delta\""));
    assert!(text.contains("\"text\":\"Hel\""));
    assert!(text.contains("\"text\":\"lo\""));
    assert!(text.contains("\"stop_reason\":\"end_turn\""));
    assert!(text.contains("event: message_stop"));
    let captured = h.captured.lock().unwrap().clone();
    assert_eq!(captured[0].0["stream"], true);
    assert_eq!(captured[0].0["stream_options"]["include_usage"], true);
    assert_eq!(captured[0].0["model"], "stream-model");

    let resp = h
        .client
        .post(format!("{}/v1/messages", h.base))
        .json(&json!({
            "model": "mock_toolstream/toolstream-model",
            "max_tokens": 64,
            "stream": true,
            "messages": [{"role": "user", "content": "lookup rust"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(text.contains("\"type\":\"tool_use\""));
    assert!(text.contains("\"partial_json\":\"{\\\"q\\\":\""));
    assert!(text.contains("\"partial_json\":\"\\\"rust\\\"}\""));
    assert!(text.contains("\"stop_reason\":\"tool_use\""));
    assert!(text.contains("\"output_tokens\":4"));
    assert!(text.contains("event: message_stop"));
}

#[tokio::test]
async fn gateway_auth_required_when_keys_configured() {
    let h = harness(HashMap::new(), vec!["sk-local-test".to_string()]).await;
    let resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .json(&json!({"model": "mock_ok/ok-model", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .header("Authorization", "Bearer sk-local-test")
        .json(&json!({"model": "mock_ok/ok-model", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = h
        .client
        .post(format!("{}/v1/messages", h.base))
        .json(&json!({"model": "mock_ok/ok-model", "max_tokens": 10, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let resp = h
        .client
        .post(format!("{}/v1/messages", h.base))
        .header("x-api-key", "sk-local-test")
        .json(&json!({"model": "mock_ok/ok-model", "max_tokens": 10, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn admin_login_keys_and_connections_flow() {
    let h = harness(HashMap::new(), vec!["sk-env-key".to_string()]).await;

    let unauth = h.client.get(format!("{}/api/admin/keys", h.base)).send().await.unwrap();
    assert_eq!(unauth.status(), 401);

    let bad = h
        .client
        .post(format!("{}/api/admin/login", h.base))
        .json(&serde_json::json!({"password": "wrong"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 401);

    let login = h
        .client
        .post(format!("{}/api/admin/login", h.base))
        .json(&serde_json::json!({"password": "103258"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    let cookie = login
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    assert!(cookie.starts_with("rx_session="));

    let keys: Value = h
        .client
        .get(format!("{}/api/admin/keys", h.base))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let list = keys["keys"].as_array().unwrap();
    assert!(list.iter().any(|k| k["key"] == "sk-env-key" && k["source"] == "env"));
    assert!(list.iter().any(|k| k["masked"].as_str().unwrap().contains('\u{2026}')));

    let created: Value = h
        .client
        .post(format!("{}/api/admin/keys", h.base))
        .header("Cookie", &cookie)
        .json(&serde_json::json!({"name": "laptop", "rateLimitRpm": 120}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let new_key = created["key"].as_str().unwrap().to_string();
    assert!(new_key.starts_with("sk-rx-"));
    let ok = h
        .client
        .get(format!("{}/v1/models", h.base))
        .header("Authorization", format!("Bearer {new_key}"))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    let del = h
        .client
        .delete(format!("{}/api/admin/keys/{}", h.base, created["id"].as_str().unwrap()))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 200);
    let revoked = h
        .client
        .get(format!("{}/v1/models", h.base))
        .header("Authorization", format!("Bearer {new_key}"))
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 401);

    let add = h
        .client
        .post(format!("{}/api/admin/connections", h.base))
        .header("Cookie", &cookie)
        .json(&serde_json::json!({
            "provider": "myapi",
            "name": "My API",
            "isCustom": true,
            "baseUrl": format!("{}/ok", h.base),
            "apiKey": "sk-upstream",
            "models": ["custom-model-x"],
            "isActive": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(add.status(), 200);
    let models: Value = h
        .client
        .get(format!("{}/v1/models", h.base))
        .header("Authorization", "Bearer sk-env-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<String> = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str().map(|s| s.to_string()))
        .collect();
    assert!(ids.iter().any(|id| id == "myapi/custom-model-x"), "custom model missing: {ids:?}");

    let put = h
        .client
        .put(format!("{}/api/admin/combos/quick", h.base))
        .header("Cookie", &cookie)
        .json(&serde_json::json!({"strategy": "round-robin", "targets": ["myapi/custom-model-x"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 200);
    let combos: Value = h
        .client
        .get(format!("{}/api/admin/combos", h.base))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(combos["combos"]["quick"]["strategy"], "round-robin");
    assert_eq!(combos["combos"]["quick"]["targets"][0]["provider"], "myapi");
}

#[tokio::test]
async fn ui_root_and_ui_routes_serve_html() {
    let h = harness(HashMap::new(), vec![]).await;
    for path in ["/", "/ui"] {
        let resp = h.client.get(format!("{}{}", h.base, path)).send().await.unwrap();
        assert_eq!(resp.status(), 200, "GET {path} status");
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.starts_with("text/html"), "GET {path} content-type was {ct}");
        let body = resp.text().await.unwrap();
        assert!(body.contains("<title>9routerx-rs</title>"), "GET {path} body missing title");
        assert!(body.contains("/v1/chat/completions"), "GET {path} body missing endpoint");
        assert!(body.contains("/api/admin/session"), "GET {path} body missing dashboard login");
        assert!(body.contains("/api/admin/keys"), "GET {path} body missing key management");
    }
    let json_resp = h
        .client
        .get(format!("{}/", h.base))
        .header("Accept", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(json_resp.status(), 200);
    let v: Value = json_resp.json().await.unwrap();
    assert_eq!(v["service"], "9routerx-rs");
    assert!(v["endpoints"].as_array().unwrap().iter().any(|e| e == "/v1/chat/completions"));
}

#[tokio::test]
async fn health_and_models_endpoints() {
    let h = harness(HashMap::new(), vec![]).await;
    let health: Value = h
        .client
        .get(format!("{}/health", h.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");
    assert!(health["freeModels"].as_u64().unwrap() >= 248);
    assert!(health["keylessModels"].as_u64().unwrap() >= 24);

    let models: Value = h
        .client
        .get(format!("{}/v1/models?keyless=1", h.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<String> = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str().map(|s| s.to_string()))
        .collect();
    assert!(ids.iter().any(|id| id == "oc/big-pickle"));
    assert!(ids.iter().any(|id| id == "pollinations/openai-fast"));
    let by_id: Value = h
        .client
        .get(format!("{}/v1/models/oc/big-pickle", h.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(by_id["provider"], "opencode");
    assert_eq!(by_id["root"], "big-pickle");
}

#[tokio::test]
async fn alias_hedged_race_embeddings_and_healthz() {
    let mut combos = HashMap::new();
    combos.insert(
        "hedge-test".to_string(),
        ComboConfig {
            strategy: "hedge".to_string(),
            targets: vec![
                "mock_slow/slow-model".to_string(),
                "mock_ok/ok-model".to_string(),
            ],
            hedge_delay_ms: Some(50),
        },
    );
    let mut aliases = HashMap::new();
    aliases.insert("claude-astra-6.44".to_string(), "mock_ok/ok-model".to_string());
    let h = harness_full(combos, vec![], aliases).await;

    // /healthz
    let resp = h.client.get(format!("{}/healthz", h.base)).send().await.unwrap();
    assert_eq!(resp.status(), 200);

    // MODEL_ALIASES resolution
    let resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .json(&json!({"model": "claude-astra-6.44", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("x-routerx-provider").unwrap(), "mock_ok");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "hello from mock");

    // hedged racing: second target wins quickly even though first is 800ms slow
    let t0 = std::time::Instant::now();
    let resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .json(&json!({"model": "hedge-test", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("x-routerx-provider").unwrap(), "mock_ok");
    assert!(elapsed.as_millis() < 600, "hedged request took {elapsed:?}");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "hello from mock");

    // embeddings passthrough
    let resp = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .json(&json!({"model": "mock_embed/embed-model", "input": "hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["data"][0]["embedding"][0], 0.125);
}

#[test]
fn backup_import_wires_keys_combos_models_and_gateway_key() {
    let path = std::env::temp_dir().join("routerx-rs-backup-test.json");
    let backup = json!({
        "providerConnections": [
            {"provider": "nvidia", "apiKey": "nvapi-fake", "isActive": true},
            {"provider": "kilocode", "apiKey": "kilo-fake", "isActive": true},
            {"provider": "cline", "apiKey": "dead", "isActive": false}
        ],
        "apiKeys": [{"key": "sk-backup-gateway", "isActive": true}],
        "combos": [{
            "name": "claude-astra-6.44",
            "models": ["cl/cline-free/nemotron-3.5-super-vl", "kc/kilo-auto/free", "nvidia/nvidia/nemotron-3.5-lightning-30b-a3b"]
        }],
        "customModels": [
            {"id": "nvidia/nemotron-3.5-lightning-30b-a3b", "providerAlias": "nvidia"},
            {"id": "kilo-auto/free", "providerAlias": "kc"},
            {"id": "cline-free/nemotron-3.5-super-vl", "providerAlias": "cl"}
        ]
    });
    std::fs::write(&path, serde_json::to_string(&backup).unwrap()).unwrap();
    let mut catalog = Catalog::load(&[]);
    let backup_data = routerx_rs::config::load_backup(path.to_str().unwrap(), &catalog).unwrap();
    assert_eq!(backup_data.connection_count, 2);
    assert_eq!(backup_data.combos.len(), 1);
    assert_eq!(backup_data.model_count, 3);
    assert_eq!(backup_data.provider_keys.get("nvidia").map(|s| s.as_str()), Some("nvapi-fake"));
    assert!(!backup_data.provider_keys.contains_key("cline"));
    catalog.import_models(&backup_data.models);
    assert!(catalog.models.iter().any(|m| m.id == "nvidia/nvidia/nemotron-3.5-lightning-30b-a3b"));
    assert!(catalog.models.iter().any(|m| m.id == "kc/kilo-auto/free"));

    let mut config = Config {
        host: "127.0.0.1".to_string(),
        port: 0,
        api_keys: vec![],
        provider_keys: HashMap::new(),
        combos: HashMap::new(),
        connect_timeout_secs: 5,
        request_timeout_secs: 20,
        breaker_threshold: 3,
        breaker_cooldown_secs: 30,
        max_body_bytes: 1024 * 1024,
        rate_limit_rpm: 0,
        tool_max_chars: 0,
        log_requests: false,
        extra_providers: vec![],
        default_combo: None,
        model_aliases: HashMap::new(),
        hedge_delay_ms: 300,
        vision_enable: true,
        vision_models: vec!["mock_vision/vision-model".to_string()],
        vision_timeout_ms: 5000,
        vision_cache: true,
        vision_capable: vec![],
    };
    config.apply_backup(backup_data);
    assert_eq!(config.api_keys, vec!["sk-backup-gateway".to_string()]);
    assert_eq!(config.provider_keys.get("kilocode").map(|s| s.as_str()), Some("kilo-fake"));
    let route = routerx_rs::routing::resolve("claude-astra-6.44", &catalog, &config).unwrap();
    assert_eq!(route.combo.as_deref(), Some("claude-astra-6.44"));
    assert_eq!(route.targets.len(), 3);
    assert_eq!(route.targets[0].provider, "cline");
    assert_eq!(route.targets[0].model, "cline-free/nemotron-3.5-super-vl");
    assert_eq!(route.targets[1].provider, "kilocode");
    assert_eq!(route.targets[2].provider, "nvidia");
    let _ = std::fs::remove_file(&path);
}

const TEST_IMAGE: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

#[tokio::test]
async fn vision_rewrites_images_for_text_models_and_caches() {
    let h = harness(HashMap::new(), vec![]).await;
    let payload = json!({
        "model": "mock_ok/ok-model",
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "What is the text in this screenshot?"},
            {"type": "image_url", "image_url": {"url": TEST_IMAGE}}
        ]}]
    });
    let resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("x-routerx-vision").unwrap(), "rewritten");
    assert_eq!(resp.headers().get("x-routerx-vision-images").unwrap(), "1");
    assert!(resp
        .headers()
        .get("x-routerx-vision-model")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("mock_vision/vision-model"));
    let _: Value = resp.json().await.unwrap();

    let captured = h.captured.lock().unwrap().clone();
    let text_call = captured
        .iter()
        .find(|(b, _)| b["model"] == "ok-model")
        .expect("text upstream call");
    let parts = text_call.0["messages"][0]["content"].as_array().unwrap();
    let joined = parts
        .iter()
        .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("[vision: OCR: HELLO 42"), "rewritten text: {joined}");
    assert!(!parts.iter().any(|p| p["type"] == "image_url"));
    let vision_call = captured
        .iter()
        .find(|(b, _)| b["model"] == "vision-model")
        .expect("vision upstream call");
    let vparts = vision_call.0["messages"][0]["content"].as_array().unwrap();
    assert!(vparts
        .iter()
        .any(|p| p["type"] == "image_url" && p["image_url"]["url"] == TEST_IMAGE));

    let before = captured
        .iter()
        .filter(|(b, _)| b["model"] == "vision-model")
        .count();
    let resp2 = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), 200);
    assert_eq!(resp2.headers().get("x-routerx-vision").unwrap(), "rewritten");
    let after = h
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|(b, _)| b["model"] == "vision-model")
        .count();
    assert_eq!(before, after, "second call should be served from the vision cache");
}

#[tokio::test]
async fn vision_passthrough_for_vision_capable_model() {
    let h = harness(HashMap::new(), vec![]).await;
    let resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .json(&json!({
            "model": "mock_vl/qwen2.5-vl-72b",
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": TEST_IMAGE}},
                {"type": "text", "text": "describe"}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("x-routerx-vision").unwrap(), "passthrough");
    let _: Value = resp.json().await.unwrap();
    let captured = h.captured.lock().unwrap().clone();
    assert_eq!(captured.len(), 1, "no vision call should happen");
    assert!(captured[0].0["messages"][0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["type"] == "image_url"));
}

#[tokio::test]
async fn vision_alias_routes_directly_to_vision_model() {
    let h = harness(HashMap::new(), vec![]).await;
    for alias in ["vision", "blood-vision"] {
        let resp = h
            .client
            .post(format!("{}/v1/chat/completions", h.base))
            .json(&json!({
                "model": alias,
                "messages": [{"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": TEST_IMAGE}},
                    {"type": "text", "text": "click the red button"}
                ]}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "alias {alias}");
        assert_eq!(resp.headers().get("x-routerx-vision").unwrap(), "direct");
        assert_eq!(resp.headers().get("x-routerx-provider").unwrap(), "mock_vision");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], "OCR: HELLO 42; red square at (40,180)");
    }
    let captured = h.captured.lock().unwrap().clone();
    assert_eq!(captured.len(), 2);
    assert!(captured[0].0["messages"][0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["type"] == "image_url" && p["image_url"]["url"] == TEST_IMAGE));
}

#[tokio::test]
async fn vision_fails_open_when_vision_upstream_fails() {
    let h = harness_vision(
        HashMap::new(),
        vec![],
        HashMap::new(),
        vec!["mock_fail/fail-model".to_string()],
    )
    .await;
    let resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .json(&json!({
            "model": "mock_ok/ok-model",
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": TEST_IMAGE}},
                {"type": "text", "text": "describe"}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("x-routerx-vision").unwrap(), "failed-open");
    let _: Value = resp.json().await.unwrap();
    let captured = h.captured.lock().unwrap().clone();
    let text_call = captured
        .iter()
        .find(|(b, _)| b["model"] == "ok-model")
        .expect("text call forwarded unchanged");
    assert!(text_call.0["messages"][0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["type"] == "image_url"));
}

#[tokio::test]
async fn anthropic_messages_image_blocks_are_rewritten() {
    let h = harness(HashMap::new(), vec![]).await;
    let resp = h
        .client
        .post(format!("{}/v1/messages", h.base))
        .json(&json!({
            "model": "mock_ok/ok-model",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}},
                {"type": "text", "text": "what does this show?"}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("x-routerx-vision").unwrap(), "rewritten");
    let _: Value = resp.json().await.unwrap();
    let captured = h.captured.lock().unwrap().clone();
    let text_call = captured
        .iter()
        .find(|(b, _)| b["model"] == "ok-model")
        .expect("anthropic text upstream call");
    let parts = text_call.0["messages"][0]["content"].as_array().unwrap();
    assert!(parts
        .iter()
        .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
        .any(|t| t.contains("[vision: OCR: HELLO 42")));
    assert!(!parts.iter().any(|p| p["type"] == "image_url"));
}
