use crate::admin::{parse_iso_secs, require_admin};
use crate::http_util::{json_response, openai_error};
use crate::state::AppState;
use crate::store::{now_iso, random_hex, Connection};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::Json;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn random_b64url(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    if getrandom::getrandom(&mut buf).is_err() {
        let t = now_secs();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = ((t >> (i % 8)) & 0xff) as u8;
        }
    }
    b64url(&buf)
}

fn uuid_v4() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::getrandom(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

fn guard(st: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    require_admin(st, headers)
}

pub fn supported() -> Vec<Value> {
    vec![
        json!({"id": "kilocode", "label": "KiloCode", "flow": "device", "note": "Device-code login (POST api.kilo.ai device-auth codes, poll until approved)."}),
        json!({"id": "codebuddy-intl", "label": "CodeBuddy (intl)", "flow": "device", "note": "CodeBuddy plugin state + token polling (www.codebuddy.ai)."}),
        json!({"id": "nous", "label": "Nous Research", "flow": "device", "note": "OAuth device grant on portal.nousresearch.com, then mints an agent API key."}),
        json!({"id": "freebuff", "label": "Freebuff", "flow": "device", "note": "Auth-code link flow (freebuff.com/login?auth_code=...), polled for an auth token."}),
        json!({"id": "cline", "label": "Cline", "flow": "auth_code", "note": "PKCE authorization_code flow: open authorize URL and paste the returned bundle/code."}),
        json!({"id": "clinepass", "label": "ClinePass", "flow": "auth_code", "note": "Same Cline authorize/token endpoints as Cline."}),
    ]
}

pub async fn providers(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = guard(&st, &headers) {
        return resp;
    }
    let conns = st.store.lock().unwrap().data.connections.clone();
    let now = now_secs();
    let list: Vec<Value> = supported()
        .into_iter()
        .map(|mut spec| {
            let id = spec["id"].as_str().unwrap_or("").to_string();
            let conn = conns.iter().find(|c| c.provider == id && !c.is_custom);
            let (connected, status, email, expires_at, models) = match conn {
                Some(c) => {
                    let expired = c
                        .expires_at
                        .as_deref()
                        .and_then(parse_iso_secs)
                        .map(|e| e > 0 && e < now)
                        .unwrap_or(false);
                    let status = if !c.is_active {
                        "disabled"
                    } else if expired {
                        "expired"
                    } else if c.credential().is_empty() {
                        "missing_token"
                    } else {
                        "active"
                    };
                    (true, status.to_string(), c.email.clone(), c.expires_at.clone(), c.models.clone())
                }
                None => (false, "disconnected".to_string(), None, None, Vec::new()),
            };
            spec["connected"] = json!(connected && status != "disconnected");
            spec["status"] = json!(status);
            spec["email"] = json!(email);
            spec["expiresAt"] = json!(expires_at);
            spec["modelCount"] = json!(models.len());
            spec
        })
        .collect();
    json_response(StatusCode::OK, json!({"providers": list}))
}

async fn post_json(client: &reqwest::Client, url: &str, body: &Value, headers: &[(&str, &str)]) -> Result<(u16, Value), String> {
    let mut req = client.post(url).json(body).timeout(std::time::Duration::from_secs(15));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let v = serde_json::from_str(&text).unwrap_or(json!({"_raw": text.chars().take(300).collect::<String>()}));
    Ok((status, v))
}

async fn post_form(client: &reqwest::Client, url: &str, form: &[(&str, &str)], headers: &[(&str, &str)]) -> Result<(u16, Value), String> {
    let mut req = client.post(url).form(form).timeout(std::time::Duration::from_secs(15));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let v = serde_json::from_str(&text).unwrap_or(json!({"_raw": text.chars().take(300).collect::<String>()}));
    Ok((status, v))
}

async fn get_json(client: &reqwest::Client, url: &str, headers: &[(&str, &str)]) -> Result<(u16, Value), String> {
    let mut req = client.get(url).timeout(std::time::Duration::from_secs(15));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let v = serde_json::from_str(&text).unwrap_or(json!({"_raw": text.chars().take(300).collect::<String>()}));
    Ok((status, v))
}

fn s(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(x) = v.get(*k).and_then(|x| x.as_str()) {
            if !x.trim().is_empty() {
                return x.trim().to_string();
            }
        }
    }
    String::new()
}

