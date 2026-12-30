//! Extended provider connect flows ported from the Go 9routerx reference:
//! device-code logins (kilocode, codebuddy-intl/cn, nous, minimax-code(-global),
//! opencode-zen/go, freebuff), PKCE authorization-code logins (cline,
//! clinepass, openrouter), token refresh, and free-only model discovery.
//!
//! Every successful connect persists the connection through the store
//! (`ROUTERX_DATA_DIR/state.json`), marks it active, and pulls the provider's
//! free model list when one is configured.

use crate::admin::{parse_iso_secs, require_admin};
use crate::http_util::{json_response, openai_error};
use crate::state::AppState;
use crate::store::{now_iso, Connection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::Json;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const OPENCODE_SERVER: &str = "https://opencode.ai/console";
const OPENCODE_DEVICE_CODE_URL: &str = "https://opencode.ai/console/auth/device/code";
const OPENCODE_TOKEN_URL: &str = "https://opencode.ai/console/auth/device/token";
const OPENCODE_CLIENT_ID: &str = "opencode-cli";
const OPENCODE_UA: &str = "opencode/1.18.31";
const OPENCODE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const CLINE_AUTHORIZE_URL: &str = "https://api.cline.bot/api/v1/auth/authorize";
const CLINE_TOKEN_URL: &str = "https://api.cline.bot/api/v1/auth/token";
const CLINE_REFRESH_URL: &str = "https://api.cline.bot/api/v1/auth/refresh";
const CLINE_MODELS_URL: &str = "https://api.cline.bot/api/v1/ai/cline/models";
const CLINEPASS_MODELS_URL: &str = "https://api.cline.bot/api/v1/ai/cline/recommended-models";
const OPENROUTER_AUTH_URL: &str = "https://openrouter.ai/auth";
const OPENROUTER_KEYS_URL: &str = "https://openrouter.ai/api/v1/auth/keys";
const OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";
const NOUS_DEVICE_URL: &str = "https://portal.nousresearch.com/api/oauth/device/code";
const NOUS_TOKEN_URL: &str = "https://portal.nousresearch.com/api/oauth/token";
const NOUS_AGENT_KEY_URL: &str = "https://portal.nousresearch.com/api/oauth/agent-key";
const NOUS_MODELS_URL: &str = "https://inference-api.nousresearch.com/v1/models";
const KILO_DEVICE_URL: &str = "https://api.kilo.ai/api/device-auth/codes";
const KILO_PROFILE_URL: &str = "https://api.kilo.ai/api/profile";
const KILO_MODELS_URL: &str = "https://api.kilo.ai/api/gateway/models";
const MINIMAX_CLIENT_ID: &str = "mcode-public";
const MINIMAX_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const FREEBUFF_BASE: &str = "https://freebuff.com";
const GLM_INIT_URL: &str = "https://zcode.z.ai/api/v1/oauth/cli/init";
const GLM_POLL_URL: &str = "https://zcode.z.ai/api/v1/oauth/cli/poll";
const GLM_BUSINESS_LOGIN_URL: &str = "https://api.z.ai/api/auth/z/login";
const GLM_BIZ_BASE: &str = "https://api.z.ai";
const GLM_PLAN_KEY_NAME: &str = "zcode-api-key";

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    if getrandom::getrandom(&mut buf).is_err() {
        let t = now_secs();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = ((t >> (i % 8)) & 0xff) as u8;
        }
    }
    buf
}

fn random_b64url(n: usize) -> String {
    b64url(&random_bytes(n))
}

fn random_hex(n: usize) -> String {
    random_bytes(n).iter().map(|b| format!("{b:02x}")).collect()
}

fn pkce_verifier() -> String {
    random_b64url(32)
}

fn sha256_b64url(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    b64url(&h.finalize())
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn form_encode(pairs: &[(String, String)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v))).collect::<Vec<_>>().join("&")
}

fn sv(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(x) = v.get(*k) {
            if let Some(s) = x.as_str() {
                if !s.trim().is_empty() {
                    return s.trim().to_string();
                }
            }
        }
    }
    String::new()
}

fn num(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(|x| x.as_u64()).filter(|n| *n > 0)
}

fn hdrs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

async fn post_raw(
    client: &reqwest::Client,
    url: &str,
    body: String,
    content_type: &str,
    headers: &[(String, String)],
) -> Result<(u16, Value), String> {
    let mut last_err = String::new();
    for attempt in 0..2 {
        let mut req = client
            .post(url)
            .timeout(Duration::from_secs(20))
            .header("Content-Type", content_type)
            .header("Accept", "application/json")
            .body(body.clone());
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                let v = serde_json::from_str(&text).unwrap_or_else(|_| json!({"_raw": text.chars().take(300).collect::<String>()}));
                return Ok((status, v));
            }
            Err(e) => {
                last_err = format!("request failed: {e}");
                if attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                }
            }
        }
    }
    Err(last_err)
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    body: &Value,
    headers: &[(String, String)],
) -> Result<(u16, Value), String> {
    post_raw(client, url, body.to_string(), "application/json", headers).await
}

async fn post_form(
    client: &reqwest::Client,
    url: &str,
    form: &[(String, String)],
    headers: &[(String, String)],
) -> Result<(u16, Value), String> {
    post_raw(client, url, form_encode(form), "application/x-www-form-urlencoded", headers).await
}

async fn get_json(client: &reqwest::Client, url: &str, headers: &[(String, String)]) -> Result<(u16, Value), String> {
    let mut req = client.get(url).timeout(Duration::from_secs(15)).header("Accept", "application/json");
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.send().await.map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let v = serde_json::from_str(&text).unwrap_or_else(|_| json!({"_raw": text.chars().take(300).collect::<String>()}));
    Ok((status, v))
}

fn cline_headers() -> Vec<(String, String)> {
    vec![
        ("HTTP-Referer".into(), "https://cline.bot".into()),
        ("X-Title".into(), "Cline".into()),
        ("User-Agent".into(), "9Router/1.0.0".into()),
        ("X-PLATFORM".into(), if cfg!(windows) { "win32".into() } else { std::env::consts::OS.into() }),
        ("X-PLATFORM-VERSION".into(), "v1.0".into()),
        ("X-CLIENT-TYPE".into(), "9router".into()),
        ("X-CLIENT-VERSION".into(), "1.0.0".into()),
        ("X-CORE-VERSION".into(), "1.0.0".into()),
        ("X-IS-MULTIROOT".into(), "false".into()),
    ]
}

fn codebuddy_headers(provider: &str) -> Vec<(String, String)> {
    let (ua, domain) = if provider == "codebuddy-cn" {
        ("CLI/2.63.2 CodeBuddy/2.63.2", "copilot.tencent.com")
    } else {
        ("CLI/2.175.0 CodeBuddy/2.175.0", "www.codebuddy.ai")
    };
    vec![
        ("User-Agent".into(), ua.into()),
        ("X-Requested-With".into(), "XMLHttpRequest".into()),
        ("X-Domain".into(), domain.into()),
        ("X-No-Authorization".into(), "true".into()),
        ("X-No-User-Id".into(), "true".into()),
        ("X-Product".into(), "SaaS".into()),
    ]
}

fn codebuddy_base(provider: &str) -> String {
    if provider == "codebuddy-cn" {
        return "https://copilot.tencent.com".to_string();
    }
    std::env::var("ROUTERX_CODEBUDDY_INTL_BASE")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://www.codebuddy.ai".to_string())
}

fn minimax_account_base(provider: &str) -> &'static str {
    if provider == "minimax-code-global" { "https://account.minimax.io" } else { "https://account.minimax.cn" }
}

