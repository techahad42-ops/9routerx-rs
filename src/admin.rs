use crate::http_util::{json_response, openai_error};
use crate::state::AppState;
use crate::store::{now_iso, random_hex, Connection, GatewayKey};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::Json;
use serde_json::{json, Value};
use std::collections::HashMap;

pub const SESSION_COOKIE: &str = "rx_session";
const SESSION_TTL_SECS: u64 = 24 * 3600;

pub fn admin_password() -> String {
    std::env::var("ROUTERX_ADMIN_PASSWORD")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "103258".to_string())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn mask_key(key: &str) -> String {
    let n = key.chars().count();
    if n <= 8 {
        return "••••".to_string();
    }
    let head: String = key.chars().take(6).collect();
    let tail: String = key.chars().skip(n - 4).collect();
    format!("{head}…{tail}")
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some((k, v)) = part.split_once('=') {
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

pub fn session_valid(st: &AppState, token: &str) -> bool {
    let mut sessions = st.sessions.lock().unwrap();
    let now = now_secs();
    sessions.retain(|_, exp| *exp > now);
    sessions.get(token).map(|exp| *exp > now).unwrap_or(false)
}

pub fn require_admin(st: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let token = cookie_value(headers, SESSION_COOKIE).unwrap_or_default();
    if token.is_empty() || !session_valid(st, &token) {
        return Err(openai_error(
            StatusCode::UNAUTHORIZED,
            "Admin login required",
            "authentication_error",
            "admin_unauthorized",
        ));
    }
    Ok(())
}

macro_rules! guard {
    ($st:expr, $headers:expr) => {
        if let Err(resp) = require_admin(&$st, &$headers) {
            return resp;
        }
    };
}

fn bad_request(msg: &str) -> Response {
    openai_error(StatusCode::BAD_REQUEST, msg, "invalid_request_error", "bad_request")
}

fn internal(msg: &str) -> Response {
    openai_error(StatusCode::INTERNAL_SERVER_ERROR, msg, "server_error", "internal_error")
}

fn persist_and_rebuild(st: &AppState) -> Result<(), Response> {
    let saved = {
        let s = st.store.lock().unwrap();
        s.save()
    };
    st.rebuild();
    if let Err(e) = saved {
        return Err(internal(&format!("failed to persist state: {e}")));
    }
    Ok(())
}

/* ------------------------- login / session ------------------------- */

pub async fn session(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let token = cookie_value(&headers, SESSION_COOKIE).unwrap_or_default();
    let authed = !token.is_empty() && session_valid(&st, &token);
    json_response(StatusCode::OK, json!({"authenticated": authed}))
}

pub async fn login(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let supplied = body.get("password").and_then(|v| v.as_str()).unwrap_or("");
    let expected = admin_password();
    let ok = crate::auth::constant_time_eq_pub(supplied.as_bytes(), expected.as_bytes());
    if !ok {
        return openai_error(
            StatusCode::UNAUTHORIZED,
            "Invalid password",
            "authentication_error",
            "invalid_password",
        );
    }
    let token = random_hex(24);
    {
        let mut sessions = st.sessions.lock().unwrap();
        sessions.insert(token.clone(), now_secs() + SESSION_TTL_SECS);
    }
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("https"))
        .unwrap_or(false);
    let cookie = format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECS}{}",
        if secure { "; Secure" } else { "" }
    );
    let mut resp = json_response(StatusCode::OK, json!({"ok": true}));
    if let Ok(v) = cookie.parse() {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

pub async fn logout(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie_value(&headers, SESSION_COOKIE) {
        st.sessions.lock().unwrap().remove(&token);
    }
    let mut resp = json_response(StatusCode::OK, json!({"ok": true}));
    if let Ok(v) = format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0").parse() {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

/* ------------------------- overview ------------------------- */

pub async fn overview(State(st): State<AppState>, headers: HeaderMap) -> Response {
    guard!(st, headers);
    let catalog = st.cat();
    let config = st.cfg();
    let s = st.store.lock().unwrap();
    let state_path = s.state_path();
    let data_dir = s.data_dir.display().to_string();
    let writable = data_dir.is_empty() || std::fs::metadata(&s.data_dir).map(|m| !m.permissions().readonly()).unwrap_or(false);
    let tmp = std::env::temp_dir();
    let ephemeral_dir = data_dir.is_empty() || s.data_dir.starts_with(&tmp) || tmp.starts_with(&s.data_dir);
    json_response(
        StatusCode::OK,
        json!({
            "service": "9routerx-rs",
            "version": env!("CARGO_PKG_VERSION"),
            "uptimeSecs": st.started.elapsed().as_secs(),
            "providers": catalog.providers.len(),
            "models": catalog.models.len(),
            "freeModels": catalog.free_count(),
            "keylessModels": catalog.keyless_model_count(),
            "combos": config.combos.len(),
            "authRequired": !config.api_keys.is_empty(),
            "dataDir": data_dir,
            "dataDirWritable": writable,
            "stateFileExists": state_path.exists(),
            "persistent": !ephemeral_dir && writable && !data_dir.is_empty(),
            "ephemeral": ephemeral_dir,
            "modelScope": s.model_scope,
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

/* ------------------------- gateway keys ------------------------- */

pub async fn list_keys(State(st): State<AppState>, headers: HeaderMap) -> Response {
    guard!(st, headers);
    let config = st.cfg();
    let managed = st.store.lock().unwrap().data.keys.clone();
    let env_only: Vec<String> = config
        .api_keys
        .iter()
        .filter(|k| !managed.iter().any(|m| &m.key == *k))
        .cloned()
        .collect();
    let mut out: Vec<Value> = Vec::new();
    for (i, k) in env_only.iter().enumerate() {
        out.push(json!({
            "id": format!("env-{i}"),
            "name": format!("env key {}", i + 1),
            "key": k,
            "masked": mask_key(k),
            "createdAt": null,
            "rateLimitRpm": null,
            "disabled": false,
            "source": "env",
            "configurable": false,
        }));
    }
    for k in managed {
        out.push(json!({
            "id": k.id,
            "name": k.name,
            "key": k.key,
            "masked": mask_key(&k.key),
            "createdAt": k.created_at,
            "rateLimitRpm": k.rate_limit_rpm,
            "disabled": k.disabled,
            "source": "managed",
            "configurable": true,
        }));
    }
    json_response(StatusCode::OK, json!({"keys": out}))
}

pub async fn create_key(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    guard!(st, headers);
    let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if name.is_empty() {
        return bad_request("key name is required");
    }
    let rpm = body.get("rateLimitRpm").and_then(|v| v.as_u64()).map(|v| v as u32);
    let key = format!("sk-rx-{}", random_hex(18));
    let rec = GatewayKey {
        id: format!("key-{}", random_hex(5)),
        name,
        key,
        created_at: now_iso(),
        rate_limit_rpm: rpm,
        disabled: false,
    };
    {
        let mut s = st.store.lock().unwrap();
        s.data.keys.push(rec.clone());
    }
    if let Err(resp) = persist_and_rebuild(&st) {
        return resp;
    }
    json_response(
        StatusCode::OK,
        json!({"id": rec.id, "name": rec.name, "key": rec.key, "masked": mask_key(&rec.key), "createdAt": rec.created_at, "rateLimitRpm": rec.rate_limit_rpm, "disabled": false, "source": "managed", "configurable": true}),
    )
}

pub async fn update_key(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    guard!(st, headers);
    {
        let mut s = st.store.lock().unwrap();
        let Some(k) = s.data.keys.iter_mut().find(|k| k.id == id) else {
            return openai_error(StatusCode::NOT_FOUND, "key not found", "invalid_request_error", "not_found");
        };
        if let Some(name) = body.get("name").and_then(|v| v.as_str()) {
            k.name = name.trim().to_string();
        }
        if let Some(rpm) = body.get("rateLimitRpm") {
            k.rate_limit_rpm = rpm.as_u64().map(|v| v as u32);
        }
        if let Some(dis) = body.get("disabled").and_then(|v| v.as_bool()) {
            k.disabled = dis;
        }
    }
    if let Err(resp) = persist_and_rebuild(&st) {
        return resp;
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

pub async fn delete_key(State(st): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    guard!(st, headers);
    {
        let mut s = st.store.lock().unwrap();
        let before = s.data.keys.len();
        s.data.keys.retain(|k| k.id != id);
        if s.data.keys.len() == before {
            return openai_error(StatusCode::NOT_FOUND, "key not found", "invalid_request_error", "not_found");
        }
    }
    if let Err(resp) = persist_and_rebuild(&st) {
        return resp;
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

pub async fn chat_key(State(st): State<AppState>, headers: HeaderMap) -> Response {
    guard!(st, headers);
    let config = st.cfg();
    let key = config.api_keys.first().cloned().unwrap_or_default();
    json_response(StatusCode::OK, json!({"key": key, "available": !key.is_empty()}))
}

/* ------------------------- models / combos ------------------------- */

pub async fn admin_models(State(st): State<AppState>, headers: HeaderMap) -> Response {
    guard!(st, headers);
    let catalog = st.cat();
    let config = st.cfg();
    let mut value = catalog.models_list_json(None, false, false);
    if let Some(data) = value.get_mut("data").and_then(|d| d.as_array_mut()) {
        for name in config.combos.keys() {
            data.push(json!({
                "id": name,
                "object": "model",
                "owned_by": "combo",
                "provider": "combo",
                "free": true,
                "keyless": false,
                "routable": true,
                "combo": true,
            }));
        }
        if config.vision_enable {
            for name in crate::vision::VISION_ALIASES {
                data.push(json!({
                    "id": name,
                    "object": "model",
                    "owned_by": "vision",
                    "provider": "vision",
                    "free": true,
                    "keyless": false,
                    "routable": true,
                    "vision": true,
                    "targets": config.vision_models,
                }));
            }
        }
    }
    value["combos"] = json!(config.combos.keys().cloned().collect::<Vec<_>>());
    json_response(StatusCode::OK, value)
}

fn resolve_combo(st: &AppState, targets: &[String]) -> Vec<Value> {
    let catalog = st.cat();
    let config = st.cfg();
    targets
        .iter()
        .map(|t| match crate::routing::resolve(t, &catalog, &config) {
            Ok(r) => {
                if let Some(x) = r.targets.first() {
                    json!({"raw": t, "ok": true, "provider": x.provider, "model": x.model})
                } else {
                    json!({"raw": t, "ok": false, "error": "no targets"})
                }
            }
            Err(e) => json!({"raw": t, "ok": false, "error": e.message()}),
        })
        .collect()
}

pub async fn admin_combos(State(st): State<AppState>, headers: HeaderMap) -> Response {
    guard!(st, headers);
    let config = st.cfg();
    let mut out = serde_json::Map::new();
    for (name, c) in config.combos.iter() {
        out.insert(
            name.clone(),
            json!({
                "strategy": c.strategy,
                "hedgeDelayMs": c.hedge_delay_ms,
                "targets": resolve_combo(&st, &c.targets),
            }),
        );
    }
    json_response(StatusCode::OK, json!({"combos": out}))
}

pub async fn put_combo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    guard!(st, headers);
    let name = name.trim().to_string();
    if name.is_empty() {
        return bad_request("combo name is required");
    }
    let strategy = body
        .get("strategy")
        .and_then(|v| v.as_str())
        .unwrap_or("fallback")
        .to_ascii_lowercase();
    let targets: Vec<String> = body
        .get("targets")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let hedge = body.get("hedgeDelayMs").and_then(|v| v.as_u64());
    let combo = crate::config::ComboConfig {
        strategy,
        targets,
        hedge_delay_ms: hedge,
    };
    {
        let mut s = st.store.lock().unwrap();
        s.data.combos.insert(name.clone(), combo);
    }
    if let Err(resp) = persist_and_rebuild(&st) {
        return resp;
    }
    json_response(StatusCode::OK, json!({"ok": true, "name": name}))
}

pub async fn delete_combo(State(st): State<AppState>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    guard!(st, headers);
    {
        let mut s = st.store.lock().unwrap();
        if s.data.combos.remove(&name).is_none() {
            return openai_error(StatusCode::NOT_FOUND, "combo not found", "invalid_request_error", "not_found");
        }
    }
    if let Err(resp) = persist_and_rebuild(&st) {
        return resp;
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

/* ------------------------- connections / providers ------------------------- */

fn connection_json(c: &Connection, catalog: &crate::catalog::Catalog, config: &crate::config::Config) -> Value {
    let cred = c.credential();
    let provider_meta = catalog.providers.get(&c.provider);
    let base_url = c
        .base_url
        .clone()
        .or_else(|| provider_meta.and_then(|p| p.base_url.clone()))
        .unwrap_or_default();
    let display = if !c.name.is_empty() {
        c.name.clone()
    } else {
        provider_meta.map(|p| p.display_name(&c.provider)).unwrap_or_else(|| c.provider.clone())
    };
    let now = now_secs();
    let expired = c
        .expires_at
        .as_deref()
        .and_then(parse_iso_secs)
        .map(|e| e > 0 && e < now)
        .unwrap_or(false);
    let status = if !c.is_active {
        "disabled".to_string()
    } else if expired {
        "expired".to_string()
    } else if c.status.is_empty() {
        "active".to_string()
    } else {
        c.status.clone()
    };
    json!({
        "id": c.id,
        "provider": c.provider,
        "name": display,
        "authType": c.auth_type,
        "baseUrl": base_url,
        "apiKey": cred,
        "maskedKey": if cred.is_empty() { String::new() } else { mask_key(cred) },
        "hasKey": !cred.is_empty(),
        "isActive": c.is_active,
        "status": status,
        "email": c.email,
        "models": c.models,
        "modelCount": c.models.len(),
        "isCustom": c.is_custom,
        "source": if c.id.starts_with("env-") { "env" } else { "store" },
        "expiresAt": c.expires_at,
        "createdAt": c.created_at,
        "updatedAt": c.updated_at,
        "providerSpecificData": c.provider_specific_data,
        "isRoutable": provider_meta.map(|p| p.is_openai_routable()).or_else(|| if c.is_custom { Some(true) } else { None }),
        "inConfig": config.provider_keys.contains_key(&c.provider),
    })
}

pub fn parse_iso_secs(s: &str) -> Option<u64> {
    // Accepts "2027-12-21T12:19:22Z", "2027-12-21T12:19:22.000Z" or a plain epoch seconds string.
    if let Ok(v) = s.trim().parse::<u64>() {
        return Some(v);
    }
    let t = s.trim();
    let date = t.get(0..10)?;
    let time = t.get(11..19).unwrap_or("00:00:00");
    let mut parts = date.split('-').filter_map(|p| p.parse::<i64>().ok());
    let y = parts.next()?;
    let m = parts.next()?;
    let d = parts.next()?;
    let mut tp = time.split(':').filter_map(|p| p.parse::<i64>().ok());
    let hh = tp.next().unwrap_or(0);
    let mm = tp.next().unwrap_or(0);
    let ss = tp.next().unwrap_or(0);
    let days = days_from_civil(y, m, d);
    let secs = days * 86400 + hh * 3600 + mm * 60 + ss;
    Some(secs.max(0) as u64)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub async fn list_connections(State(st): State<AppState>, headers: HeaderMap) -> Response {
    guard!(st, headers);
    let catalog = st.cat();
    let config = st.cfg();
    let stored = st.store.lock().unwrap().data.connections.clone();
    let connections: Vec<Value> = stored.iter().map(|c| connection_json(c, &catalog, &config)).collect();
    json_response(StatusCode::OK, json!({"connections": connections}))
}

pub async fn available_providers(State(st): State<AppState>, headers: HeaderMap) -> Response {
    guard!(st, headers);
    let catalog = st.cat();
    let config = st.cfg();
    let stored = st.store.lock().unwrap().data.connections.clone();
    let mut ids: Vec<&String> = catalog.providers.keys().collect();
    ids.sort();
    let configured: HashMap<String, bool> =
        stored.iter().map(|c| (c.provider.clone(), c.is_active)).collect();
    let list: Vec<Value> = ids
        .into_iter()
        .map(|pid| {
            let p = &catalog.providers[pid];
            json!({
                "id": pid,
                "name": p.display_name(pid),
                "alias": p.alias,
                "category": p.category,
                "authType": p.auth_type,
                "baseUrl": p.base_url,
                "noAuth": p.no_auth,
                "routable": p.is_openai_routable(),
                "configured": configured.contains_key(pid) || config.provider_keys.contains_key(pid),
            })
        })
        .collect();
    json_response(StatusCode::OK, json!({"providers": list}))
}

fn slug_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

pub async fn upsert_connection(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    guard!(st, headers);
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
    if !slug_ok(&provider) {
        return bad_request("provider id must be a non-empty slug (a-z 0-9 - _ .)");
    }
    let is_custom = body.get("isCustom").and_then(|v| v.as_bool()).unwrap_or(false);
    let base_url = body.get("baseUrl").and_then(|v| v.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if is_custom && base_url.is_none() {
        return bad_request("baseUrl is required for a custom provider");
    }
    let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let auth_type = body
        .get("authType")
        .and_then(|v| v.as_str())
        .unwrap_or(if is_custom { "apikey" } else { "apikey" })
        .to_string();
    let api_key = body.get("apiKey").and_then(|v| v.as_str()).map(|s| s.trim().to_string());
    let access_token = body.get("accessToken").and_then(|v| v.as_str()).map(|s| s.trim().to_string());
    let models: Option<Vec<String>> = body.get("models").and_then(|v| v.as_array()).map(|a| {
        a.iter()
            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect()
    });
    let is_active = body.get("isActive").and_then(|v| v.as_bool());
    let mut headers_map = HashMap::new();
    if let Some(h) = body.get("headers").and_then(|v| v.as_object()) {
        for (k, v) in h {
            if let Some(s) = v.as_str() {
                if !s.trim().is_empty() {
                    headers_map.insert(k.clone(), s.trim().to_string());
                }
            }
        }
    }

    let id = {
        let mut s = st.store.lock().unwrap();
        let now = now_iso();
        if let Some(c) = s.data.connections.iter_mut().find(|c| c.provider == provider && c.is_custom == is_custom) {
            if !name.is_empty() {
                c.name = name.clone();
            }
            c.auth_type = auth_type;
            if let Some(b) = base_url {
                c.base_url = Some(b);
            }
            if let Some(k) = api_key {
                c.api_key = k;
            }
            if let Some(t) = access_token {
                c.access_token = t;
            }
            if let Some(m) = models {
                c.models = m;
            }
            if let Some(a) = is_active {
                c.is_active = a;
            }
            if !headers_map.is_empty() {
                c.headers = headers_map;
            }
            c.updated_at = now;
            c.id.clone()
        } else {
            let id = if is_custom {
                format!("custom-{}", provider)
            } else {
                format!("{}-{}", provider, random_hex(4))
            };
            s.data.connections.push(Connection {
                id: id.clone(),
                provider: provider.clone(),
                name: if name.is_empty() { provider.clone() } else { name },
                auth_type,
                base_url,
                api_key: api_key.unwrap_or_default(),
                access_token: access_token.unwrap_or_default(),
                is_active: is_active.unwrap_or(true),
                status: "active".to_string(),
                models: models.unwrap_or_default(),
                is_custom,
                headers: headers_map,
                created_at: now.clone(),
                updated_at: now,
                ..Default::default()
            });
            id
        }
    };
    if let Err(resp) = persist_and_rebuild(&st) {
        return resp;
    }
    json_response(StatusCode::OK, json!({"ok": true, "id": id}))
}

pub async fn patch_connection(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    guard!(st, headers);
    {
        let mut s = st.store.lock().unwrap();
        if !s.data.connections.iter().any(|c| c.id == id) {
            return openai_error(StatusCode::NOT_FOUND, "connection not found", "invalid_request_error", "not_found");
        }
        let now = now_iso();
        if let Some(c) = s.data.connections.iter_mut().find(|c| c.id == id) {
            if let Some(v) = body.get("name").and_then(|v| v.as_str()) {
                c.name = v.trim().to_string();
            }
            if let Some(v) = body.get("isActive").and_then(|v| v.as_bool()) {
                c.is_active = v;
            }
            if let Some(v) = body.get("apiKey").and_then(|v| v.as_str()) {
                c.api_key = v.trim().to_string();
            }
            if let Some(v) = body.get("accessToken").and_then(|v| v.as_str()) {
                c.access_token = v.trim().to_string();
            }
            if let Some(v) = body.get("refreshToken").and_then(|v| v.as_str()) {
                c.refresh_token = v.trim().to_string();
            }
            if let Some(v) = body.get("baseUrl").and_then(|v| v.as_str()) {
                c.base_url = Some(v.trim().to_string());
            }
            if let Some(v) = body.get("expiresAt").and_then(|v| v.as_str()) {
                c.expires_at = Some(v.trim().to_string());
            }
            if let Some(v) = body.get("models").and_then(|v| v.as_array()) {
                c.models = v.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect();
            }
            c.updated_at = now;
        }
    }
    if let Err(resp) = persist_and_rebuild(&st) {
        return resp;
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

pub async fn delete_connection(State(st): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    guard!(st, headers);
    {
        let mut s = st.store.lock().unwrap();
        let before = s.data.connections.len();
        s.data.connections.retain(|c| c.id != id);
        if s.data.connections.len() == before {
            return openai_error(StatusCode::NOT_FOUND, "connection not found", "invalid_request_error", "not_found");
        }
    }
    if let Err(resp) = persist_and_rebuild(&st) {
        return resp;
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

async fn fetch_upstream_models(client: &reqwest::Client, base_url: &str, api_key: &str) -> Result<Vec<String>, String> {
    let mut base = base_url.trim().trim_end_matches('/').to_string();
    for suffix in ["/chat/completions", "/completions"] {
        if base.ends_with(suffix) {
            base = base[..base.len() - suffix.len()].to_string();
        }
    }
    let url = format!("{base}/models");
    let mut req = client.get(&url).timeout(std::time::Duration::from_secs(15));
    if !api_key.is_empty() {
        req = req.header("Authorization", format!("Bearer {api_key}"));
    }
    let resp = req.send().await.map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("upstream HTTP {}: {}", status.as_u16(), text.chars().take(200).collect::<String>()));
    }
    let v: Value = serde_json::from_str(&text).map_err(|_| "upstream returned non-JSON".to_string())?;
    let arr = v
        .get("data")
        .and_then(|d| d.as_array())
        .or_else(|| v.get("models").and_then(|d| d.as_array()))
        .or_else(|| v.as_array());
    let out: Vec<String> = arr
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    m.get("id")
                        .and_then(|x| x.as_str())
                        .or_else(|| m.get("name").and_then(|x| x.as_str()))
                        .or_else(|| m.as_str())
                        .map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(out)
}

pub async fn fetch_models(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    guard!(st, headers);
    let base_url = body.get("baseUrl").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if base_url.is_empty() {
        return bad_request("baseUrl is required");
    }
    let api_key = body.get("apiKey").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    match fetch_upstream_models(&st.client, &base_url, &api_key).await {
        Ok(models) => json_response(StatusCode::OK, json!({"ok": true, "models": models, "count": models.len()})),
        Err(e) => json_response(StatusCode::OK, json!({"ok": false, "error": e, "models": []})),
    }
}

pub async fn test_connection(State(st): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    guard!(st, headers);
    let catalog = st.cat();
    let config = st.cfg();
    let (base_url, api_key, first_model) = {
        let s = st.store.lock().unwrap();
        let Some(c) = s.data.connections.iter().find(|c| c.id == id) else {
            return openai_error(StatusCode::NOT_FOUND, "connection not found", "invalid_request_error", "not_found");
        };
        let meta = catalog.providers.get(&c.provider);
        let url = c
            .base_url
            .clone()
            .or_else(|| meta.and_then(|p| p.base_url.clone()))
            .unwrap_or_default();
        let key = if !c.credential().is_empty() {
            c.credential().to_string()
        } else {
            config.provider_keys.get(&c.provider).cloned().unwrap_or_default()
        };
        let model = c.models.first().cloned().or_else(|| {
            catalog.provider_models.get(&c.provider).and_then(|v| v.first().cloned())
        });
        (url, key, model)
    };
    if base_url.is_empty() {
        return json_response(StatusCode::OK, json!({"ok": false, "error": "no base URL configured"}));
    }
    let t0 = std::time::Instant::now();
    let models_res = fetch_upstream_models(&st.client, &base_url, &api_key).await;
    let latency_ms = t0.elapsed().as_millis() as u64;
    match models_res {
        Ok(models) => json_response(
            StatusCode::OK,
            json!({"ok": true, "status": 200, "latencyMs": latency_ms, "modelsCount": models.len(), "sampleModels": models.iter().take(8).collect::<Vec<_>>(), "model": first_model}),
        ),
        Err(e) => json_response(StatusCode::OK, json!({"ok": false, "error": e, "latencyMs": latency_ms})),
    }
}

pub async fn import_backup(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    guard!(st, headers);
    let root = body.get("backup").cloned().unwrap_or(body);
    if !root.is_object() {
        return bad_request("expected a 9routerx backup JSON object");
    }
    let catalog = st.cat();
    let result = {
        let mut s = st.store.lock().unwrap();
        let r = s.import_backup(&root, &catalog);
        let _ = s.save();
        r
    };
    st.rebuild();
    json_response(StatusCode::OK, json!({"ok": true, "imported": result}))
}

/* ------------------------- model / combo target testing ------------------------- */

pub async fn test_model(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    guard!(st, headers);
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if model.is_empty() {
        return bad_request("model is required");
    }
    let timeout_ms = body.get("timeoutMs").and_then(|v| v.as_u64()).unwrap_or(15000).clamp(1000, 120000);
    let prompt = body
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("Reply with the single word OK")
        .to_string();
    let catalog = st.cat();
    let config = st.cfg();
    let route = match crate::routing::resolve(&model, &catalog, &config) {
        Ok(r) => r,
        Err(e) => {
            return json_response(StatusCode::OK, json!({"ok": false, "model": model, "error": e.message(), "latencyMs": 0}));
        }
    };
    let target = match route.targets.first() {
        Some(t) => t.clone(),
        None => return json_response(StatusCode::OK, json!({"ok": false, "model": model, "error": "no targets"})),
    };
    let payload = json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": 16,
        "stream": false,
    });
    let t0 = std::time::Instant::now();
    let fut = async {
        match crate::upstream::send(&st, &target, &payload, false).await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                (status, text)
            }
            Err(e) => (e.status.unwrap_or(0), e.message),
        }
    };
    let outcome = tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), fut).await;
    let latency_ms = t0.elapsed().as_millis() as u64;
    match outcome {
        Err(_) => json_response(
            StatusCode::OK,
            json!({
                "ok": false, "model": model, "provider": target.provider, "upstreamModel": target.model,
                "latencyMs": latency_ms, "error": format!("timeout after {timeout_ms} ms")
            }),
        ),
        Ok((status, text)) => {
            if (200..300).contains(&status) {
                let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                let msg = v
                    .get("choices")
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("message"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let sample = msg
                    .get("content")
                    .and_then(|x| x.as_str())
                    .or_else(|| msg.get("reasoning").and_then(|x| x.as_str()))
                    .map(|s| s.chars().take(120).collect::<String>())
                    .unwrap_or_default();
                json_response(
                    StatusCode::OK,
                    json!({
                        "ok": true, "status": status, "model": model,
                        "provider": target.provider, "upstreamModel": target.model,
                        "latencyMs": latency_ms, "sample": sample
                    }),
                )
            } else {
                let err = if status == 0 {
                    text.chars().take(240).collect::<String>()
                } else {
                    crate::upstream::extract_error(status, text.as_bytes())
                };
                json_response(
                    StatusCode::OK,
                    json!({
                        "ok": false, "status": status, "model": model,
                        "provider": target.provider, "upstreamModel": target.model,
                        "latencyMs": latency_ms, "error": err
                    }),
                )
            }
        }
    }
}

/* ------------------------- breaker / stats (session-protected) ------------------------- */

pub async fn admin_breaker(State(st): State<AppState>, headers: HeaderMap) -> Response {
    guard!(st, headers);
    let config = st.cfg();
    json_response(
        StatusCode::OK,
        json!({
            "threshold": config.breaker_threshold,
            "cooldownSecs": config.breaker_cooldown_secs,
            "providers": st.breaker.snapshot(),
        }),
    )
}

pub async fn admin_breaker_reset(State(st): State<AppState>, headers: HeaderMap, body: Option<Json<Value>>) -> Response {
    guard!(st, headers);
    let provider = body
        .as_ref()
        .and_then(|b| b.0.get("provider"))
        .and_then(|v| v.as_str());
    st.breaker.reset(provider);
    json_response(StatusCode::OK, json!({"ok": true}))
}

pub async fn admin_stats(State(st): State<AppState>, headers: HeaderMap) -> Response {
    guard!(st, headers);
    json_response(StatusCode::OK, st.stats.snapshot())
}
