use crate::auth;
use crate::http_util::{json_response, openai_error};
use crate::routing::{self, Route, Target};
use crate::state::AppState;
use crate::upstream::{self, extract_error, record_usage_from_json};
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::Json;
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Debug, Deserialize, Default)]
pub struct ModelsQuery {
    pub provider: Option<String>,
    pub free: Option<String>,
    pub keyless: Option<String>,
    pub routable: Option<String>,
}

pub async fn models(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<ModelsQuery>) -> Response {
    if let Err(resp) = auth::check(&st, &headers) {
        return resp;
    }
    let free_only = matches!(q.free.as_deref(), Some("1") | Some("true"));
    let keyless_only = matches!(q.keyless.as_deref(), Some("1") | Some("true"));
    let catalog = st.cat();
    let config = st.cfg();
    let mut value = catalog.models_list_json(q.provider.as_deref(), free_only, keyless_only);
    if matches!(q.routable.as_deref(), Some("1") | Some("true")) {
        if let Some(data) = value.get_mut("data").and_then(|d| d.as_array_mut()) {
            data.retain(|m| m.get("routable").and_then(|v| v.as_bool()).unwrap_or(false));
        }
    }
    if let Some(data) = value.get_mut("data").and_then(|d| d.as_array_mut()) {
        let mut names: Vec<&String> = config.combos.keys().collect();
        names.sort();
        for name in names {
            if let Some(pid) = q.provider.as_deref() {
                if pid != "combo" && pid != "combos" && name != pid {
                    continue;
                }
            }
            data.push(json!({
                "id": name,
                "object": "model",
                "owned_by": "combo",
                "provider": "combo",
                "free": false,
                "keyless": false,
                "routable": true,
                "combo": true,
            }));
        }
        let mut aliases: Vec<&String> = config.model_aliases.keys().collect();
        aliases.sort();
        for alias in aliases {
            data.push(json!({
                "id": alias,
                "object": "model",
                "owned_by": "alias",
                "provider": "alias",
                "routable": true,
                "alias": true,
            }));
        }
        for name in crate::vision::VISION_ALIASES {
            if let Some(pid) = q.provider.as_deref() {
                if pid != "vision" && pid != *name {
                    continue;
                }
            }
            if config.vision_enable {
                data.push(json!({
                    "id": name,
                    "object": "model",
                    "owned_by": "vision",
                    "provider": "vision",
                    "routable": true,
                    "vision": true,
                    "targets": config.vision_models,
                }));
            }
        }
    }
    json_response(StatusCode::OK, value)
}

pub async fn model_by_id(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Err(resp) = auth::check(&st, &headers) {
        return resp;
    }
    let catalog = st.cat();
    let config = st.cfg();
    if let Some(m) = catalog.models.iter().find(|m| m.id == id) {
        return json_response(StatusCode::OK, catalog.model_json(m));
    }
    if config.combos.contains_key(&id) {
        return json_response(
            StatusCode::OK,
            json!({"id": id, "object": "model", "owned_by": "combo", "provider": "combo", "combo": true}),
        );
    }
    if let Some(target) = config.model_aliases.get(&id) {
        return json_response(
            StatusCode::OK,
            json!({"id": id, "object": "model", "owned_by": "alias", "provider": "alias", "target": target}),
        );
    }
    if crate::vision::is_vision_alias(&id) && config.vision_enable {
        return json_response(
            StatusCode::OK,
            json!({"id": id, "object": "model", "owned_by": "vision", "provider": "vision",
                   "vision": true, "targets": config.vision_models}),
        );
    }
    openai_error(
        StatusCode::NOT_FOUND,
        &format!("model '{id}' not found"),
        "invalid_request_error",
        "model_not_found",
    )
}

fn passthrough_headers(
    builder: axum::http::response::Builder,
    target: &Target,
    attempt: usize,
    total: usize,
    route: &Route,
) -> axum::http::response::Builder {
    let mut b = builder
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

fn stream_response(
    resp: reqwest::Response,
    st: &AppState,
    target: &Target,
    attempt: usize,
    total: usize,
    route: &Route,
) -> Response {
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/event-stream")
        .to_string();
    st.stats.record_success(&target.provider, 0, 0);
    let stream = resp.bytes_stream();
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no");
    let builder = passthrough_headers(builder, target, attempt, total, route);
    builder.body(Body::from_stream(stream)).unwrap_or_else(|_| {
        openai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to build streaming response",
            "server_error",
            "stream_error",
        )
    })
}