/// Static flow catalogue for the dashboard. Each row names the flow, its
/// endpoints, the chat base and the model feed + free filter.
pub fn flows() -> Vec<Value> {
    vec![
        json!({
            "id": "kilocode", "label": "Kilo Code", "flow": "device", "refreshable": false,
            "startUrl": KILO_DEVICE_URL, "pollUrl": "https://api.kilo.ai/api/device-auth/codes/{device_code}",
            "apiBase": "https://api.kilo.ai/api/openrouter/chat/completions",
            "modelsUrl": KILO_MODELS_URL, "modelsFilter": "openrouter-free",
            "note": "Device code: POST create code, open verificationUrl, poll until status=approved (token, userEmail)."
        }),
        json!({
            "id": "kilo-gateway", "label": "Kilo Gateway", "flow": "keyless", "refreshable": false,
            "apiBase": "https://api.kilo.ai/api/gateway/chat/completions",
            "modelsUrl": KILO_MODELS_URL, "modelsFilter": "openrouter-free",
            "note": "Keyless free tier (optional API key). No login required."
        }),
        json!({
            "id": "openrouter", "label": "OpenRouter", "flow": "pkce", "refreshable": false,
            "authorizeUrl": OPENROUTER_AUTH_URL, "tokenUrl": OPENROUTER_KEYS_URL,
            "apiBase": "https://openrouter.ai/api/v1/chat/completions",
            "modelsUrl": OPENROUTER_MODELS_URL, "modelsFilter": "openrouter-free",
            "note": "PKCE without client_id: redirect to /auth?callback_url=&code_challenge=&code_challenge_method=S256, exchange code for a user API key. API key paste also works."
        }),
        json!({
            "id": "opencode", "label": "OpenCode Free", "flow": "keyless", "refreshable": false,
            "apiBase": "https://opencode.ai/inference/openai/v1/chat/completions",
            "modelsUrl": "https://opencode.ai/zen/v1/models", "modelsFilter": "opencode-free",
            "note": "No login. Free *-free models, heavily rate-limited."
        }),
        json!({
            "id": "opencode-zen", "label": "OpenCode Zen", "flow": "device", "refreshable": true,
            "startUrl": OPENCODE_DEVICE_CODE_URL, "tokenUrl": OPENCODE_TOKEN_URL,
            "apiBase": "https://opencode.ai/zen/v1/chat/completions",
            "modelsUrl": "https://opencode.ai/zen/v1/models", "modelsFilter": "opencode-free",
            "note": "Console device grant (client_id opencode-cli); access+refresh tokens, JSON refresh."
        }),
        json!({
            "id": "opencode-go", "label": "OpenCode Go", "flow": "device", "refreshable": true,
            "startUrl": OPENCODE_DEVICE_CODE_URL, "tokenUrl": OPENCODE_TOKEN_URL,
            "apiBase": "https://opencode.ai/zen/go/v1/chat/completions",
            "modelsUrl": "https://opencode.ai/zen/v1/models", "modelsFilter": "opencode-free",
            "note": "Same Console device grant as opencode-zen."
        }),
        json!({
            "id": "cline", "label": "Cline", "flow": "auth_code", "refreshable": true,
            "authorizeUrl": CLINE_AUTHORIZE_URL, "tokenUrl": CLINE_TOKEN_URL, "refreshUrl": CLINE_REFRESH_URL,
            "apiBase": "https://api.cline.bot/api/v1/chat/completions",
            "modelsUrl": CLINE_MODELS_URL, "modelsFilter": "all",
            "note": "authorize?client_type=extension&callback_url=&redirect_uri= ; code is either a base64url token bundle or an auth code exchanged with code_verifier."
        }),
        json!({
            "id": "clinepass", "label": "ClinePass", "flow": "auth_code", "refreshable": true,
            "authorizeUrl": CLINE_AUTHORIZE_URL, "tokenUrl": CLINE_TOKEN_URL, "refreshUrl": CLINE_REFRESH_URL,
            "apiBase": "https://api.cline.bot/api/v1/chat/completions",
            "modelsUrl": CLINEPASS_MODELS_URL, "modelsFilter": "all",
            "note": "Same OAuth endpoints as Cline."
        }),
        json!({
            "id": "codebuddy-intl", "label": "CodeBuddy", "flow": "device", "refreshable": true,
            "startUrl": "https://www.codebuddy.ai/v2/plugin/auth/state?platform=ide",
            "pollUrl": "https://www.codebuddy.ai/v2/plugin/auth/token?state={device_code}",
            "refreshUrl": "https://www.codebuddy.ai/v2/plugin/auth/token/refresh",
            "apiBase": "https://www.codebuddy.ai/v2/chat/completions",
            "modelsUrl": null, "modelsFilter": "static",
            "note": "Plugin state -> authUrl; poll until code=0 with data.accessToken/refreshToken (11217 = pending)."
        }),
        json!({
            "id": "codebuddy-cn", "label": "CodeBuddy CN", "flow": "device", "refreshable": true,
            "startUrl": "https://copilot.tencent.com/v2/plugin/auth/state?platform=CLI",
            "pollUrl": "https://copilot.tencent.com/v2/plugin/auth/token?state={device_code}",
            "refreshUrl": "https://copilot.tencent.com/v2/plugin/auth/token/refresh",
            "apiBase": "https://copilot.tencent.com/v2/chat/completions",
            "modelsUrl": null, "modelsFilter": "static",
            "note": "Same plugin auth as codebuddy-intl on the Tencent host."
        }),
        json!({
            "id": "nous", "label": "Nous Research", "flow": "device", "refreshable": true,
            "startUrl": NOUS_DEVICE_URL, "tokenUrl": NOUS_TOKEN_URL,
            "apiBase": "https://inference-api.nousresearch.com/v1/chat/completions",
            "modelsUrl": NOUS_MODELS_URL, "modelsFilter": "nous-free",
            "note": "Device grant client_id hermes-cli, scope inference:invoke inference:mint_agent_key; mints a 2h agent key via /api/oauth/agent-key."
        }),
        json!({
            "id": "minimax-code", "label": "MiniMax Code", "flow": "device", "refreshable": true,
            "startUrl": "https://account.minimax.cn/oauth2/device/code", "tokenUrl": "https://account.minimax.cn/oauth2/token",
            "apiBase": "https://agent.minimax.cn/mavis/api/v1/llm/v1/messages",
            "modelsUrl": "https://agent.minimax.cn/mavis/api/v1/models?region=cn&buildEnv=prod", "modelsFilter": "minimax-code",
            "note": "PKCE S256 device grant client_id mcode-public, scope agent.default, audience agent-backend. Chat lane is Anthropic Messages."
        }),
        json!({
            "id": "minimax-code-global", "label": "MiniMax Code (Global)", "flow": "device", "refreshable": true,
            "startUrl": "https://account.minimax.io/oauth2/device/code", "tokenUrl": "https://account.minimax.io/oauth2/token",
            "apiBase": "https://agent.minimax.io/mavis/api/v1/llm/v1/messages",
            "modelsUrl": "https://agent.minimax.io/mavis/api/v1/models?region=en&buildEnv=prod", "modelsFilter": "minimax-code",
            "note": "Global site of MiniMax Code; separate sign-in from account.minimax.cn."
        }),
        json!({
            "id": "minimax", "label": "MiniMax (API key)", "flow": "apikey", "refreshable": false,
            "apiBase": "https://api.minimax.io/v1/chat/completions",
            "note": "API key from platform.minimaxi.com; no OAuth."
        }),
        json!({
            "id": "freebuff", "label": "Freebuff", "flow": "device", "refreshable": false,
            "startUrl": "https://freebuff.com/api/auth/cli/code",
            "pollUrl": "https://freebuff.com/api/auth/cli/status?fingerprintId={device_code}&fingerprintHash={fingerprintHash}&expiresAt={expiresAt}",
            "apiBase": "https://www.codebuff.com/api/v1/chat/completions",
            "note": "Locally generated auth_code + fingerprint; user opens freebuff.com/login?auth_code=...; poll cli/status for authToken."
        }),
        json!({
            "id": "glm", "label": "Z.ai GLM Coding (global)", "flow": "device", "refreshable": false,
            "startUrl": GLM_INIT_URL, "pollUrl": "https://zcode.z.ai/api/v1/oauth/cli/poll/{device_code}",
            "apiBase": "https://api.z.ai/api/coding/paas/v4/chat/completions",
            "note": "ZCode CLI polling OAuth: POST init (Bearer random hex poll token) -> authorize_url -> GET poll/{flow_id} until ready -> Z.ai business JWT -> coding-plan API key. No refresh token; re-login when expired."
        }),
    ]
}

fn flow_row(provider: &str) -> Option<Value> {
    flows().into_iter().find(|f| f.get("id").and_then(|v| v.as_str()) == Some(provider))
}

pub async fn catalog(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_admin(&st, &headers) {
        return resp;
    }
    let conns = st.store.lock().unwrap().data.connections.clone();
    let now = now_secs();
    let list: Vec<Value> = flows()
        .into_iter()
        .map(|mut spec| {
            let id = spec["id"].as_str().unwrap_or("").to_string();
            let conn = conns.iter().find(|c| c.provider == id && !c.is_custom);
            let (status, email, expires_at, models) = match conn {
                Some(c) => {
                    let expired = c.expires_at.as_deref().and_then(parse_iso_secs).map(|e| e > 0 && e < now).unwrap_or(false);
                    let status = if !c.is_active {
                        "disabled"
                    } else if expired {
                        "expired"
                    } else if c.credential().is_empty() {
                        "missing_token"
                    } else {
                        "active"
                    };
                    (status.to_string(), c.email.clone(), c.expires_at.clone(), c.models.clone())
                }
                None => ("disconnected".to_string(), None, None, Vec::new()),
            };
            spec["connected"] = json!(conn.is_some() && status != "disabled" && status != "missing_token");
            spec["status"] = json!(status);
            spec["email"] = json!(email);
            spec["expiresAt"] = json!(expires_at);
            spec["modelCount"] = json!(models.len());
            spec
        })
        .collect();
    json_response(StatusCode::OK, json!({"providers": list}))
}

fn ok_fail(msg: impl Into<String>) -> Response {
    json_response(StatusCode::OK, json!({"ok": false, "error": msg.into()}))
}

fn ok_fail_status(status: &str, msg: impl Into<String>) -> Response {
    json_response(StatusCode::OK, json!({"ok": false, "status": status, "error": msg.into()}))
}

/* ------------------------------ connection persistence ------------------------------ */

struct ConnInput {
    provider: String,
    api_key: Option<String>,
    access: String,
    refresh: String,
    email: Option<String>,
    expires_in: Option<u64>,
    psd: Value,
    name: Option<String>,
    models: Option<Vec<String>>,
}

fn save_connection(st: &AppState, input: ConnInput) -> Result<String, String> {
    let id = {
        let mut s = st.store.lock().unwrap();
        let now = now_secs();
        let exp = input.expires_in.filter(|v| *v > 0).map(|v| (now + v).to_string());
        let key_value = input.api_key.clone().unwrap_or_else(|| input.access.clone());
        let display = input
            .name
            .clone()
            .or_else(|| input.email.clone())
            .unwrap_or_else(|| input.provider.clone());
        let conn_id = if let Some(c) = s.data.connections.iter_mut().find(|c| c.provider == input.provider && !c.is_custom) {
            c.auth_type = "oauth".to_string();
            c.api_key = key_value;
            c.access_token = input.access.clone();
            if !input.refresh.is_empty() {
                c.refresh_token = input.refresh.clone();
            }
            c.expires_at = exp;
            c.is_active = true;
            c.status = "active".to_string();
            if input.email.is_some() {
                c.email = input.email.clone();
            }
            if !input.psd.is_null() {
                c.provider_specific_data = input.psd.clone();
            }
            if let Some(models) = input.models.clone() {
                if !models.is_empty() {
                    c.models = models;
                }
            }
            c.updated_at = now_iso();
            c.id.clone()
        } else {
            let id = format!("{}-{}", input.provider, random_hex(6));
            s.data.connections.push(Connection {
                id: id.clone(),
                provider: input.provider.clone(),
                name: display,
                auth_type: "oauth".to_string(),
                api_key: key_value,
                access_token: input.access.clone(),
                refresh_token: input.refresh.clone(),
                expires_at: exp,
                is_active: true,
                status: "active".to_string(),
                email: input.email.clone(),
                models: input.models.clone().unwrap_or_default(),
                provider_specific_data: input.psd.clone(),
                created_at: now_iso(),
                updated_at: now_iso(),
                ..Default::default()
            });
            id
        };
        s.save()?;
        conn_id
    };
    st.rebuild();
    Ok(id)
}