pub async fn start(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(resp) = guard(&st, &headers) {
        return resp;
    }
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
    match provider.as_str() {
        "kilocode" => {
            match post_json(&st.client, "https://api.kilo.ai/api/device-auth/codes", &json!({}), &[]).await {
                Ok((200, data)) => {
                    let code = s(&data, &["code"]);
                    let url = s(&data, &["verificationUrl", "verification_url"]);
                    if code.is_empty() {
                        return json_response(StatusCode::OK, json!({"ok": false, "error": "kilocode device auth response missing code"}));
                    }
                    json_response(StatusCode::OK, json!({
                        "ok": true, "provider": "kilocode", "flow": "device",
                        "deviceCode": code, "userCode": code, "verificationUri": url,
                        "interval": 3, "expiresIn": 300,
                        "instructions": "Open the verification link and approve the device."
                    }))
                }
                Ok((status, _)) => json_response(StatusCode::OK, json!({"ok": false, "error": format!("kilocode device auth failed: HTTP {status}")})),
                Err(e) => json_response(StatusCode::OK, json!({"ok": false, "error": e})),
            }
        }
        "codebuddy-intl" => {
            let hdrs = [
                ("User-Agent", "CLI/2.175.0 CodeBuddy/2.175.0"),
                ("X-Requested-With", "XMLHttpRequest"),
                ("X-Domain", "www.codebuddy.ai"),
                ("X-No-Authorization", "true"),
                ("X-No-User-Id", "true"),
                ("X-Product", "SaaS"),
            ];
            match post_json(&st.client, "https://www.codebuddy.ai/v2/plugin/auth/state?platform=ide", &json!({}), &hdrs).await {
                Ok((200, data)) => {
                    let inner = data.get("data").cloned().unwrap_or(Value::Null);
                    let state = s(&inner, &["state"]);
                    let auth_url = s(&inner, &["authUrl", "auth_url"]);
                    if state.is_empty() || auth_url.is_empty() {
                        return json_response(StatusCode::OK, json!({"ok": false, "error": format!("codebuddy state error: {}", s(&data, &["msg"]))}));
                    }
                    json_response(StatusCode::OK, json!({
                        "ok": true, "provider": "codebuddy-intl", "flow": "device",
                        "deviceCode": state, "userCode": "", "verificationUri": auth_url,
                        "interval": 5, "expiresIn": 600,
                        "instructions": "Open the link and sign in with your CodeBuddy account."
                    }))
                }
                Ok((status, _)) => json_response(StatusCode::OK, json!({"ok": false, "error": format!("codebuddy state request failed: HTTP {status}")})),
                Err(e) => json_response(StatusCode::OK, json!({"ok": false, "error": e})),
            }
        }
        "nous" => {
            let form = [
                ("client_id", "hermes-cli"),
                ("scope", "inference:invoke inference:mint_agent_key"),
            ];
            match post_form(&st.client, "https://portal.nousresearch.com/api/oauth/device/code", &form, &[]).await {
                Ok((200, data)) => {
                    let device_code = s(&data, &["device_code"]);
                    let user_code = s(&data, &["user_code"]);
                    let mut uri = s(&data, &["verification_uri_complete"]);
                    if uri.is_empty() {
                        uri = s(&data, &["verification_uri", "verification_url"]);
                    }
                    if device_code.is_empty() || user_code.is_empty() || uri.is_empty() {
                        return json_response(StatusCode::OK, json!({"ok": false, "error": "nous device code response unusable"}));
                    }
                    json_response(StatusCode::OK, json!({
                        "ok": true, "provider": "nous", "flow": "device",
                        "deviceCode": device_code, "userCode": user_code, "verificationUri": uri,
                        "interval": data.get("interval").and_then(|v| v.as_u64()).unwrap_or(5),
                        "expiresIn": data.get("expires_in").and_then(|v| v.as_u64()).unwrap_or(900),
                        "instructions": "Open the link and confirm the code shown."
                    }))
                }
                Ok((status, data)) => json_response(StatusCode::OK, json!({"ok": false, "error": format!("nous device code failed: HTTP {status} {}", s(&data, &["error_description", "error", "message"]))})),
                Err(e) => json_response(StatusCode::OK, json!({"ok": false, "error": e})),
            }
        }
        "freebuff" => {
            let auth_code = random_b64url(16);
            let mut hasher = Sha256::new();
            hasher.update(auth_code.as_bytes());
            let fingerprint_hash: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
            let mut fingerprint_id = uuid_v4();
            let mut login_url = format!("https://freebuff.com/login?auth_code={auth_code}");
            let mut expires_at_ms: i64 = ((now_secs() + 3600) * 1000) as i64;
            let hdrs = [
                ("Content-Type", "application/json"),
                ("User-Agent", "codebuff-cli/0.0.138"),
            ];
            if let Ok((200, data)) = post_json(
                &st.client,
                "https://freebuff.com/api/auth/cli/code",
                &json!({"fingerprintId": fingerprint_id, "fingerprintHash": fingerprint_hash}),
                &hdrs,
            )
            .await
            {
                if let Some(v) = data.get("fingerprintId").and_then(|v| v.as_str()) {
                    if !v.is_empty() {
                        fingerprint_id = v.to_string();
                    }
                }
                if let Some(v) = data.get("loginUrl").and_then(|v| v.as_str()) {
                    if !v.is_empty() {
                        login_url = v.to_string();
                    }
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
            json_response(StatusCode::OK, json!({
                "ok": true, "provider": "freebuff", "flow": "device",
                "deviceCode": fingerprint_id, "userCode": "", "verificationUri": login_url,
                "interval": 3, "expiresIn": 3600,
                "session": {"fingerprintId": fingerprint_id, "fingerprintHash": fingerprint_hash, "expiresAt": expires_at_ms},
                "instructions": "Open the link, sign in, then keep this dialog open while it polls."
            }))
        }
        "cline" | "clinepass" => {
            let verifier = random_b64url(48);
            let mut hasher = Sha256::new();
            hasher.update(verifier.as_bytes());
            let challenge = b64url(&hasher.finalize());
            let state_val = random_b64url(24);
            let redirect = body
                .get("redirectUri")
                .and_then(|v| v.as_str())
                .unwrap_or("https://9routerx-production.up.railway.app/ui")
                .to_string();
            let auth_url = format!(
                "https://api.cline.bot/api/v1/auth/authorize?client_type=extension&callback_url={}&redirect_uri={}",
                urlencode(&redirect),
                urlencode(&redirect)
            );
            st.oauth_pending.lock().unwrap().insert(
                format!("cline:{state_val}"),
                json!({"provider": provider, "verifier": verifier, "redirectUri": redirect}),
            );
            json_response(StatusCode::OK, json!({
                "ok": true, "provider": provider, "flow": "auth_code",
                "authUrl": auth_url, "state": state_val,
                "codeVerifier": verifier, "codeChallenge": challenge, "redirectUri": redirect,
                "instructions": "Sign in, then paste the code (or the token bundle) returned by Cline below."
            }))
        }
        _ => json_response(StatusCode::OK, json!({"ok": false, "error": format!("unsupported oauth provider '{provider}'")})),
    }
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

fn save_connection(
    st: &AppState,
    provider: &str,
    api_key: Option<String>,
    access: &str,
    refresh: &str,
    email: Option<String>,
    expires_in: Option<u64>,
    psd: Value,
) -> Result<String, String> {
    let id = {
        let mut s = st.store.lock().unwrap();
        let now = now_secs();
        let exp = expires_in.filter(|v| *v > 0).map(|v| (now + v).to_string());
        let key_value = api_key.clone().unwrap_or_else(|| access.to_string());
        let id = if let Some(c) = s.data.connections.iter_mut().find(|c| c.provider == provider && !c.is_custom) {
            c.auth_type = "oauth".to_string();
            c.api_key = key_value;
            c.access_token = access.to_string();
            if !refresh.is_empty() {
                c.refresh_token = refresh.to_string();
            }
            c.expires_at = exp;
            c.is_active = true;
            c.status = "active".to_string();
            if email.is_some() {
                c.email = email;
            }
            if !psd.is_null() {
                c.provider_specific_data = psd;
            }
            c.updated_at = now_iso();
            c.id.clone()
        } else {
            let id = format!("{provider}-{}", random_hex(6));
            s.data.connections.push(Connection {
                id: id.clone(),
                provider: provider.to_string(),
                name: email.clone().unwrap_or_else(|| provider.to_string()),
                auth_type: "oauth".to_string(),
                api_key: key_value,
                access_token: access.to_string(),
                refresh_token: refresh.to_string(),
                expires_at: exp,
                is_active: true,
                status: "active".to_string(),
                email,
                provider_specific_data: psd,
                created_at: now_iso(),
                updated_at: now_iso(),
                ..Default::default()
            });
            id
        };
        s.save()?;
        id
    };
    st.rebuild();
    Ok(id)
}

pub async fn poll(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(resp) = guard(&st, &headers) {
        return resp;
    }
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
    let code = body.get("deviceCode").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if code.is_empty() {
        return openai_error(StatusCode::BAD_REQUEST, "deviceCode is required", "invalid_request_error", "bad_request");
    }
    match provider.as_str() {
        "kilocode" => {
            match get_json(&st.client, &format!("https://api.kilo.ai/api/device-auth/codes/{}", urlencode(&code)), &[]).await {
                Ok((202, _)) => json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider, "message": "waiting for approval"})),
                Ok((403, _)) => json_response(StatusCode::OK, json!({"ok": false, "status": "denied", "error": "authorization denied"})),
                Ok((410, _)) => json_response(StatusCode::OK, json!({"ok": false, "status": "expired", "error": "device code expired"})),
                Ok((200, data)) => {
                    if s(&data, &["status"]) != "approved" || s(&data, &["token"]).is_empty() {
                        return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider}));
                    }
                    let token = s(&data, &["token"]);
                    let email = s(&data, &["userEmail"]);
                    let mut psd = json!({"authMethod": "device"});
                    if let Ok((200, profile)) = get_json(
                        &st.client,
                        "https://api.kilo.ai/api/profile",
                        &[("Authorization", &format!("Bearer {token}"))],
                    )
                    .await
                    {
                        if let Some(orgs) = profile.get("organizations").and_then(|v| v.as_array()) {
                            if let Some(org) = orgs.first() {
                                if let Some(id) = org.get("id").and_then(|v| v.as_str()) {
                                    psd["orgId"] = json!(id);
                                }
                            }
                        }
                    }
                    match save_connection(&st, "kilocode", None, &token, "", if email.is_empty() { None } else { Some(email) }, None, psd) {
                        Ok(id) => json_response(StatusCode::OK, json!({"ok": true, "status": "authorized", "provider": "kilocode", "id": id})),
                        Err(e) => json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": e})),
                    }
                }
                Ok((status, _)) => json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": format!("poll failed: HTTP {status}")})),
                Err(e) => json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": e})),
            }
        }
        "codebuddy-intl" => {
            let hdrs = [
                ("User-Agent", "CLI/2.175.0 CodeBuddy/2.175.0"),
                ("X-Requested-With", "XMLHttpRequest"),
                ("X-Domain", "www.codebuddy.ai"),
                ("X-No-Authorization", "true"),
                ("X-No-User-Id", "true"),
                ("X-No-Enterprise-Id", "true"),
                ("X-No-Department-Info", "true"),
                ("X-Product", "SaaS"),
            ];
            match get_json(&st.client, &format!("https://www.codebuddy.ai/v2/plugin/auth/token?state={}", urlencode(&code)), &hdrs).await {
                Ok((200, data)) => {
                    let code_field = data.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
                    let inner = data.get("data").cloned().unwrap_or(Value::Null);
                    if code_field == 0 && !s(&inner, &["accessToken"]).is_empty() {
                        let access = s(&inner, &["accessToken"]);
                        let refresh = s(&inner, &["refreshToken"]);
                        let expires_in = inner.get("expiresIn").and_then(|v| v.as_u64());
                        match save_connection(&st, "codebuddy-intl", None, &access, &refresh, None, expires_in, json!({"authMethod": "device"})) {
                            Ok(id) => json_response(StatusCode::OK, json!({"ok": true, "status": "authorized", "provider": "codebuddy-intl", "id": id})),
                            Err(e) => json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": e})),
                        }
                    } else if code_field == 11217 {
                        json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider, "message": "waiting for login"}))
                    } else {
                        json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": s(&data, &["msg", "error"])}))
                    }
                }
                Ok((status, _)) => json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "message": format!("HTTP {status}")})),
                Err(e) => json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": e})),
            }
        }
        "nous" => {
            let form = [
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", "hermes-cli"),
                ("device_code", code.as_str()),
            ];
            match post_form(&st.client, "https://portal.nousresearch.com/api/oauth/token", &form, &[]).await {
                Ok((status, data)) => {
                    let err = s(&data, &["error"]);
                    if err == "authorization_pending" || err == "slow_down" {
                        return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider}));
                    }
                    if !err.is_empty() {
                        return json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": format!("{err}: {}", s(&data, &["error_description"]))}));
                    }
                    if !(200..300).contains(&status) {
                        return json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": format!("token endpoint HTTP {status}")}));
                    }
                    let access = s(&data, &["access_token"]);
                    let refresh = s(&data, &["refresh_token"]);
                    if access.is_empty() {
                        return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider}));
                    }
                    let expires_in = data.get("expires_in").and_then(|v| v.as_u64());
                    let mut api_key = access.clone();
                    let mut psd = json!({"authMethod": "device", "inferenceBaseUrl": "https://inference-api.nousresearch.com/v1"});
                    if let Ok((stcode, keydata)) = post_json(
                        &st.client,
                        "https://portal.nousresearch.com/api/oauth/agent-key",
                        &json!({"min_ttl_seconds": 7200}),
                        &[("Authorization", &format!("Bearer {access}"))],
                    )
                    .await
                    {
                        if (200..300).contains(&stcode) {
                            if let Some(k) = keydata.get("api_key").and_then(|v| v.as_str()) {
                                if !k.is_empty() {
                                    api_key = k.to_string();
                                    psd["agentKeyId"] = json!(s(&keydata, &["key_id"]));
                                }
                            }
                        }
                    }
                    match save_connection(&st, "nous", Some(api_key), &access, &refresh, None, expires_in, psd) {
                        Ok(id) => json_response(StatusCode::OK, json!({"ok": true, "status": "authorized", "provider": "nous", "id": id})),
                        Err(e) => json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": e})),
                    }
                }
                Err(e) => json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": e})),
            }
        }
        "freebuff" => {
            let (fp_hash, expires_at) = {
                let map = st.oauth_pending.lock().unwrap();
                let sess = map.get(&format!("freebuff:{code}")).cloned().unwrap_or(Value::Null);
                (
                    sess.get("fingerprintHash").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    sess.get("expiresAt").and_then(|v| v.as_i64()).unwrap_or(((now_secs() + 3600) * 1000) as i64),
                )
            };
            if fp_hash.is_empty() {
                return json_response(StatusCode::OK, json!({"ok": false, "status": "expired", "error": "unknown or expired freebuff session"}));
            }
            let url = format!(
                "https://freebuff.com/api/auth/cli/status?fingerprintId={}&fingerprintHash={}&expiresAt={}",
                urlencode(&code),
                fp_hash,
                expires_at
            );
            match get_json(&st.client, &url, &[("User-Agent", "codebuff-cli/0.0.138")]).await {
                Ok((204, _)) | Ok((401, _)) => json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider})),
                Ok((404, _)) | Ok((410, _)) => json_response(StatusCode::OK, json!({"ok": false, "status": "expired", "error": "session expired"})),
                Ok((200, data)) => {
                    let user = data.get("user").cloned().unwrap_or(Value::Null);
                    let mut token = s(&data, &["authToken", "auth_token", "accessToken", "access_token", "token", "apiKey"]);
                    if token.is_empty() {
                        token = s(&user, &["authToken", "auth_token", "accessToken", "access_token", "token", "apiKey"]);
                    }
                    if token.is_empty() {
                        return json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "provider": provider}));
                    }
                    let email = {
                        let e = s(&data, &["email"]);
                        if e.is_empty() { s(&user, &["email"]) } else { e }
                    };
                    let user_id = s(&user, &["id"]);
                    let psd = json!({"authMethod": "device_code", "fingerprintId": code, "userId": user_id});
                    match save_connection(&st, "freebuff", None, &token, "", if email.is_empty() { None } else { Some(email) }, None, psd) {
                        Ok(id) => json_response(StatusCode::OK, json!({"ok": true, "status": "authorized", "provider": "freebuff", "id": id})),
                        Err(e) => json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": e})),
                    }
                }
                Ok((status, _)) => json_response(StatusCode::OK, json!({"ok": true, "status": "pending", "message": format!("HTTP {status}")})),
                Err(e) => json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": e})),
            }
        }
        _ => json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": format!("unsupported poll provider '{provider}'")})),
    }
}