async fn non_stream_response(
    resp: reqwest::Response,
    st: &AppState,
    target: &Target,
    attempt: usize,
    total: usize,
    route: &Route,
) -> Response {
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            let msg = format!("failed to read upstream body: {e}");
            st.breaker.record_failure(&target.provider, None, &msg);
            st.stats.record_failure(&target.provider);
            return openai_error(StatusCode::BAD_GATEWAY, &msg, "upstream_error", "upstream_body_error");
        }
    };
    if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
        record_usage_from_json(st, &target.provider, &v);
    }
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type);
    let builder = passthrough_headers(builder, target, attempt, total, route);
    builder.body(Body::from(bytes)).unwrap_or_else(|_| {
        openai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to build response",
            "server_error",
            "response_error",
        )
    })
}

pub async fn chat_completions(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    st.stats.record_request();
    if let Err(resp) = auth::check(&st, &headers) {
        st.stats.record_error();
        return resp;
    }
    if !body.is_object() {
        st.stats.record_error();
        return openai_error(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
            "invalid_request_error",
            "invalid_body",
        );
    }
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let prep = crate::vision::prepare_chat(&st, &model, &mut body).await;
    let mut resp = chat_completions_core(st, body).await;
    crate::vision::apply_headers(&mut resp, &prep);
    resp
}

async fn chat_completions_core(st: AppState, body: Value) -> Response {
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let catalog = st.cat();
    let config = st.cfg();
    if config.log_requests {
        eprintln!("[req] POST /v1/chat/completions model={} stream={}", model, stream);
    }
    let route = match routing::resolve(&model, &catalog, &config) {
        Ok(r) => r,
        Err(e) => {
            st.stats.record_error();
            let status = match e {
                routing::ResolveError::NotRoutable { .. } => StatusCode::BAD_GATEWAY,
                _ => StatusCode::NOT_FOUND,
            };
            return openai_error(status, &e.message(), "invalid_request_error", "model_not_found");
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
        let race = upstream::race_targets(&st, &targets, &body, stream, delay).await;
        if let Some((resp, idx)) = race.winner {
            let target = &targets[idx];
            st.breaker.record_success(&target.provider);
            if stream {
                return stream_response(resp, &st, target, idx + 1, total, &route);
            }
            return non_stream_response(resp, &st, target, idx + 1, total, &route).await;
        }
        st.stats.record_error();
        let status = race
            .last_status
            .and_then(|s| StatusCode::from_u16(s).ok())
            .unwrap_or(StatusCode::BAD_GATEWAY);
        return openai_error(status, &race.last_message, "upstream_error", "all_targets_failed");
    }

    let mut last_status = StatusCode::BAD_GATEWAY;
    let mut last_msg = String::from("no upstream targets available");
    let mut last_upstream: Option<(StatusCode, Bytes, String)> = None;

    for (i, target) in targets.iter().enumerate() {
        if i > 0 {
            st.stats.record_failover();
        }
        match upstream::send(&st, target, &body, stream).await {
            Ok(resp) => {
                let status = reqwest_status_to_axum(resp.status());
                if resp.status().is_success() {
                    st.breaker.record_success(&target.provider);
                    if stream {
                        return stream_response(resp, &st, target, i + 1, total, &route);
                    }
                    let content_type = resp
                        .headers()
                        .get(header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("application/json")
                        .to_string();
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
                    if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                        record_usage_from_json(&st, &target.provider, &v);
                    }
                    let builder = Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, content_type);
                    let builder = passthrough_headers(builder, target, i + 1, total, &route);
                    return builder.body(Body::from(bytes)).unwrap_or_else(|_| {
                        openai_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "failed to build response",
                            "server_error",
                            "response_error",
                        )
                    });
                } else {
                    let content_type = resp
                        .headers()
                        .get(header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("application/json")
                        .to_string();
                    let bytes = resp.bytes().await.unwrap_or_default();
                    let msg = extract_error(status.as_u16(), &bytes);
                    st.breaker.record_failure(&target.provider, Some(status.as_u16()), &msg);
                    st.stats.record_failure(&target.provider);
                    if !is_combo {
                        st.stats.record_error();
                        return Response::builder()
                            .status(status)
                            .header(header::CONTENT_TYPE, content_type)
                            .header("x-routerx-provider", target.provider.as_str())
                            .header("x-routerx-model", target.model.as_str())
                            .body(Body::from(bytes))
                            .unwrap_or_else(|_| {
                                openai_error(status, &msg, "upstream_error", "upstream_error")
                            });
                    }
                    last_status = status;
                    last_msg = msg;
                    last_upstream = Some((status, bytes, content_type));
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
                    return openai_error(status, &e.message, "upstream_error", "upstream_error");
                }
                last_status = status;
                last_msg = e.message;
            }
        }
    }

    st.stats.record_error();
    if let Some((status, bytes, content_type)) = last_upstream {
        return Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(bytes))
            .unwrap_or_else(|_| openai_error(status, &last_msg, "upstream_error", "all_targets_failed"));
    }
    openai_error(last_status, &last_msg, "upstream_error", "all_targets_failed")
}