/// Best-effort free-model discovery after a successful login; returns the
/// model ids so they can be stored with the connection.
async fn free_models_after_connect(st: &AppState, provider: &str, credential: &str) -> Vec<String> {
    let Some(spec) = flow_row(provider) else { return Vec::new() };
    let Some(url) = spec.get("modelsUrl").and_then(|v| v.as_str()) else { return Vec::new() };
    let filter = spec.get("modelsFilter").and_then(|v| v.as_str()).unwrap_or("all");
    match fetch_provider_models(&st.client, provider, url, filter, credential, true).await {
        Ok(models) => models
            .iter()
            .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/* ------------------------------ start flow ------------------------------ */

pub async fn start(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(resp) = require_admin(&st, &headers) {
        return resp;
    }
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
    let redirect = body
        .get("redirectUri")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_default();
    match provider.as_str() {
        "kilocode" => kilocode_start(&st).await,
        "codebuddy-intl" | "codebuddy-cn" => codebuddy_start(&st, &provider).await,
        "nous" => nous_start(&st).await,
        "minimax-code" | "minimax-code-global" => minimax_start(&st, &provider).await,
        "opencode-zen" | "opencode-go" => opencode_start(&st, &provider).await,
        "freebuff" => freebuff_start(&st).await,
        "cline" | "clinepass" => cline_start(&st, &provider, &redirect, &body, &headers).await,
        "openrouter" => openrouter_start(&st, &redirect, &headers).await,
        "glm" | "zai" | "glm-global" | "zcode" => glm_start(&st).await,
        "opencode" | "kilo-gateway" => json_response(
            StatusCode::OK,
            json!({"ok": true, "provider": provider, "flow": "keyless", "connected": true,
                   "instructions": "This provider needs no login; fetch its free models to enable it."}),
        ),
        "minimax" => json_response(
            StatusCode::OK,
            json!({"ok": true, "provider": "minimax", "flow": "apikey", "connected": false,
                   "instructions": "MiniMax uses an API key: paste it with the Set API key button (stored as a provider connection)."}),
        ),
        _ => ok_fail(format!("unsupported oauth provider '{provider}'")),
    }
}

async fn kilocode_start(st: &AppState) -> Response {
    match post_json(&st.client, KILO_DEVICE_URL, &json!({}), &[]).await {
        Ok((200, data)) => {
            let code = sv(&data, &["code"]);
            let url = sv(&data, &["verificationUrl", "verification_url"]);
            if code.is_empty() {
                return ok_fail("kilocode device auth response missing code");
            }
            json_response(
                StatusCode::OK,
                json!({"ok": true, "provider": "kilocode", "flow": "device", "deviceCode": code, "userCode": code,
                       "verificationUri": url, "verificationUriComplete": url, "interval": 3, "expiresIn": 300,
                       "instructions": "Open the verification link and approve the device."}),
            )
        }
        Ok((status, _)) => ok_fail(format!("kilocode device auth failed: HTTP {status}")),
        Err(e) => ok_fail(e),
    }
}

async fn codebuddy_start(st: &AppState, provider: &str) -> Response {
    let platform = if provider == "codebuddy-cn" { "CLI" } else { "ide" };
    let url = format!("{}/v2/plugin/auth/state?platform={platform}", codebuddy_base(provider));
    match post_json(&st.client, &url, &json!({}), &codebuddy_headers(provider)).await {
        Ok((200, data)) => {
            let inner = data.get("data").cloned().unwrap_or(Value::Null);
            let state = sv(&inner, &["state"]);
            let auth_url = sv(&inner, &["authUrl", "auth_url"]);
            if state.is_empty() || auth_url.is_empty() {
                return ok_fail(format!("{provider} state error: {}", sv(&data, &["msg"])));
            }
            json_response(
                StatusCode::OK,
                json!({"ok": true, "provider": provider, "flow": "device", "deviceCode": state, "userCode": "",
                       "verificationUri": auth_url, "verificationUriComplete": auth_url, "interval": 5, "expiresIn": 600,
                       "instructions": "Open the link and sign in with your CodeBuddy account."}),
            )
        }
        Ok((status, _)) => ok_fail(format!("{provider} state request failed: HTTP {status}")),
        Err(e) => ok_fail(e),
    }
}

async fn nous_start(st: &AppState) -> Response {
    let form = vec![
        ("client_id".to_string(), "hermes-cli".to_string()),
        ("scope".to_string(), "inference:invoke inference:mint_agent_key".to_string()),
    ];
    match post_form(&st.client, NOUS_DEVICE_URL, &form, &[]).await {
        Ok((200, data)) => {
            let device_code = sv(&data, &["device_code"]);
            let user_code = sv(&data, &["user_code"]);
            let mut uri = sv(&data, &["verification_uri_complete"]);
            if uri.is_empty() {
                uri = sv(&data, &["verification_uri", "verification_url"]);
            }
            if device_code.is_empty() || user_code.is_empty() || uri.is_empty() {
                return ok_fail("nous device code response unusable");
            }
            json_response(
                StatusCode::OK,
                json!({"ok": true, "provider": "nous", "flow": "device", "deviceCode": device_code, "userCode": user_code,
                       "verificationUri": uri, "verificationUriComplete": uri,
                       "interval": num(&data, "interval").unwrap_or(5), "expiresIn": num(&data, "expires_in").unwrap_or(900),
                       "instructions": "Open the link and confirm the code shown."}),
            )
        }
        Ok((status, data)) => ok_fail(format!("nous device code failed: HTTP {status} {}", sv(&data, &["error_description", "error", "message"]))),
        Err(e) => ok_fail(e),
    }
}

async fn minimax_start(st: &AppState, provider: &str) -> Response {
    let verifier = pkce_verifier();
    let challenge = sha256_b64url(&verifier);
    let form = vec![
        ("client_id".to_string(), MINIMAX_CLIENT_ID.to_string()),
        ("scope".to_string(), "agent.default".to_string()),
        ("audience".to_string(), "agent-backend".to_string()),
        ("code_challenge".to_string(), challenge),
        ("code_challenge_method".to_string(), "S256".to_string()),
    ];
    let url = format!("{}/oauth2/device/code", minimax_account_base(provider));
    match post_form(&st.client, &url, &form, &[]).await {
        Ok((200, data)) => {
            let user_code = sv(&data, &["user_code"]);
            let mut device_code = sv(&data, &["device_code"]);
            let mut uri = sv(&data, &["verification_uri_complete"]);
            if uri.is_empty() {
                uri = sv(&data, &["verification_uri", "verification_url"]);
            }
            if user_code.is_empty() || uri.is_empty() {
                return ok_fail("MiniMax device code response unusable");
            }
            let poll_by_user = device_code.is_empty();
            if poll_by_user {
                device_code = user_code.clone();
            }
            let key = format!("minimax:{provider}:{device_code}");
            st.oauth_pending
                .lock()
                .unwrap()
                .insert(key, json!({"provider": provider, "codeVerifier": verifier, "pollByUser": poll_by_user}));
            json_response(
                StatusCode::OK,
                json!({"ok": true, "provider": provider, "flow": "device", "deviceCode": device_code, "userCode": user_code,
                       "verificationUri": uri, "verificationUriComplete": uri,
                       "interval": num(&data, "interval").unwrap_or(5),
                       "expiresIn": num(&data, "expires_in").or_else(|| num(&data, "expired_in")).unwrap_or(600),
                       "instructions": "Open the link and sign in with your MiniMax account."}),
            )
        }
        Ok((status, data)) => ok_fail(format!("MiniMax device code failed: HTTP {status} {}", sv(&data, &["error_description", "error", "message"]))),
        Err(e) => ok_fail(e),
    }
}

async fn opencode_start(st: &AppState, provider: &str) -> Response {
    let headers = hdrs(&[("User-Agent", OPENCODE_UA)]);
    match post_json(&st.client, OPENCODE_DEVICE_CODE_URL, &json!({"client_id": OPENCODE_CLIENT_ID, "supports_org_scope": true}), &headers).await {
        Ok((200, data)) => {
            let device_code = sv(&data, &["device_code"]);
            if device_code.is_empty() {
                return ok_fail("OpenCode device authorization returned no device_code");
            }
            let mut uri = sv(&data, &["verification_uri"]);
            if uri.starts_with('/') {
                uri = format!("https://opencode.ai{uri}");
            }
            let mut complete = sv(&data, &["verification_uri_complete"]);
            if complete.starts_with('/') {
                complete = format!("https://opencode.ai{complete}");
            }
            if complete.is_empty() {
                complete = uri.clone();
            }
            json_response(
                StatusCode::OK,
                json!({"ok": true, "provider": provider, "flow": "device", "deviceCode": device_code,
                       "userCode": sv(&data, &["user_code"]), "verificationUri": uri, "verificationUriComplete": complete,
                       "interval": num(&data, "interval").unwrap_or(5), "expiresIn": num(&data, "expires_in").unwrap_or(600),
                       "instructions": "Open the link and approve the OpenCode login."}),
            )
        }
        Ok((status, _)) => ok_fail(format!("OpenCode device authorization failed: HTTP {status}")),
        Err(e) => ok_fail(e),
    }
}

async fn freebuff_start(st: &AppState) -> Response {
    let auth_code = random_b64url(16);
    let mut hasher = Sha256::new();
    hasher.update(auth_code.as_bytes());
    let fingerprint_hash: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let mut fingerprint_id = random_hex(8);
    let mut login_url = format!("{FREEBUFF_BASE}/login?auth_code={auth_code}");
    let mut expires_at_ms: i64 = ((now_secs() + 3600) * 1000) as i64;
    let headers = hdrs(&[("User-Agent", "codebuff-cli/0.0.138")]);
    if let Ok((200, data)) = post_json(
        &st.client,
        &format!("{FREEBUFF_BASE}/api/auth/cli/code"),
        &json!({"fingerprintId": fingerprint_id, "fingerprintHash": fingerprint_hash}),
        &headers,
    )
    .await
    {
        let fid = sv(&data, &["fingerprintId"]);
        if !fid.is_empty() {
            fingerprint_id = fid;
        }
        let lu = sv(&data, &["loginUrl"]);
        if !lu.is_empty() {
            login_url = lu;
        }
        if let Some(v) = data.get("expiresAt").and_then(|v| v.as_i64()) {
            if v > 0 {
                expires_at_ms = v;
            }
        }
    }
    st.oauth_pending.lock().unwrap().insert(
        format!("freebuff:{fingerprint_id}"),
        json!({"fingerprintHash": fingerprint_hash, "expiresAt": expires_at_ms}),
    );
    json_response(
        StatusCode::OK,
        json!({"ok": true, "provider": "freebuff", "flow": "device", "deviceCode": fingerprint_id, "userCode": "",
               "verificationUri": login_url, "verificationUriComplete": login_url, "interval": 3, "expiresIn": 3600,
               "session": {"fingerprintId": fingerprint_id, "fingerprintHash": fingerprint_hash, "expiresAt": expires_at_ms},
               "instructions": "Open the link, sign in, then keep this dialog open while it polls."}),
    )
}

async fn cline_start(st: &AppState, provider: &str, redirect: &str, body: &Value, headers: &HeaderMap) -> Response {
    let verifier = random_b64url(48);
    let challenge = sha256_b64url(&verifier);
    let state_val = body
        .get("state")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| random_b64url(24));
    let redirect_uri = if redirect.is_empty() {
        public_base(body, headers) + "/api/admin/oauth/callback/" + provider
    } else {
        redirect.to_string()
    };
    let auth_url = format!(
        "{CLINE_AUTHORIZE_URL}?client_type=extension&callback_url={}&redirect_uri={}",
        urlencode(&redirect_uri),
        urlencode(&redirect_uri)
    );
    st.oauth_pending.lock().unwrap().insert(
        format!("ext:cline:{state_val}"),
        json!({"provider": provider, "verifier": verifier, "redirectUri": redirect_uri}),
    );
    json_response(
        StatusCode::OK,
        json!({"ok": true, "provider": provider, "flow": "auth_code", "authUrl": auth_url, "state": state_val,
               "codeVerifier": verifier, "codeChallenge": challenge, "redirectUri": redirect_uri,
               "callbackPath": format!("/api/admin/oauth/callback/{provider}"),
               "instructions": "Sign in, then paste the code (or the token bundle) returned by Cline."}),
    )
}

fn public_base(body: &Value, headers: &HeaderMap) -> String {
    if let Some(base) = body
        .get("publicBaseUrl")
        .and_then(|v| v.as_str())
        .map(|s| s.trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
    {
        return base;
    }
    if let Some(base) = std::env::var("ROUTERX_PUBLIC_URL")
        .ok()
        .map(|s| s.trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
    {
        return base;
    }
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get("host"))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').next().unwrap_or("").trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(host) = host {
        let proto = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(',').next().unwrap_or("").trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "http".to_string());
        return format!("{proto}://{host}");
    }
    "http://127.0.0.1:20128".to_string()
}