fn decode_b64_any(input: &str) -> Option<Vec<u8>> {
    let t = input.trim();
    if let Ok(v) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(t) {
        return Some(v);
    }
    if let Ok(v) = base64::engine::general_purpose::STANDARD_NO_PAD.decode(t) {
        return Some(v);
    }
    if let Ok(v) = base64::engine::general_purpose::URL_SAFE.decode(t) {
        return Some(v);
    }
    base64::engine::general_purpose::STANDARD.decode(t).ok()
}

fn decode_cline_bundle(code: &str) -> Option<Value> {
    let trimmed = code.trim();
    let mut s = trimmed.to_string();
    if let Some(i) = trimmed.find('}') {
        if let Some(raw) = decode_b64_any(&trimmed[..=i]) {
            s = String::from_utf8_lossy(&raw).to_string();
        }
    }
    let bytes = decode_b64_any(&s)?;
    let text = String::from_utf8_lossy(&bytes).to_string();
    let end = text.rfind('}')?;
    serde_json::from_str::<Value>(&text[..=end]).ok()
}

pub async fn complete(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(resp) = guard(&st, &headers) {
        return resp;
    }
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
    let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if code.is_empty() {
        return openai_error(StatusCode::BAD_REQUEST, "code is required", "invalid_request_error", "bad_request");
    }
    if provider != "cline" && provider != "clinepass" {
        return json_response(StatusCode::OK, json!({"ok": false, "error": format!("complete flow not supported for '{provider}'")}));
    }
    if let Some(bundle) = decode_cline_bundle(&code) {
        let access = s(&bundle, &["accessToken", "access_token"]);
        if !access.is_empty() {
            let refresh = s(&bundle, &["refreshToken", "refresh_token"]);
            let email = s(&bundle, &["email"]);
            let first = s(&bundle, &["firstName"]);
            let last = s(&bundle, &["lastName"]);
            let mut psd = json!({"authMethod": "authorization_code", "firstName": first, "lastName": last});
            if let Some(exp) = bundle.get("expiresAt").and_then(|v| v.as_str()) {
                psd["expiresAt"] = json!(exp);
            }
            match save_connection(&st, &provider, None, &access, &refresh, if email.is_empty() { None } else { Some(email) }, None, psd) {
                Ok(id) => return json_response(StatusCode::OK, json!({"ok": true, "status": "authorized", "provider": provider, "id": id})),
                Err(e) => return json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": e})),
            }
        }
    }
    let state_val = body.get("state").and_then(|v| v.as_str()).unwrap_or("");
    let (verifier, redirect) = {
        let map = st.oauth_pending.lock().unwrap();
        let sess = map.get(&format!("cline:{state_val}")).cloned().unwrap_or(Value::Null);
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
        return json_response(StatusCode::OK, json!({"ok": false, "error": "missing codeVerifier/state: start the Cline login from the dashboard first"}));
    }
    let payload = json!({
        "code": code,
        "code_verifier": verifier,
        "redirect_uri": redirect,
        "grant_type": "authorization_code",
        "client_type": "extension",
    });
    match post_json(&st.client, "https://api.cline.bot/api/v1/auth/token", &payload, &[]).await {
        Ok((200, data)) => {
            let inner = data.get("data").cloned().unwrap_or(Value::Null);
            let mut access = s(&inner, &["accessToken"]);
            if access.is_empty() {
                access = s(&data, &["accessToken"]);
            }
            let mut refresh = s(&inner, &["refreshToken"]);
            if refresh.is_empty() {
                refresh = s(&data, &["refreshToken"]);
            }
            if access.is_empty() {
                return json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": "token response missing accessToken"}));
            }
            match save_connection(&st, &provider, None, &access, &refresh, None, None, json!({"authMethod": "authorization_code"})) {
                Ok(id) => json_response(StatusCode::OK, json!({"ok": true, "status": "authorized", "provider": provider, "id": id})),
                Err(e) => json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": e})),
            }
        }
        Ok((status, _)) => json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": format!("Cline token exchange failed: HTTP {status}")})),
        Err(e) => json_response(StatusCode::OK, json!({"ok": false, "status": "error", "error": e})),
    }
}
