use crate::auth;
use crate::http_util::{json_response, openai_error};
use crate::openai;
use crate::anthropic;
use crate::state::AppState;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

pub fn router(state: AppState) -> Router {
    let limit = state.config.max_body_bytes;
    Router::new()
        .route("/", get(root))
        .route("/health", get(health))
        .route("/healthz", get(health))
        .route("/api/health", get(health))
        .route("/api/status", get(health))
        .route("/api/providers", get(providers))
        .route("/api/combos", get(openai::combos))
        .route("/api/breaker", get(breaker_status))
        .route("/api/breaker/reset", post(breaker_reset))
        .route("/api/stats", get(stats))
        .route("/v1/models", get(openai::models))
        .route("/v1/models/{*id}", get(openai::model_by_id))
        .route("/models", get(openai::models))
        .route("/v1/chat/completions", post(openai::chat_completions))
        .route("/v1/embeddings", post(openai::embeddings))
        .route("/embeddings", post(openai::embeddings))
        .route("/chat/completions", post(openai::chat_completions))
        .route("/v1/messages", post(anthropic::messages))
        .route("/messages", post(anthropic::messages))
        .route("/v1/messages/count_tokens", post(anthropic::count_tokens))
        .layer(DefaultBodyLimit::max(limit))
        .with_state(state)
}

async fn root(State(st): State<AppState>) -> Response {
    json_response(
        StatusCode::OK,
        json!({
            "service": "9routerx-rs",
            "version": env!("CARGO_PKG_VERSION"),
            "providers": st.catalog.providers.len(),
            "freeModels": st.catalog.free_count(),
            "keylessModels": st.catalog.keyless_model_count(),
            "models": st.catalog.models.len(),
            "endpoints": [
                "/v1/chat/completions",
                "/v1/models",
                "/v1/messages",
                "/v1/messages/count_tokens",
                "/health"
            ]
        }),
    )
}

async fn health(State(st): State<AppState>) -> Response {
    let provider_models: usize = st.catalog.provider_models.values().map(|v| v.len()).sum();
    json_response(
        StatusCode::OK,
        json!({
            "status": "ok",
            "service": "9routerx-rs",
            "version": env!("CARGO_PKG_VERSION"),
            "uptimeSecs": st.started.elapsed().as_secs(),
            "providers": st.catalog.providers.len(),
            "freeModels": st.catalog.free_count(),
            "keylessModels": st.catalog.keyless_model_count(),
            "models": st.catalog.models.len(),
            "providerModelEntries": provider_models,
            "combos": st.config.combos.len(),
            "authRequired": !st.config.api_keys.is_empty(),
        }),
    )
}

async fn providers(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = auth::check(&st, &headers) {
        return resp;
    }
    let mut value = st.catalog.providers_json();
    let combo_models: Vec<String> = st.config.combos.keys().cloned().collect();
    if let Some(data) = value.get_mut("data").and_then(|d| d.as_array_mut()) {
        for item in data.iter_mut() {
            if let Some(pid) = item.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()) {
                let has_key = st.config.provider_keys.contains_key(&pid)
                    || st
                        .catalog
                        .providers
                        .get(&pid)
                        .and_then(|p| p.alias.as_ref())
                        .map(|a| st.config.provider_keys.contains_key(a))
                        .unwrap_or(false)
                    || st
                        .catalog
                        .providers
                        .get(&pid)
                        .and_then(|p| p.default_api_key.as_ref())
                        .is_some();
                item["hasKey"] = json!(has_key);
            }
        }
    }
    value["combos"] = json!(combo_models);
    json_response(StatusCode::OK, value)
}

async fn breaker_status(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = auth::check(&st, &headers) {
        return resp;
    }
    json_response(
        StatusCode::OK,
        json!({
            "threshold": st.config.breaker_threshold,
            "cooldownSecs": st.config.breaker_cooldown_secs,
            "providers": st.breaker.snapshot(),
        }),
    )
}

async fn breaker_reset(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if let Err(resp) = auth::check(&st, &headers) {
        return resp;
    }
    let provider = body
        .as_ref()
        .and_then(|b| b.0.get("provider"))
        .and_then(|v| v.as_str());
    st.breaker.reset(provider);
    json_response(StatusCode::OK, json!({"ok": true}))
}

async fn stats(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = auth::check(&st, &headers) {
        return resp;
    }
    json_response(StatusCode::OK, st.stats.snapshot())
}

pub async fn fallback() -> Response {
    openai_error(
        StatusCode::NOT_FOUND,
        "route not found",
        "invalid_request_error",
        "not_found",
    )
}