async fn openrouter_start(st: &AppState, redirect: &str, headers: &HeaderMap) -> Response {
    let verifier = pkce_verifier();
    let challenge = sha256_b64url(&verifier);
    let state_val = random_b64url(24);
    let redirect_uri = if redirect.is_empty() {
        format!(
            "{}/api/admin/oauth/callback/openrouter",
            public_base(&json!({}), headers)
        )
    } else {
        redirect.to_string()
    };
    let auth_url = format!(
        "{OPENROUTER_AUTH_URL}?callback_url={}&code_challenge={}&code_challenge_method=S256",
        urlencode(&redirect_uri),
        urlencode(&challenge)
    );
    st.oauth_pending.lock().unwrap().insert(
        format!("ext:openrouter:{state_val}"),
        json!({"provider": "openrouter", "verifier": verifier, "redirectUri": redirect_uri}),
    );
    json_response(
        StatusCode::OK,
        json!({"ok": true, "provider": "openrouter", "flow": "pkce", "authUrl": auth_url, "state": state_val,
               "codeVerifier": verifier, "codeChallenge": challenge, "redirectUri": redirect_uri,
               "callbackPath": "/api/admin/oauth/callback/openrouter",
               "instructions": "Sign in with OpenRouter; it redirects back with ?code=... to exchange for an API key."}),
    )
}

/* ------------------------------ poll flow ------------------------------ */

struct DeviceTokens {
    access: String,
    refresh: String,
    email: Option<String>,
    expires_in: Option<u64>,
    psd: Value,
}

pub async fn poll(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(resp) = require_admin(&st, &headers) {
        return resp;
    }
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
    let code = body
        .get("deviceCode")
        .or_else(|| body.get("device_code"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if code.is_empty() {
        return openai_error(StatusCode::BAD_REQUEST, "deviceCode is required", "invalid_request_error", "bad_request");
    }
    match provider.as_str() {
        "kilocode" => kilocode_poll(&st, &code).await,
        "codebuddy-intl" | "codebuddy-cn" => codebuddy_poll(&st, &provider, &code).await,
        "nous" => nous_poll(&st, &code).await,
        "minimax-code" | "minimax-code-global" => minimax_poll(&st, &provider, &code).await,
        "opencode-zen" | "opencode-go" => opencode_poll(&st, &provider, &code).await,
        "glm" | "zai" | "glm-global" | "zcode" => glm_poll(&st, &code).await,
        "freebuff" => freebuff_poll(&st, &code, &body).await,
        _ => ok_fail_status("error", format!("unsupported poll provider '{provider}'")),
    }
}

async fn finish_login(st: &AppState, provider: &str, t: DeviceTokens) -> Response {
    let credential = t.access.clone();
    let models = free_models_after_connect(st, provider, &credential).await;
    let input = ConnInput {
        provider: provider.to_string(),
        api_key: None,
        access: t.access,
        refresh: t.refresh,
        email: t.email,
        expires_in: t.expires_in,
        psd: t.psd,
        name: None,
        models: if models.is_empty() { None } else { Some(models.clone()) },
    };
    match save_connection(st, input) {
        Ok(id) => json_response(
            StatusCode::OK,
            json!({"ok": true, "status": "authorized", "provider": provider, "id": id, "models": models}),
        ),
        Err(e) => ok_fail_status("error", e),
    }
}

async fn kilocode_poll(st: &AppState, code: &str) -> Response {
    let url = format!("{KILO_DEVICE_URL}/{}", urlencode(code));
    match get_json(&st.client, &url, &[]).await {
        Ok((202, _)) => json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": "kilocode"})),
        Ok((403, _)) => ok_fail_status("denied", "authorization denied"),
        Ok((410, _)) => ok_fail_status("expired", "device code expired"),
        Ok((200, data)) => {
            if sv(&data, &["status"]) != "approved" || sv(&data, &["token"]).is_empty() {
                return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": "kilocode"}));
            }
            let token = sv(&data, &["token"]);
            let email = sv(&data, &["userEmail"]);
            let mut psd = json!({"authMethod": "device"});
            if let Ok((200, profile)) = get_json(&st.client, KILO_PROFILE_URL, &hdrs(&[("Authorization", &format!("Bearer {token}"))])).await {
                if let Some(org) = profile.get("organizations").and_then(|v| v.as_array()).and_then(|a| a.first()) {
                    if let Some(id) = org.get("id").and_then(|v| v.as_str()) {
                        psd["orgId"] = json!(id);
                    }
                }
            }
            finish_login(
                st,
                "kilocode",
                DeviceTokens { access: token, refresh: String::new(), email: if email.is_empty() { None } else { Some(email) }, expires_in: None, psd },
            )
            .await
        }
        Ok((status, _)) => ok_fail_status("error", format!("poll failed: HTTP {status}")),
        Err(e) => ok_fail_status("error", e),
    }
}

async fn codebuddy_poll(st: &AppState, provider: &str, state: &str) -> Response {
    let mut headers = codebuddy_headers(provider);
    headers.push(("X-No-Enterprise-Id".into(), "true".into()));
    headers.push(("X-No-Department-Info".into(), "true".into()));
    let url = format!("{}/v2/plugin/auth/token?state={}", codebuddy_base(provider), urlencode(state));
    match get_json(&st.client, &url, &headers).await {
        Ok((200, data)) => {
            let code_field = data.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
            let inner = data.get("data").cloned().unwrap_or(Value::Null);
            if code_field == 0 && !sv(&inner, &["accessToken"]).is_empty() {
                let access = sv(&inner, &["accessToken"]);
                let refresh = sv(&inner, &["refreshToken"]);
                let expires_in = inner.get("expiresIn").and_then(|v| v.as_u64());
                finish_login(
                    st,
                    provider,
                    DeviceTokens { access, refresh, email: None, expires_in, psd: json!({"authMethod": "device"}) },
                )
                .await
            } else if code_field == 11217 {
                json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider}))
            } else {
                ok_fail_status("error", sv(&data, &["msg", "error"]))
            }
        }
        Ok((status, _)) => json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "message": format!("HTTP {status}")})),
        Err(e) => ok_fail_status("error", e),
    }
}

async fn nous_poll(st: &AppState, code: &str) -> Response {
    let form = vec![
        ("grant_type".to_string(), "urn:ietf:params:oauth:grant-type:device_code".to_string()),
        ("client_id".to_string(), "hermes-cli".to_string()),
        ("device_code".to_string(), code.to_string()),
    ];
    match post_form(&st.client, NOUS_TOKEN_URL, &form, &[]).await {
        Ok((status, data)) => {
            let err = sv(&data, &["error"]);
            if err == "authorization_pending" || err == "slow_down" {
                return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": "nous"}));
            }
            if !err.is_empty() {
                return ok_fail_status("error", format!("{err}: {}", sv(&data, &["error_description"])));
            }
            if !(200..300).contains(&status) {
                return ok_fail_status("error", format!("token endpoint HTTP {status}"));
            }
            let access = sv(&data, &["access_token"]);
            let refresh = sv(&data, &["refresh_token"]);
            if access.is_empty() {
                return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": "nous"}));
            }
            let expires_in = num(&data, "expires_in").or(Some(3600));
            let mut api_key = access.clone();
            let mut psd = json!({"authMethod": "device", "inferenceBaseUrl": "https://inference-api.nousresearch.com/v1"});
            if let Ok((stcode, keydata)) = post_json(
                &st.client,
                NOUS_AGENT_KEY_URL,
                &json!({"min_ttl_seconds": 7200}),
                &hdrs(&[("Authorization", &format!("Bearer {access}"))]),
            )
            .await
            {
                if (200..300).contains(&stcode) {
                    let k = sv(&keydata, &["api_key"]);
                    if !k.is_empty() {
                        api_key = k;
                        psd["agentKeyId"] = json!(sv(&keydata, &["key_id"]));
                        psd["agentKeyExpiresAt"] = json!(sv(&keydata, &["expires_at"]));
                    }
                }
            }
            let credential = api_key.clone();
            let models = free_models_after_connect(st, "nous", &credential).await;
            let input = ConnInput {
                provider: "nous".into(),
                api_key: Some(api_key),
                access,
                refresh,
                email: None,
                expires_in,
                psd,
                name: None,
                models: if models.is_empty() { None } else { Some(models.clone()) },
            };
            match save_connection(st, input) {
                Ok(id) => json_response(StatusCode::OK, json!({"ok": true, "status": "authorized", "provider": "nous", "id": id, "models": models})),
                Err(e) => ok_fail_status("error", e),
            }
        }
        Err(e) => ok_fail_status("error", e),
    }
}

async fn minimax_poll(st: &AppState, provider: &str, code: &str) -> Response {
    let (verifier, poll_by_user) = {
        let map = st.oauth_pending.lock().unwrap();
        let sess = map.get(&format!("minimax:{provider}:{code}")).cloned().unwrap_or(Value::Null);
        (
            sess.get("codeVerifier").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            sess.get("pollByUser").and_then(|v| v.as_bool()).unwrap_or(false),
        )
    };
    let mut form = vec![
        ("grant_type".to_string(), MINIMAX_GRANT.to_string()),
        ("client_id".to_string(), MINIMAX_CLIENT_ID.to_string()),
    ];
    if poll_by_user {
        form.push(("user_code".to_string(), code.to_string()));
    } else {
        form.push(("device_code".to_string(), code.to_string()));
    }
    if !verifier.is_empty() {
        form.push(("code_verifier".to_string(), verifier));
    }
    let url = format!("{}/oauth2/token", minimax_account_base(provider));
    match post_form(&st.client, &url, &form, &[]).await {
        Ok((_, data)) => {
            match sv(&data, &["status"]).as_str() {
                "pending" => return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider})),
                "slow_down" => return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider, "slowDown": true})),
                "denied" | "access_denied" => return ok_fail_status("denied", "sign-in denied"),
                "expired" | "expired_token" => return ok_fail_status("expired", "sign-in window closed"),
                _ => {}
            }
            let err = sv(&data, &["error"]);
            if !err.is_empty() {
                if err == "authorization_pending" || err == "slow_down" {
                    return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider}));
                }
                return ok_fail_status("error", format!("{err}: {}", sv(&data, &["error_description"])));
            }
            let access = sv(&data, &["access_token"]);
            if access.is_empty() {
                return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider}));
            }
            let refresh = sv(&data, &["refresh_token"]);
            let expires_in = num(&data, "expires_in").or(Some(3600));
            finish_login(
                st,
                provider,
                DeviceTokens { access, refresh, email: None, expires_in, psd: json!({"authMethod": "device", "site": minimax_account_base(provider)}) },
            )
            .await
        }
        Err(e) => ok_fail_status("error", e),
    }
}