fn embeddings_url(provider_id: &str, catalog: &crate::catalog::Catalog) -> Option<String> {
    let p = catalog.providers.get(provider_id)?;
    let base = p.base_url.as_deref()?.trim_end_matches('/');
    if base.ends_with("/embeddings") {
        Some(base.to_string())
    } else if let Some(prefix) = base.strip_suffix("/chat/completions") {
        Some(format!("{prefix}/embeddings"))
    } else if base.ends_with("/v1") {
        Some(format!("{base}/embeddings"))
    } else {
        Some(format!("{base}/embeddings"))
    }
}

pub async fn embeddings(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    st.stats.record_request();
    if let Err(resp) = auth::check(&st, &headers) {
        st.stats.record_error();
        return resp;
    }
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let catalog = st.cat();
    let config = st.cfg();
    let route = match routing::resolve(&model, &catalog, &config) {
        Ok(r) => r,
        Err(e) => {
            st.stats.record_error();
            return openai_error(
                StatusCode::NOT_FOUND,
                &e.message(),
                "invalid_request_error",
                "model_not_found",
            );
        }
    };
    let targets = routing::order_targets(&route, &st.breaker, &st.combo_rr);
    let mut last_status = StatusCode::BAD_GATEWAY;
    let mut last_msg = String::from("no upstream targets available");
    for target in targets.iter() {
        let Some(url) = embeddings_url(&target.provider, &catalog) else {
            last_msg = format!("provider '{}' has no base URL", target.provider);
            continue;
        };
        match upstream::send_with_url(&st, target, Some(&url), &body, false).await {
            Ok(resp) => {
                let status = reqwest_status_to_axum(resp.status());
                let bytes = resp.bytes().await.unwrap_or_default();
                if status.is_success() {
                    st.breaker.record_success(&target.provider);
                    if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                        let prompt = v
                            .get("usage")
                            .and_then(|u| u.get("prompt_tokens"))
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0);
                        st.stats.record_success(&target.provider, prompt, 0);
                    }
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .header("x-routerx-provider", target.provider.as_str())
                        .body(Body::from(bytes))
                        .unwrap_or_else(|_| {
                            openai_error(StatusCode::INTERNAL_SERVER_ERROR, "failed to build response", "server_error", "response_error")
                        });
                }
                let msg = extract_error(status.as_u16(), &bytes);
                st.breaker.record_failure(&target.provider, Some(status.as_u16()), &msg);
                st.stats.record_failure(&target.provider);
                if route.combo.is_none() {
                    st.stats.record_error();
                    return Response::builder()
                        .status(status)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(bytes))
                        .unwrap_or_else(|_| openai_error(status, &msg, "upstream_error", "upstream_error"));
                }
                last_status = status;
                last_msg = msg;
            }
            Err(e) => {
                let status = e.status.and_then(|s| StatusCode::from_u16(s).ok()).unwrap_or(StatusCode::BAD_GATEWAY);
                st.breaker.record_failure(&target.provider, e.status, &e.message);
                st.stats.record_failure(&target.provider);
                last_status = status;
                last_msg = e.message;
            }
        }
    }
    st.stats.record_error();
    openai_error(last_status, &last_msg, "upstream_error", "all_targets_failed")
}

pub fn reqwest_status_to_axum(status: reqwest::StatusCode) -> StatusCode {
    StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY)
}

pub async fn combos(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = auth::check(&st, &headers) {
        return resp;
    }
    let catalog = st.cat();
    let config = st.cfg();
    let mut out: HashMap<String, Value> = HashMap::new();
    for (name, c) in &config.combos {
        let mut targets = Vec::new();
        for t in &c.targets {
            match routing::resolve(t, &catalog, &config) {
                Ok(r) => {
                    for x in r.targets {
                        targets.push(json!({"provider": x.provider, "model": x.model}));
                    }
                }
                Err(e) => targets.push(json!({"raw": t, "error": e.message()})),
            }
        }
        out.insert(
            name.clone(),
            json!({"strategy": c.strategy, "targets": targets}),
        );
    }
    json_response(StatusCode::OK, json!({"combos": out}))
}
