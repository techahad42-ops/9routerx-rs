use crate::{admin, auth, oauth_ext};
use crate::http_util::{json_response, openai_error};
use crate::openai;
use crate::anthropic;
use crate::state::AppState;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use serde_json::{json, Value};

const UI_HTML: &str = include_str!("ui.html");

pub fn router(state: AppState) -> Router {
    let limit = state.cfg().max_body_bytes;
    Router::new()
        .route("/", get(root))
        .route("/ui", get(ui_page))
        .route("/callback", get(ui_page))
        .route("/api/admin/session", get(admin::session))
        .route("/api/admin/login", post(admin::login))
        .route("/api/admin/logout", post(admin::logout))
        .route("/api/admin/overview", get(admin::overview))
        .route("/api/admin/keys", get(admin::list_keys).post(admin::create_key))
        .route("/api/admin/keys/{id}", patch(admin::update_key).delete(admin::delete_key))
        .route("/api/admin/chat-key", get(admin::chat_key))
        .route("/api/admin/models", get(admin::admin_models))
        .route("/api/admin/combos", get(admin::admin_combos))
        .route("/api/admin/combos/{name}", put(admin::put_combo).delete(admin::delete_combo))
        .route("/api/admin/connections", get(admin::list_connections).post(admin::upsert_connection))
        .route("/api/admin/connections/{id}", patch(admin::patch_connection).delete(admin::delete_connection))
        .route("/api/admin/connections/{id}/test", post(admin::test_connection))
        .route("/api/admin/providers", get(admin::available_providers))
        .route("/api/admin/providers/fetch-models", post(admin::fetch_models))
        .route("/api/admin/import-backup", post(admin::import_backup))
        .route("/api/admin/test-model", post(admin::test_model))
        .route("/api/admin/breaker", get(admin::admin_breaker))
        .route("/api/admin/breaker/reset", post(admin::admin_breaker_reset))
        .route("/api/admin/stats", get(admin::admin_stats))
        .route("/api/admin/oauth/providers", get(oauth_ext::catalog))
        .route("/api/admin/oauth/start", post(oauth_ext::start))
        .route("/api/admin/oauth/poll", post(oauth_ext::poll))
        .route("/api/admin/oauth/complete", post(oauth_ext::complete))
        .route("/api/admin/oauth/callback/{provider}", get(oauth_ext::callback))
        .route("/api/admin/oauth/refresh", post(oauth_ext::refresh))
        .route("/api/admin/oauth/fetch-models", post(oauth_ext::fetch_models))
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

async fn ui_page() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        UI_HTML,
    )
        .into_response()
}

async fn root(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let catalog = st.cat();
    let wants_json = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|a| a.contains("application/json") && !a.contains("text/html"))
        .unwrap_or(false);
    if !wants_json {
        return ui_page().await;
    }
    json_response(
        StatusCode::OK,
        json!({
            "service": "9routerx-rs",
            "version": env!("CARGO_PKG_VERSION"),
            "providers": catalog.providers.len(),
            "freeModels": catalog.free_count(),
            "keylessModels": catalog.keyless_model_count(),
            "models": catalog.models.len(),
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
    let catalog = st.cat();
    let config = st.cfg();
    let provider_models: usize = catalog.provider_models.values().map(|v| v.len()).sum();
    json_response(
        StatusCode::OK,
        json!({
            "status": "ok",
            "service": "9routerx-rs",
            "version": env!("CARGO_PKG_VERSION"),
            "uptimeSecs": st.started.elapsed().as_secs(),
            "providers": catalog.providers.len(),
            "freeModels": catalog.free_count(),
            "keylessModels": catalog.keyless_model_count(),
            "models": catalog.models.len(),
            "providerModelEntries": provider_models,
            "combos": config.combos.len(),
            "authRequired": !config.api_keys.is_empty(),
            "vision": {
                "enabled": config.vision_enable,
                "models": config.vision_models,
                "aliases": crate::vision::VISION_ALIASES,
                "timeoutMs": config.vision_timeout_ms,
                "cache": config.vision_cache,
            },
        }),
    )
}

async fn providers(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = auth::check(&st, &headers) {
        return resp;
    }
    let catalog = st.cat();
    let config = st.cfg();
    let mut value = catalog.providers_json();
    let combo_models: Vec<String> = config.combos.keys().cloned().collect();
    if let Some(data) = value.get_mut("data").and_then(|d| d.as_array_mut()) {
        for item in data.iter_mut() {
            if let Some(pid) = item.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()) {
                let has_key = config.provider_keys.contains_key(&pid)
                    || catalog
                        .providers
                        .get(&pid)
                        .and_then(|p| p.alias.as_ref())
                        .map(|a| config.provider_keys.contains_key(a))
                        .unwrap_or(false)
                    || catalog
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
            "threshold": st.cfg().breaker_threshold,
            "cooldownSecs": st.cfg().breaker_cooldown_secs,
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