async fn opencode_poll(st: &AppState, provider: &str, code: &str) -> Response {
    let headers = hdrs(&[("User-Agent", OPENCODE_UA)]);
    match post_json(
        &st.client,
        OPENCODE_TOKEN_URL,
        &json!({"client_id": OPENCODE_CLIENT_ID, "device_code": code, "grant_type": OPENCODE_GRANT}),
        &headers,
    )
    .await
    {
        Ok((status, data)) => {
            let err = sv(&data, &["error"]);
            if !err.is_empty() {
                if err == "authorization_pending" || err == "slow_down" {
                    return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider}));
                }
                return ok_fail_status("error", err);
            }
            if status != 200 {
                return ok_fail_status("error", format!("OpenCode token exchange failed: HTTP {status}"));
            }
            let access = sv(&data, &["access_token"]);
            if access.is_empty() {
                return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider}));
            }
            let refresh = sv(&data, &["refresh_token"]);
            let expires_in = num(&data, "expires_in");
            let mut psd = json!({"authMethod": "oauth", "server": OPENCODE_SERVER});
            let auth = format!("Bearer {access}");
            if let Ok((200, user)) = get_json(&st.client, &format!("{OPENCODE_SERVER}/api/user"), &hdrs(&[("Authorization", &auth), ("User-Agent", OPENCODE_UA)])).await {
                let account = sv(&user, &["id"]);
                if !account.is_empty() {
                    psd["accountId"] = json!(account);
                }
            }
            if let Ok((200, orgs)) = get_json(&st.client, &format!("{OPENCODE_SERVER}/api/orgs"), &hdrs(&[("Authorization", &auth), ("User-Agent", OPENCODE_UA)])).await {
                let mut org_id = sv(&orgs, &["org_id"]);
                if org_id.is_empty() {
                    org_id = sv(&orgs, &["id"]);
                }
                if org_id.is_empty() {
                    if let Some(arr) = orgs.get("data").and_then(|v| v.as_array()).or_else(|| orgs.get("orgs").and_then(|v| v.as_array())) {
                        if let Some(first) = arr.first() {
                            org_id = sv(first, &["id", "org_id"]);
                        }
                    }
                }
                if !org_id.is_empty() {
                    psd["orgId"] = json!(org_id);
                }
            }
            finish_login(st, provider, DeviceTokens { access, refresh, email: None, expires_in, psd }).await
        }
        Err(e) => ok_fail_status("error", e),
    }
}

async fn freebuff_poll(st: &AppState, code: &str, body: &Value) -> Response {
    let (mut fp_hash, mut expires_at) = {
        let map = st.oauth_pending.lock().unwrap();
        let sess = map.get(&format!("freebuff:{code}")).cloned().unwrap_or(Value::Null);
        (
            sess.get("fingerprintHash").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            sess.get("expiresAt").and_then(|v| v.as_i64()).unwrap_or(((now_secs() + 3600) * 1000) as i64),
        )
    };
    // The dashboard may poll from a fresh process or pass the session back
    // directly: accept fingerprintHash/expiresAt from the poll body too.
    if fp_hash.is_empty() {
        fp_hash = body
            .get("fingerprintHash")
            .or_else(|| body.get("fingerprint_hash"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
    }
    if let Some(v) = body.get("expiresAt").and_then(|v| v.as_i64()) {
        if v > 0 {
            expires_at = v;
        }
    }
    if fp_hash.is_empty() {
        return ok_fail_status("expired", "unknown or expired freebuff session (pass fingerprintHash)");
    }
    let url = format!(
        "{FREEBUFF_BASE}/api/auth/cli/status?fingerprintId={}&fingerprintHash={}&expiresAt={}",
        urlencode(code),
        fp_hash,
        expires_at
    );
    match get_json(&st.client, &url, &hdrs(&[("User-Agent", "codebuff-cli/0.0.138")])).await {
        Ok((204, _)) | Ok((401, _)) => json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": "freebuff"})),
        Ok((404, _)) | Ok((410, _)) => ok_fail_status("expired", "session expired"),
        Ok((200, data)) => {
            let user = data.get("user").cloned().unwrap_or(Value::Null);
            let mut token = sv(&data, &["authToken", "auth_token", "accessToken", "access_token", "token", "apiKey"]);
            if token.is_empty() {
                token = sv(&user, &["authToken", "auth_token", "accessToken", "access_token", "token", "apiKey"]);
            }
            if token.is_empty() {
                return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": "freebuff"}));
            }
            let email = {
                let e = sv(&data, &["email"]);
                if e.is_empty() { sv(&user, &["email"]) } else { e }
            };
            let psd = json!({"authMethod": "device_code", "fingerprintId": code, "userId": sv(&user, &["id"])});
            finish_login(
                st,
                "freebuff",
                DeviceTokens { access: token, refresh: String::new(), email: if email.is_empty() { None } else { Some(email) }, expires_in: None, psd },
            )
            .await
        }
        Ok((status, _)) => json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "message": format!("HTTP {status}")})),
        Err(e) => ok_fail_status("error", e),
    }
}


/* ------------------------------ Z.ai GLM (ZCode CLI poll) ------------------------------ */

fn glm_success_code(v: Option<&Value>) -> bool {
    match v {
        None => true,
        Some(Value::Number(n)) => n.as_f64().map(|f| f == 0.0 || f == 200.0).unwrap_or(false),
        Some(Value::String(s)) => s.is_empty() || s == "0" || s == "200",
        _ => false,
    }
}

fn glm_is_default_name(name: &str) -> bool {
    let n = name.trim().to_lowercase();
    n.contains("默认机构") || n.contains("默认项目") || n == "default"
}

fn glm_pick_org_project(customer: &Value) -> Option<(String, String)> {
    let orgs = customer.get("organizations").and_then(|v| v.as_array())?;
    let mut first: Option<(String, String)> = None;
    for o in orgs {
        let org_id = sv(o, &["organizationId"]);
        if org_id.is_empty() {
            continue;
        }
        let Some(projects) = o.get("projects").and_then(|v| v.as_array()) else { continue };
        for p in projects {
            if sv(p, &["projectType"]) == "2" {
                continue;
            }
            let project_id = sv(p, &["projectId"]);
            if project_id.is_empty() {
                continue;
            }
            if first.is_none() {
                first = Some((org_id.clone(), project_id.clone()));
            }
            if glm_is_default_name(&sv(o, &["organizationName"])) && glm_is_default_name(&sv(p, &["projectName"])) {
                return Some((org_id, project_id));
            }
        }
    }
    first
}

async fn glm_start(st: &AppState) -> Response {
    let poll_token = random_hex(32);
    let headers = hdrs(&[("Authorization", &format!("Bearer {poll_token}")), ("Content-Type", "application/json")]);
    match post_json(&st.client, GLM_INIT_URL, &json!({"provider": "zai"}), &headers).await {
        Ok((status, data)) if status == 200 && glm_success_code(data.get("code")) => {
            let inner = data.get("data").cloned().unwrap_or(Value::Null);
            let flow_id = sv(&inner, &["flow_id"]);
            let authorize_url = sv(&inner, &["authorize_url"]);
            if flow_id.is_empty() || authorize_url.is_empty() {
                return ok_fail("ZCode OAuth init response missing flow_id/authorize_url");
            }
            st.oauth_pending.lock().unwrap().insert(
                format!("glm:{flow_id}"),
                json!({"pollToken": poll_token}),
            );
            let interval = inner.get("poll_interval_sec").and_then(|v| v.as_u64()).unwrap_or(3);
            let expires_at = inner.get("expires_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let now_ms = (now_secs() as f64) * 1000.0;
            let expires_ms = if expires_at <= 0.0 { 0.0 } else if expires_at < 1e12 { expires_at * 1000.0 } else { expires_at };
            let expires_in = if expires_ms > now_ms { ((expires_ms - now_ms) / 1000.0).ceil() as u64 } else { 300 };
            json_response(
                StatusCode::OK,
                json!({"ok": true, "provider": "glm", "flow": "device", "deviceCode": flow_id, "userCode": "",
                       "verificationUri": authorize_url, "verificationUriComplete": authorize_url,
                       "interval": interval, "expiresIn": expires_in,
                       "session": {"zcodePollToken": poll_token},
                       "instructions": "Open the link, sign in with your Z.ai account, then keep this dialog open while it polls."}),
            )
        }
        Ok((status, data)) => ok_fail(format!("ZCode OAuth init failed (HTTP {status}): {}", sv(&data, &["msg", "error"]))),
        Err(e) => ok_fail(e),
    }
}

async fn glm_resolve_plan_key(client: &reqwest::Client, zai_access: &str) -> Result<String, String> {
    let headers = hdrs(&[("Content-Type", "application/json")]);
    let (status, data) = post_json(client, GLM_BUSINESS_LOGIN_URL, &json!({"token": zai_access}), &headers).await?;
    if status != 200 || !glm_success_code(data.get("code")) {
        return Err(format!("business login for Z.ai failed (HTTP {status}): {}", sv(&data, &["msg", "error"])));
    }
    let inner = data.get("data").cloned().unwrap_or(Value::Null);
    let mut biz = sv(&inner, &["access_token"]);
    if biz.is_empty() {
        biz = sv(&inner, &["accessToken"]);
    }
    if biz.is_empty() {
        return Err("business login response from Z.ai is missing access_token".into());
    }
    let auth = hdrs(&[("Authorization", &format!("Bearer {biz}")), ("Content-Type", "application/json")]);
    let (status, customer) = get_json(client, &format!("{GLM_BIZ_BASE}/api/biz/customer/getCustomerInfo"), &auth).await?;
    if status != 200 || !glm_success_code(customer.get("code")) {
        return Err(format!("getCustomerInfo for Z.ai failed (HTTP {status})"));
    }
    let customer_data = customer.get("data").cloned().unwrap_or_else(|| customer.clone());
    let (org_id, project_id) = glm_pick_org_project(&customer_data).ok_or("unable to resolve Z.ai organization and project for the coding plan")?;
    let keys_url = format!(
        "{GLM_BIZ_BASE}/api/biz/v1/organization/{}/projects/{}/api_keys",
        urlencode(&org_id),
        urlencode(&project_id)
    );
    let (status, keys) = get_json(client, &keys_url, &auth).await?;
    if status != 200 {
        return Err(format!("listing api_keys for Z.ai failed (HTTP {status})"));
    }
    let mut api_key = String::new();
    if let Some(list) = keys.get("data").and_then(|v| v.as_array()) {
        for item in list {
            if sv(item, &["name"]) == GLM_PLAN_KEY_NAME {
                api_key = sv(item, &["apiKey"]);
                if !api_key.is_empty() {
                    break;
                }
            }
        }
    }
    if api_key.is_empty() {
        let (cstatus, created) = post_json(client, &keys_url, &json!({"name": GLM_PLAN_KEY_NAME}), &auth).await?;
        if cstatus != 200 {
            return Err(format!("creating api_key for Z.ai failed (HTTP {cstatus})"));
        }
        if let Some(inner) = created.get("data") {
            api_key = sv(inner, &["apiKey"]);
        }
    }
    if api_key.trim().is_empty() {
        return Err("api_keys response from Z.ai is missing apiKey".into());
    }
    let copy_url = format!("{keys_url}/copy/{}", urlencode(&api_key));
    let (cstatus, copied) = get_json(client, &copy_url, &auth).await?;
    if cstatus != 200 {
        return Err(format!("copying api key for Z.ai failed (HTTP {cstatus})"));
    }
    let copied_inner = copied.get("data").cloned().unwrap_or_else(|| copied.clone());
    let secret = sv(&copied_inner, &["secretKey"]);
    if secret.trim().is_empty() {
        return Err("api key copy response from Z.ai is missing secretKey".into());
    }
    Ok(format!("{api_key}.{secret}"))
}

async fn glm_poll(st: &AppState, code: &str) -> Response {
    let poll_token = {
        let map = st.oauth_pending.lock().unwrap();
        map.get(&format!("glm:{code}"))
            .and_then(|s| s.get("pollToken").and_then(|v| v.as_str()).map(|x| x.to_string()))
            .unwrap_or_default()
    };
    if poll_token.is_empty() {
        return ok_fail_status("error", "missing ZCode poll token — restart the GLM login flow");
    }
    let url = format!("{GLM_POLL_URL}/{}", urlencode(code));
    let headers = hdrs(&[("Authorization", &format!("Bearer {poll_token}"))]);
    match get_json(&st.client, &url, &headers).await {
        Ok((404, _)) => json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": "glm"})),
        Ok((200, data)) => {
            if !glm_success_code(data.get("code")) {
                return ok_fail_status("denied", format!("ZCode authorization failed: {}", sv(&data, &["msg", "error"])));
            }
            let inner = data.get("data").cloned().unwrap_or(Value::Null);
            match sv(&inner, &["status"]).as_str() {
                "pending" => return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": "glm"})),
                "failed" => return ok_fail_status("denied", "ZCode authorization failed or was cancelled"),
                "ready" => {}
                _ => return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": "glm"})),
            }
            let zai = inner.get("zai").cloned().unwrap_or(Value::Null);
            let mut zai_access = sv(&zai, &["access_token", "accessToken"]);
            if zai_access.is_empty() {
                zai_access = sv(&inner, &["accessToken", "access_token"]);
            }
            if zai_access.is_empty() {
                return ok_fail_status("denied", "ZCode poll response missing Z.ai access token");
            }
            let plan_key = match glm_resolve_plan_key(&st.client, &zai_access).await {
                Ok(k) => k,
                Err(e) => return ok_fail_status("error", e),
            };
            let user = inner.get("user").cloned().unwrap_or(Value::Null);
            let email = sv(&user, &["email"]);
            let psd = json!({
                "authMethod": "cli_poll",
                "zcodeJwtToken": sv(&inner, &["token"]),
                "userId": sv(&user, &["user_id"]),
                "zaiRefreshToken": sv(&zai, &["refresh_token"]),
            });
            finish_login(
                st,
                "glm",
                DeviceTokens {
                    access: plan_key.clone(),
                    refresh: String::new(),
                    email: if email.is_empty() { None } else { Some(email) },
                    expires_in: None,
                    psd,
                },
            )
            .await
        }
        Ok((status, _)) => ok_fail_status("error", format!("ZCode poll failed (HTTP {status})")),
        Err(e) => ok_fail_status("error", e),
    }
}

/* ------------------------------ auth-code exchange ------------------------------ */

fn decode_b64_any(input: &str) -> Option<Vec<u8>> {
    let t = input.trim();
    for eng in [
        base64::engine::GeneralPurpose::new(&base64::alphabet::URL_SAFE, base64::engine::GeneralPurposeConfig::new().with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)),
        base64::engine::general_purpose::STANDARD,
    ] {
        if let Ok(v) = eng.decode(t) {
            return Some(v);
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = ((bytes[i + 1] as char).to_digit(16), (bytes[i + 2] as char).to_digit(16)) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Extract the raw code value from whatever the user pasted: a bare code, the
/// full callback URL from the app.cline.bot page, or a percent-encoded bundle.
fn normalize_pasted_code(input: &str) -> String {
    let trimmed = input.trim();
    let candidate = if let Some(pos) = trimmed.find("code=") {
        let rest = &trimmed[pos + 5..];
        let end = rest.find(|c| c == '&' || c == '#' || c == ' ').unwrap_or(rest.len());
        rest[..end].to_string()
    } else {
        trimmed.to_string()
    };
    percent_decode(candidate.trim())
}

fn decode_cline_bundle(code: &str) -> Option<Value> {
    let normalized = normalize_pasted_code(code);
    let trimmed = normalized.trim();
    let is_candidate = |v: &Value| !sv(v, &["accessToken", "access_token"]).is_empty();
    // 1) base64url JSON bundle, optionally followed by a ".<signature>" segment
    let primary = trimmed.split('.').next().unwrap_or(trimmed);
    if let Some(bytes) = decode_b64_any(primary) {
        let text = String::from_utf8_lossy(&bytes).to_string();
        if let Some(end) = text.rfind('}') {
            if let Ok(v) = serde_json::from_str::<Value>(&text[..=end]) {
                if is_candidate(&v) {
                    return Some(v);
                }
            }
        }
    }
    // 2) percent-decoded / literal JSON with a trailing signature
    if let Some(i) = trimmed.find('}') {
        if let Some(bytes) = decode_b64_any(&trimmed[..=i]) {
            let text = String::from_utf8_lossy(&bytes).to_string();
            if let Some(end) = text.rfind('}') {
                if let Ok(v) = serde_json::from_str::<Value>(&text[..=end]) {
                    if is_candidate(&v) {
                        return Some(v);
                    }
                }
            }
        }
        if let Ok(v) = serde_json::from_str::<Value>(&trimmed[..=i]) {
            if is_candidate(&v) {
                return Some(v);
            }
        }
    }
    // 3) bare JSON
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if is_candidate(&v) {
            return Some(v);
        }
    }
    None
}

pub async fn complete(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(resp) = require_admin(&st, &headers) {
        return resp;
    }
    exchange_from_body(&st, &body).await
}

async fn exchange_from_body(st: &AppState, body: &Value) -> Response {
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
    let code = normalize_pasted_code(body.get("code").and_then(|v| v.as_str()).unwrap_or(""));
    if code.is_empty() {
        return openai_error(StatusCode::BAD_REQUEST, "code is required", "invalid_request_error", "bad_request");
    }
    match provider.as_str() {
        "cline" | "clinepass" => cline_exchange(st, &provider, body).await,
        "openrouter" => openrouter_exchange(st, body).await,
        _ => ok_fail(format!("complete flow not supported for '{provider}' (device flows use /api/admin/oauth/poll)")),
    }
}

async fn cline_exchange(st: &AppState, provider: &str, body: &Value) -> Response {
    let code = normalize_pasted_code(body.get("code").and_then(|v| v.as_str()).unwrap_or(""));
    if let Some(bundle) = decode_cline_bundle(&code) {
        let access = sv(&bundle, &["accessToken", "access_token"]);
        if !access.is_empty() {
            let refresh = sv(&bundle, &["refreshToken", "refresh_token"]);
            let email = sv(&bundle, &["email"]);
            let psd = json!({
                "authMethod": "authorization_code",
                "firstName": sv(&bundle, &["firstName"]),
                "lastName": sv(&bundle, &["lastName"]),
                "expiresAt": sv(&bundle, &["expiresAt"]),
            });
            return finish_login(
                st,
                provider,
                DeviceTokens {
                    access,
                    refresh,
                    email: if email.is_empty() { None } else { Some(email) },
                    expires_in: None,
                    psd,
                },
            )
            .await;
        }
    }
    let state_val = body.get("state").and_then(|v| v.as_str()).unwrap_or("");
    let (verifier, redirect) = {
        let map = st.oauth_pending.lock().unwrap();
        let sess = map.get(&format!("ext:cline:{state_val}")).cloned().unwrap_or(Value::Null);
        (
            body.get("codeVerifier")
                .and_then(|v| v.as_str())
                .map(|x| x.to_string())
                .unwrap_or_else(|| sess.get("verifier").and_then(|v| v.as_str()).unwrap_or("").to_string()),
            body.get("redirectUri")
                .and_then(|v| v.as_str())
                .map(|x| x.to_string())
                .unwrap_or_else(|| sess.get("redirectUri").and_then(|v| v.as_str()).unwrap_or("").to_string()),
        )
    };
    if verifier.is_empty() {
        return ok_fail("missing codeVerifier/state: start the Cline login from the dashboard first");
    }
    let payload = json!({
        "code": code,
        "code_verifier": verifier,
        "redirect_uri": redirect,
        "grant_type": "authorization_code",
        "client_type": "extension",
    });
    let mut headers = cline_headers();
    headers.push(("Content-Type".into(), "application/json".into()));
    match post_json(&st.client, CLINE_TOKEN_URL, &payload, &headers).await {
        Ok((200, data)) => {
            let inner = data.get("data").cloned().unwrap_or(Value::Null);
            let mut access = sv(&inner, &["accessToken"]);
            if access.is_empty() {
                access = sv(&data, &["accessToken"]);
            }
            let mut refresh = sv(&inner, &["refreshToken"]);
            if refresh.is_empty() {
                refresh = sv(&data, &["refreshToken"]);
            }
            if access.is_empty() {
                return ok_fail_status("error", "token response missing accessToken");
            }
            let expires_in = inner.get("expiresIn").and_then(|v| v.as_u64()).or_else(|| data.get("expiresIn").and_then(|v| v.as_u64()));
            finish_login(
                st,
                provider,
                DeviceTokens { access, refresh, email: None, expires_in, psd: json!({"authMethod": "authorization_code"}) },
            )
            .await
        }
        Ok((status, _)) => ok_fail_status("error", format!("Cline token exchange failed: HTTP {status}")),
        Err(e) => ok_fail_status("error", e),
    }
}

async fn openrouter_exchange(st: &AppState, body: &Value) -> Response {
    let code = normalize_pasted_code(body.get("code").and_then(|v| v.as_str()).unwrap_or(""));
    let state_val = body.get("state").and_then(|v| v.as_str()).unwrap_or("");
    let verifier = {
        let req_verifier = body.get("codeVerifier").and_then(|v| v.as_str()).map(|x| x.to_string()).unwrap_or_default();
        if !req_verifier.is_empty() {
            req_verifier
        } else {
            let map = st.oauth_pending.lock().unwrap();
            map.get(&format!("ext:openrouter:{state_val}"))
                .and_then(|s| s.get("verifier").and_then(|v| v.as_str()).map(|x| x.to_string()))
                .unwrap_or_default()
        }
    };
    if verifier.is_empty() {
        return ok_fail("missing codeVerifier/state: start the OpenRouter login first");
    }
    let payload = json!({"code": code, "code_verifier": verifier, "code_challenge_method": "S256"});
    match post_json(&st.client, OPENROUTER_KEYS_URL, &payload, &hdrs(&[("Content-Type", "application/json")])).await {
        Ok((200, data)) => {
            let key = sv(&data, &["key"]);
            if key.is_empty() {
                return ok_fail_status("error", format!("OpenRouter did not return a key: {}", data));
            }
            let models = free_models_after_connect(st, "openrouter", &key).await;
            let input = ConnInput {
                provider: "openrouter".into(),
                api_key: Some(key.clone()),
                access: key,
                refresh: String::new(),
                email: None,
                expires_in: None,
                psd: json!({"authMethod": "oauth_pkce"}),
                name: None,
                models: if models.is_empty() { None } else { Some(models.clone()) },
            };
            match save_connection(st, input) {
                Ok(id) => json_response(StatusCode::OK, json!({"ok": true, "status": "authorized", "provider": "openrouter", "id": id, "models": models})),
                Err(e) => ok_fail_status("error", e),
            }
        }
        Ok((status, data)) => ok_fail_status("error", format!("OpenRouter key exchange failed: HTTP {status} {}", sv(&data, &["error", "message"]))),
        Err(e) => ok_fail_status("error", e),
    }
}

/// GET /api/admin/oauth/callback/{provider}?code=..&state=..
/// Public route: the unguessable pending state started by an authenticated
/// admin is the CSRF token for the exchange.
pub async fn callback(
    State(st): State<AppState>,
    Path(provider): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let provider = provider.trim().to_ascii_lowercase();
    let code = q.get("code").cloned().unwrap_or_default();
    let state = q.get("state").cloned().unwrap_or_default();
    if code.is_empty() {
        return Html("<html><body><h3>Missing code parameter.</h3></body></html>".to_string()).into_response();
    }
    let provider = if provider == "cline" || provider == "clinepass" || provider == "openrouter" {
        provider
    } else {
        "cline".to_string()
    };
    let body = json!({"provider": provider, "code": code, "state": state});
    let resp = exchange_from_body(&st, &body).await;
    let (_parts, body_bytes) = resp.into_parts();
    let bytes = axum::body::to_bytes(body_bytes, usize::MAX).await.unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes).to_string();
    let ok = text.contains("\"status\":\"authorized\"");
    let html = if ok {
        "<html><body style=\"font-family:sans-serif\"><h3>Connected. You can close this tab and return to the dashboard.</h3></body></html>"
    } else {
        "<html><body style=\"font-family:sans-serif\"><h3>Connection failed. Return to the dashboard and try again.</h3></body></html>"
    };
    Html(html.to_string()).into_response()
}

/* ------------------------------ token refresh ------------------------------ */

struct RefreshResult {
    access: String,
    refresh: String,
    expires_in: Option<u64>,
    psd: Option<Value>,
}

async fn refresh_token(client: &reqwest::Client, provider: &str, refresh_token: &str, psd: &Value) -> Result<RefreshResult, String> {
    match provider {
        "cline" | "clinepass" => {
            let mut headers = cline_headers();
            headers.push(("Content-Type".into(), "application/json".into()));
            let body = json!({"refreshToken": refresh_token, "grantType": "refresh_token", "clientType": "extension"});
            let (status, data) = post_json(client, CLINE_REFRESH_URL, &body, &headers).await?;
            if status != 200 {
                return Err(format!("cline refresh HTTP {status}"));
            }
            let inner = data.get("data").cloned().unwrap_or(Value::Null);
            let mut access = sv(&inner, &["accessToken"]);
            if access.is_empty() {
                access = sv(&data, &["accessToken"]);
            }
            if access.is_empty() {
                return Err("cline refresh returned no accessToken".into());
            }
            let mut refresh = sv(&inner, &["refreshToken"]);
            if refresh.is_empty() {
                refresh = sv(&data, &["refreshToken"]);
            }
            let expires_in = inner.get("expiresIn").and_then(|v| v.as_u64()).or_else(|| data.get("expiresIn").and_then(|v| v.as_u64()));
            Ok(RefreshResult { access, refresh: if refresh.is_empty() { refresh_token.to_string() } else { refresh }, expires_in, psd: None })
        }
        "codebuddy-intl" | "codebuddy-cn" => {
            let (url, domain, ua) = if provider == "codebuddy-cn" {
                ("https://copilot.tencent.com/v2/plugin/auth/token/refresh", "copilot.tencent.com", "CLI/2.63.2 CodeBuddy/2.63.2")
            } else {
                ("https://www.codebuddy.ai/v2/plugin/auth/token/refresh", "www.codebuddy.ai", "IDE/2.63.2 CodeBuddy/2.63.2")
            };
            let headers = vec![
                ("User-Agent".into(), ua.into()),
                ("X-Requested-With".into(), "XMLHttpRequest".into()),
                ("X-Domain".into(), domain.into()),
                ("X-Refresh-Token".into(), refresh_token.to_string()),
                ("X-Auth-Refresh-Source".into(), "plugin".into()),
                ("X-Product".into(), "SaaS".into()),
            ];
            let (status, data) = post_raw(client, url, "{}".into(), "application/json", &headers).await?;
            if !(200..300).contains(&status) {
                return Err(format!("{provider} refresh HTTP {status}"));
            }
            if let Some(code) = data.get("code").and_then(|v| v.as_i64()) {
                if code != 0 {
                    return Err(format!("{provider} refresh rejected code {code}: {}", sv(&data, &["msg"])));
                }
            }
            let inner = data.get("data").cloned().unwrap_or(Value::Null);
            let access = sv(&inner, &["accessToken"]);
            if access.is_empty() {
                return Err(format!("{provider} refresh returned no accessToken"));
            }
            let refresh = sv(&inner, &["refreshToken"]);
            let expires_in = inner.get("expiresIn").and_then(|v| v.as_u64());
            Ok(RefreshResult { access, refresh: if refresh.is_empty() { refresh_token.to_string() } else { refresh }, expires_in, psd: None })
        }
        "nous" => {
            let form = vec![
                ("grant_type".to_string(), "refresh_token".to_string()),
                ("refresh_token".to_string(), refresh_token.to_string()),
                ("client_id".to_string(), "hermes-cli".to_string()),
            ];
            let headers = hdrs(&[("x-nous-refresh-token", refresh_token)]);
            let (status, data) = post_form(client, NOUS_TOKEN_URL, &form, &headers).await?;
            if !(200..300).contains(&status) {
                return Err(format!("nous refresh HTTP {status}"));
            }
            let access = sv(&data, &["access_token"]);
            if access.is_empty() {
                return Err("nous refresh returned no access_token".into());
            }
            let refresh = sv(&data, &["refresh_token"]);
            let expires_in = num(&data, "expires_in").or(Some(3600));
            Ok(RefreshResult { access, refresh: if refresh.is_empty() { refresh_token.to_string() } else { refresh }, expires_in, psd: None })
        }
        "opencode-zen" | "opencode-go" | "opencode" => {
            let mut body = json!({"client_id": OPENCODE_CLIENT_ID, "grant_type": "refresh_token", "refresh_token": refresh_token});
            if let Some(org) = psd.get("orgId").and_then(|v| v.as_str()) {
                if !org.is_empty() {
                    body["org_id"] = json!(org);
                }
            }
            let headers = hdrs(&[("User-Agent", OPENCODE_UA), ("Content-Type", "application/json")]);
            let (status, data) = post_json(client, OPENCODE_TOKEN_URL, &body, &headers).await?;
            if status != 200 {
                return Err(format!("opencode refresh HTTP {status}"));
            }
            let access = sv(&data, &["access_token"]);
            if access.is_empty() {
                return Err("opencode refresh returned no access_token".into());
            }
            let refresh = sv(&data, &["refresh_token"]);
            let expires_in = num(&data, "expires_in");
            let new_org = sv(&data, &["org_id"]);
            let psd_update = if new_org.is_empty() { None } else { Some(json!({"orgId": new_org})) };
            Ok(RefreshResult { access, refresh: if refresh.is_empty() { refresh_token.to_string() } else { refresh }, expires_in, psd: psd_update })
        }
        "minimax-code" | "minimax-code-global" => {
            let form = vec![
                ("grant_type".to_string(), "refresh_token".to_string()),
                ("refresh_token".to_string(), refresh_token.to_string()),
                ("client_id".to_string(), MINIMAX_CLIENT_ID.to_string()),
                ("scope".to_string(), "agent.default".to_string()),
                ("audience".to_string(), "agent-backend".to_string()),
            ];
            let url = format!("{}/oauth2/token", minimax_account_base(provider));
            let (status, data) = post_form(client, &url, &form, &[]).await?;
            if !(200..300).contains(&status) {
                return Err(format!("{provider} refresh HTTP {status}"));
            }
            let access = sv(&data, &["access_token"]);
            if access.is_empty() {
                return Err(format!("{provider} refresh returned no access_token"));
            }
            let refresh = sv(&data, &["refresh_token"]);
            let expires_in = num(&data, "expires_in").or(Some(3600));
            Ok(RefreshResult { access, refresh: if refresh.is_empty() { refresh_token.to_string() } else { refresh }, expires_in, psd: None })
        }
        _ => Err(format!("no OAuth refresher for provider '{provider}'")),
    }
}

async fn refresh_connection(st: &AppState, conn_id: &str) -> Result<(String, Option<u64>), String> {
    let (provider, rt, psd) = {
        let s = st.store.lock().unwrap();
        let Some(c) = s.data.connections.iter().find(|c| c.id == conn_id) else {
            return Err("connection not found".into());
        };
        if c.refresh_token.is_empty() {
            return Err("connection has no refresh token".into());
        }
        (c.provider.clone(), c.refresh_token.clone(), c.provider_specific_data.clone())
    };
    let res = refresh_token(&st.client, &provider, &rt, &psd).await?;
    {
        let mut s = st.store.lock().unwrap();
        if let Some(c) = s.data.connections.iter_mut().find(|c| c.id == conn_id) {
            c.access_token = res.access.clone();
            if !res.refresh.is_empty() {
                c.refresh_token = res.refresh.clone();
            }
            if let Some(exp) = res.expires_in.filter(|v| *v > 0) {
                c.expires_at = Some((now_secs() + exp).to_string());
            } else {
                c.expires_at = None;
            }
            if let Some(upd) = res.psd.as_ref() {
                if let Some(obj) = upd.as_object() {
                    if !c.provider_specific_data.is_object() {
                        c.provider_specific_data = json!({});
                    }
                    for (k, v) in obj {
                        c.provider_specific_data[k] = v.clone();
                    }
                }
            }
            let mirror = c.api_key.is_empty() || c.api_key == c.access_token;
            if mirror {
                c.api_key = res.access.clone();
            }
            c.status = "active".to_string();
            c.updated_at = now_iso();
        }
        s.save()?;
    }
    st.rebuild();
    Ok((conn_id.to_string(), res.expires_in))
}

pub async fn refresh(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(resp) = require_admin(&st, &headers) {
        return resp;
    }
    let conn_id = body.get("connectionId").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
    let ids: Vec<String> = {
        let s = st.store.lock().unwrap();
        s.data
            .connections
            .iter()
            .filter(|c| {
                if !conn_id.is_empty() {
                    c.id == conn_id
                } else if !provider.is_empty() {
                    c.provider == provider
                } else {
                    false
                }
            })
            .map(|c| c.id.clone())
            .collect()
    };
    if ids.is_empty() {
        return ok_fail("no matching connection");
    }
    let mut results = Vec::new();
    for id in ids {
        match refresh_connection(&st, &id).await {
            Ok((id, exp)) => results.push(json!({"ok": true, "connectionId": id, "expiresIn": exp})),
            Err(e) => results.push(json!({"ok": false, "connectionId": id, "error": e})),
        }
    }
    json_response(StatusCode::OK, json!({"ok": results.iter().all(|r| r["ok"] == json!(true)), "results": results}))
}

/// Background refresh: every 60s refresh connections whose access token
/// expires within 5 minutes (or is already expired).
pub fn spawn_refresh_loop(st: AppState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            refresh_due(&st).await;
        }
    });
}

async fn refresh_due(st: &AppState) {
    let now = now_secs();
    let ids: Vec<String> = {
        let s = st.store.lock().unwrap();
        s.data
            .connections
            .iter()
            .filter(|c| {
                if c.is_custom || !c.is_active || c.refresh_token.is_empty() {
                    return false;
                }
                match c.expires_at.as_deref().and_then(parse_iso_secs) {
                    Some(exp) if exp > 0 => exp <= now + 300,
                    _ => false,
                }
            })
            .map(|c| c.id.clone())
            .collect()
    };
    for id in ids {
        if let Err(e) = refresh_connection(st, &id).await {
            eprintln!("oauth refresh failed for {id}: {e}");
        }
    }
}

/* ------------------------------ free-only model discovery ------------------------------ */

fn extract_model_list(payload: &Value) -> Vec<Value> {
    if let Some(arr) = payload.as_array() {
        return arr.clone();
    }
    for key in ["data", "models", "recommended", "free", "clinePass", "clineCloud"] {
        if let Some(arr) = payload.get(key).and_then(|v| v.as_array()) {
            return arr.clone();
        }
    }
    Vec::new()
}

fn model_id(row: &Value) -> String {
    sv(row, &["id", "name", "model"])
}

fn zero_price(v: Option<&Value>) -> bool {
    match v {
        None => false,
        Some(Value::String(s)) => s.trim().parse::<f64>().map(|f| f == 0.0).unwrap_or(false),
        Some(Value::Number(n)) => n.as_f64().map(|f| f == 0.0).unwrap_or(false),
        _ => false,
    }
}

fn filter_openrouter_like(rows: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for m in rows {
        let id = model_id(m);
        if id.is_empty() {
            continue;
        }
        let ctx = m
            .get("context_length")
            .and_then(|v| v.as_u64())
            .or_else(|| m.get("top_provider").and_then(|t| t.get("context_length")).and_then(|v| v.as_u64()))
            .unwrap_or(0);
        if ctx < 200_000 {
            continue;
        }
        let pricing = m.get("pricing").cloned().unwrap_or(Value::Null);
        if !(zero_price(pricing.get("prompt")) && zero_price(pricing.get("completion"))) {
            continue;
        }
        out.push(json!({"id": id, "name": sv(m, &["name"]), "contextLength": ctx}));
    }
    out.sort_by(|a, b| b["contextLength"].as_u64().unwrap_or(0).cmp(&a["contextLength"].as_u64().unwrap_or(0)));
    out
}

fn filter_opencode_free(rows: &[Value], known_free: &[String]) -> Vec<Value> {
    let mut out = Vec::new();
    for m in rows {
        let id = model_id(m);
        if id.is_empty() || id == "deepseek-v4-flash-free" {
            continue;
        }
        let free = id.ends_with("-free") || id == "big-pickle" || known_free.iter().any(|k| k == &id);
        if !free {
            continue;
        }
        out.push(json!({"id": id, "name": id}));
    }
    out
}

fn filter_minimax_code(payload: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(providers) = payload.get("providers").and_then(|v| v.as_array()) else {
        return out;
    };
    for p in providers {
        if sv(p, &["providerId"]) != "minimax" {
            continue;
        }
        if let Some(models) = p.get("config").and_then(|c| c.get("models")).and_then(|v| v.as_object()) {
            for (id, meta) in models {
                let mut item = json!({"id": id, "name": sv(meta, &["name"])});
                if let Some(limit) = meta.get("limit").and_then(|l| l.get("context")).and_then(|v| v.as_u64()) {
                    item["contextLength"] = json!(limit);
                }
                out.push(item);
            }
        }
    }
    out
}

pub fn filter_models(filter: &str, payload: &Value, known_free: &[String]) -> Vec<Value> {
    match filter {
        "openrouter-free" | "nous-free" => filter_openrouter_like(&extract_model_list(payload)),
        "opencode-free" => filter_opencode_free(&extract_model_list(payload), known_free),
        "minimax-code" => filter_minimax_code(payload),
        "all" | "static" | "" => extract_model_list(payload)
            .iter()
            .map(|m| {
                let id = model_id(m);
                json!({"id": id, "name": sv(m, &["name"])})
            })
            .filter(|m| !m["id"].as_str().unwrap_or("").is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn models_endpoint(_provider: &str, spec: &Value, base_url: Option<&str>) -> Option<String> {
    if let Some(u) = spec.get("modelsUrl").and_then(|v| v.as_str()) {
        return Some(u.to_string());
    }
    base_url.map(|b| {
        let mut base = b.trim().trim_end_matches('/').to_string();
        for suffix in ["/chat/completions", "/completions", "/messages"] {
            if base.ends_with(suffix) {
                base = base[..base.len() - suffix.len()].to_string();
            }
        }
        format!("{base}/models")
    })
}

fn model_auth_headers(provider: &str, credential: &str) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    if provider == "cline" || provider == "clinepass" {
        let token = credential.trim();
        let bearer = if provider == "cline" && !token.starts_with("workos:") && token.split('.').count() == 3 {
            format!("workos:{token}")
        } else {
            token.to_string()
        };
        headers.push(("Authorization".into(), format!("Bearer {bearer}")));
        headers.extend(cline_headers());
    } else if !credential.is_empty() {
        headers.push(("Authorization".into(), format!("Bearer {credential}")));
    }
    if provider == "nous" {
        headers.push(("HTTP-Referer".into(), "https://nousresearch.com".into()));
        headers.push(("X-Title".into(), "9routerx-rs".into()));
    }
    headers
}

async fn fetch_provider_models(
    client: &reqwest::Client,
    provider: &str,
    url: &str,
    filter: &str,
    credential: &str,
    free_only: bool,
) -> Result<Vec<Value>, String> {
    let headers = model_auth_headers(provider, credential);
    let (status, payload) = get_json(client, url, &headers).await?;
    if !(200..300).contains(&status) {
        return Err(format!("models feed HTTP {status}"));
    }
    let filter = if free_only { filter } else { "all" };
    Ok(filter_models(filter, &payload, &opencode_known_free(provider)))
}

fn opencode_known_free(provider: &str) -> Vec<String> {
    // Known zero-priced IDs that do not carry the "-free" suffix.
    let _ = provider;
    vec!["big-pickle".to_string()]
}

/// POST /api/admin/oauth/fetch-models
/// body: { provider?, connectionId?, baseUrl?, apiKey?, freeOnly? (default true), save? (default true) }
pub async fn fetch_models(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(resp) = require_admin(&st, &headers) {
        return resp;
    }
    let free_only = body.get("freeOnly").and_then(|v| v.as_bool()).unwrap_or(true);
    let save = body.get("save").and_then(|v| v.as_bool()).unwrap_or(true);
    let conn_id = body.get("connectionId").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
    let mut credential = body.get("apiKey").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let mut base_url = body.get("baseUrl").and_then(|v| v.as_str()).map(|s| s.to_string());
    if !conn_id.is_empty() || provider.is_empty() {
        let s = st.store.lock().unwrap();
        let conn = if !conn_id.is_empty() {
            s.data.connections.iter().find(|c| c.id == conn_id)
        } else {
            s.data.connections.iter().find(|c| c.provider == provider && !c.is_custom)
        };
        if let Some(c) = conn {
            if provider.is_empty() {
                provider = c.provider.clone();
            }
            if credential.is_empty() {
                credential = c.credential().to_string();
            }
            if base_url.is_none() {
                base_url = c.base_url.clone();
            }
        }
    }
    let spec = flow_row(&provider).unwrap_or(Value::Null);
    let Some(url) = models_endpoint(&provider, &spec, base_url.as_deref()) else {
        return ok_fail(format!("no model feed configured for provider '{provider}'"));
    };
    let filter = spec.get("modelsFilter").and_then(|v| v.as_str()).unwrap_or("all");
    match fetch_provider_models(&st.client, &provider, &url, filter, &credential, free_only).await {
        Ok(models) => {
            let ids: Vec<String> = models.iter().filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(|s| s.to_string())).collect();
            if save && !ids.is_empty() && !provider.is_empty() {
                let mut s = st.store.lock().unwrap();
                if let Some(c) = s.data.connections.iter_mut().find(|c| c.provider == provider && !c.is_custom) {
                    c.models = ids.clone();
                    c.updated_at = now_iso();
                    let _ = s.save();
                    drop(s);
                    st.rebuild();
                }
            }
            json_response(StatusCode::OK, json!({"ok": true, "provider": provider, "source": url, "filter": if free_only { filter } else { "all" }, "count": models.len(), "models": models}))
        }
        Err(e) => json_response(StatusCode::OK, json!({"ok": false, "provider": provider, "source": url, "error": e, "models": []})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_s256_base64url() {
        let v = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(sha256_b64url(v), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn openrouter_free_filter_requires_zero_price_and_context() {
        let payload = json!({"data": [
            {"id": "a/free", "name": "A", "context_length": 200000, "pricing": {"prompt": "0", "completion": "0"}},
            {"id": "b/paid", "name": "B", "context_length": 200000, "pricing": {"prompt": "0.000001", "completion": "0"}},
            {"id": "c/small", "name": "C", "context_length": 8192, "pricing": {"prompt": "0", "completion": "0"}},
            {"id": "d/numzero", "name": "D", "context_length": 300000, "pricing": {"prompt": 0, "completion": 0}}
        ]});
        let out = filter_models("openrouter-free", &payload, &[]);
        let ids: Vec<&str> = out.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, vec!["d/numzero", "a/free"]);
    }

    #[test]
    fn opencode_free_filter_keeps_suffix_and_known() {
        let payload = json!({"data": [
            {"id": "big-pickle"}, {"id": "gpt-5-free"}, {"id": "deepseek-v4-flash-free"},
            {"id": "gpt-5-paid"}, {"id": "some-known"}
        ]});
        let out = filter_models("opencode-free", &payload, &["some-known".to_string()]);
        let ids: Vec<&str> = out.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, vec!["big-pickle", "gpt-5-free", "some-known"]);
    }

    #[test]
    fn minimax_filter_unwraps_providers_envelope() {
        let payload = json!({"providers": [
            {"providerId": "other", "config": {"models": {"x": {}}}},
            {"providerId": "minimax", "config": {"models": {"MiniMax-M3": {"name": "MiniMax M3", "limit": {"context": 200000}}}}}
        ]});
        let out = filter_models("minimax-code", &payload, &[]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["id"], "MiniMax-M3");
        assert_eq!(out[0]["contextLength"], 200000);
    }

    #[test]
    fn cline_bundle_accepts_url_and_percent_encoded_code() {
        let bundle = json!({"accessToken": "acc123", "refreshToken": "ref456", "email": "a@b.c"});
        let encoded = b64url(bundle.to_string().as_bytes());
        let url = format!("https://app.cline.bot/auth?code={encoded}.sigpart");
        assert_eq!(decode_cline_bundle(&url).unwrap()["accessToken"], "acc123");
        let pct = urlencode(&bundle.to_string());
        assert_eq!(decode_cline_bundle(&pct).unwrap()["accessToken"], "acc123");
    }

    #[test]
    fn cline_bundle_decode_reads_access_and_refresh() {
        let bundle = json!({"accessToken": "acc123", "refreshToken": "ref456", "email": "a@b.c"});
        let encoded = b64url(bundle.to_string().as_bytes());
        let decoded = decode_cline_bundle(&encoded).expect("bundle decodes");
        assert_eq!(decoded["accessToken"], "acc123");
        assert_eq!(decoded["refreshToken"], "ref456");
    }
}
