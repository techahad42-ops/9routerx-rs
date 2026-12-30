use crate::catalog::Catalog;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ComboConfig {
    #[serde(default = "default_strategy")]
    pub strategy: String,
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default, rename = "hedgeDelayMs", alias = "hedge_delay_ms")]
    pub hedge_delay_ms: Option<u64>,
}

fn default_strategy() -> String {
    "fallback".to_string()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtraProvider {
    pub id: String,
    pub base_url: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub static_headers: HashMap<String, String>,
    #[serde(default)]
    pub default_api_key: Option<String>,
    #[serde(default)]
    pub no_auth: bool,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub api_keys: Vec<String>,
    pub provider_keys: HashMap<String, String>,
    pub combos: HashMap<String, ComboConfig>,
    pub connect_timeout_secs: u64,
    pub request_timeout_secs: u64,
    pub breaker_threshold: u32,
    pub breaker_cooldown_secs: u64,
    pub max_body_bytes: usize,
    pub rate_limit_rpm: u32,
    pub tool_max_chars: usize,
    pub log_requests: bool,
    pub extra_providers: Vec<ExtraProvider>,
    pub default_combo: Option<String>,
    pub model_aliases: HashMap<String, String>,
    pub hedge_delay_ms: u64,
    pub vision_enable: bool,
    pub vision_models: Vec<String>,
    pub vision_timeout_ms: u64,
    pub vision_cache: bool,
    pub vision_capable: Vec<String>,
}

pub const DEFAULT_VISION_MODELS: &[&str] = &[
    "nvidia/thinkingmachines/inkling-2-mini",
    "nvidia/qwen/qwen4-35b-a3b",
    "ovh/Qwen2.5-VL-72B-Instruct",
    "kgw/particle-ai/particle-1:free",
    "kgw/nvidia/nemotron-3.5-super-vl:free",
    "nvidia/nvidia/nemotron-3.5-super-vl-120b-a12b",
];

fn env_flag(name: &str, default: bool) -> bool {
    match env::var(name) {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            !(v == "0" || v == "false" || v == "no" || v == "off")
        }
        Err(_) => default,
    }
}

pub fn env_provider_key_name(provider_id: &str) -> String {
    let mut out = String::new();
    for ch in provider_id.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_uppercase());
        } else {
            out.push('_');
        }
    }
    out.push_str("_API_KEY");
    out
}

fn env_parse<T: std::str::FromStr>(name: &str) -> Option<T> {
    env::var(name).ok().and_then(|v| v.trim().parse::<T>().ok())
}

impl Config {
    pub fn from_env(catalog: &Catalog) -> Self {
        let host = env::var("ROUTERX_HOST")
            .or_else(|_| env::var("HOST"))
            .unwrap_or_else(|_| "127.0.0.1".to_string());
        let port = env_parse("ROUTERX_PORT")
            .or_else(|| env_parse("PORT"))
            .unwrap_or(20128);

        let api_keys = env::var("ROUTERX_API_KEYS")
            .or_else(|_| env::var("API_KEYS"))
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let mut provider_keys: HashMap<String, String> = HashMap::new();
        if let Ok(extra) = env::var("ROUTERX_PROVIDER_KEYS") {
            if let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&extra) {
                for (k, v) in map {
                    provider_keys.insert(k.to_lowercase(), v);
                }
            }
        }
        for id in catalog.providers.keys() {
            let env_name = env_provider_key_name(id);
            if let Ok(v) = env::var(&env_name) {
                let v = v.trim().to_string();
                if !v.is_empty() {
                    provider_keys.insert(id.clone(), v);
                }
            }
        }

        let mut combos: HashMap<String, ComboConfig> = HashMap::new();
        if let Ok(raw) = env::var("ROUTERX_COMBOS") {
            match serde_json::from_str::<HashMap<String, ComboConfig>>(&raw) {
                Ok(map) => combos.extend(map),
                Err(e) => eprintln!("warning: ROUTERX_COMBOS is not valid JSON: {e}"),
            }
        }
        if let Ok(path) = env::var("ROUTERX_COMBOS_FILE") {
            match std::fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|s| serde_json::from_str::<HashMap<String, ComboConfig>>(&s).map_err(|e| e.to_string()))
            {
                Ok(map) => combos.extend(map),
                Err(e) => eprintln!("warning: failed to load combos from {path}: {e}"),
            }
        }

        let mut extra_providers: Vec<ExtraProvider> = env::var("ROUTERX_EXTRA_PROVIDERS")
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<ExtraProvider>>(&raw).ok())
            .unwrap_or_default();
        extra_providers.extend(parse_upstream_env());

        let mut model_aliases: HashMap<String, String> = HashMap::new();
        for var in ["ROUTERX_MODEL_ALIASES", "MODEL_ALIASES"] {
            if let Ok(raw) = env::var(var) {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed.starts_with('{') {
                    if let Ok(map) = serde_json::from_str::<HashMap<String, String>>(trimmed) {
                        for (k, v) in map {
                            model_aliases.insert(k.trim().to_string(), v.trim().to_string());
                        }
                    }
                } else {
                    for pair in trimmed.split(',') {
                        if let Some((k, v)) = pair.split_once('=') {
                            let k = k.trim();
                            let v = v.trim();
                            if !k.is_empty() && !v.is_empty() {
                                model_aliases.insert(k.to_string(), v.to_string());
                            }
                        }
                    }
                }
            }
        }

        let mut vision_models: Vec<String> = Vec::new();
        if let Ok(primary) = env::var("ROUTERX_VISION_MODEL") {
            let primary = primary.trim();
            if !primary.is_empty() {
                vision_models.push(primary.to_string());
            }
        }
        if let Ok(fallbacks) = env::var("ROUTERX_VISION_FALLBACKS") {
            for t in fallbacks.split(',') {
                let t = t.trim();
                if !t.is_empty() && !vision_models.iter().any(|v| v == t) {
                    vision_models.push(t.to_string());
                }
            }
        }
        if vision_models.is_empty() {
            vision_models = DEFAULT_VISION_MODELS.iter().map(|s| s.to_string()).collect();
        }
        let vision_capable: Vec<String> = env::var("ROUTERX_VISION_CAPABLE_MODELS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let default_combo = env::var("ROUTERX_DEFAULT_COMBO")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                if combos.contains_key("default") {
                    Some("default".to_string())
                } else {
                    None
                }
            });

        Config {
            host,
            port,
            api_keys,
            provider_keys,
            combos,
            connect_timeout_secs: env_parse("ROUTERX_CONNECT_TIMEOUT").unwrap_or(5),
            request_timeout_secs: env_parse("ROUTERX_TIMEOUT").unwrap_or(600),
            breaker_threshold: env_parse("ROUTERX_BREAKER_THRESHOLD").unwrap_or(3),
            breaker_cooldown_secs: env_parse("ROUTERX_BREAKER_COOLDOWN").unwrap_or(30),
            max_body_bytes: env_parse("ROUTERX_MAX_BODY_BYTES").unwrap_or(32 * 1024 * 1024),
            rate_limit_rpm: env_parse("ROUTERX_RATE_LIMIT_RPM").unwrap_or(0),
            tool_max_chars: env_parse("ROUTERX_TOOL_MAX_CHARS").unwrap_or(0),
            log_requests: env::var("ROUTERX_LOG")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false),
            extra_providers,
            default_combo,
            model_aliases,
            hedge_delay_ms: env_parse("ROUTERX_HEDGE_DELAY_MS").unwrap_or(300),
            vision_enable: env_flag("ROUTERX_VISION_ENABLE", true),
            vision_models,
            vision_timeout_ms: env_parse("ROUTERX_VISION_TIMEOUT_MS").unwrap_or(30_000),
            vision_cache: env_flag("ROUTERX_VISION_CACHE", true),
            vision_capable,
        }
    }
}

pub fn normalize_chat_url(url: &str) -> String {
    let u = url.trim().trim_end_matches('/');
    if u.ends_with("/chat/completions") {
        u.to_string()
    } else {
        format!("{u}/chat/completions")
    }
}

fn upstream_from_value(idx: usize, v: &serde_json::Value) -> Option<ExtraProvider> {
    let obj = v.as_object()?;
    let str_of = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|k| obj.get(*k).and_then(|x| x.as_str()))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let url = str_of(&["url", "baseUrl", "base_url", "endpoint"])?;
    let id = str_of(&["id", "name", "label"]).unwrap_or_else(|| format!("upstream{}", idx + 1));
    let key = str_of(&["key", "apiKey", "api_key", "defaultApiKey", "token"]);
    let models: Vec<String> = obj
        .get("models")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let mut static_headers: HashMap<String, String> = HashMap::new();
    if let Some(h) = obj
        .get("headers")
        .or_else(|| obj.get("staticHeaders"))
        .and_then(|h| h.as_object())
    {
        for (k, v) in h {
            if let Some(s) = v.as_str() {
                static_headers.insert(k.clone(), s.to_string());
            }
        }
    }
    let no_auth = obj
        .get("noAuth")
        .or_else(|| obj.get("no_auth"))
        .and_then(|x| x.as_bool())
        .unwrap_or(key.is_none());
    Some(ExtraProvider {
        id,
        base_url: normalize_chat_url(&url),
        models,
        static_headers,
        default_api_key: key,
        no_auth,
    })
}

fn parse_upstream_env() -> Vec<ExtraProvider> {
    let mut out: Vec<ExtraProvider> = Vec::new();
    for var in ["ROUTERX_UPSTREAMS", "UPSTREAMS"] {
        if let Ok(raw) = env::var(var) {
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            match serde_json::from_str::<serde_json::Value>(raw) {
                Ok(serde_json::Value::Array(items)) => {
                    for (i, item) in items.iter().enumerate() {
                        if let Some(p) = upstream_from_value(i, item) {
                            out.push(p);
                        }
                    }
                }
                Ok(serde_json::Value::Object(map)) => {
                    let mut i = 0;
                    for (name, item) in map {
                        let mut item = item.clone();
                        if let Some(obj) = item.as_object_mut() {
                            if !obj.contains_key("id")
                                && !obj.contains_key("name")
                                && !obj.contains_key("baseUrl")
                                && !obj.contains_key("url")
                            {
                                // Map shape {"live": {"url": ..., "key": ...}}
                            } else if !obj.contains_key("name") && !obj.contains_key("id") {
                                obj.insert("name".into(), serde_json::Value::String(name));
                            }
                        }
                        if let Some(p) = upstream_from_value(i, &item) {
                            out.push(p);
                        }
                        i += 1;
                    }
                }
                _ => eprintln!("warning: {var} is not valid JSON"),
            }
        }
    }
    // UPSTREAM_1_URL / UPSTREAM_1_KEY / UPSTREAM_1_MODELS / UPSTREAM_1_NAME
    for n in 1..=32 {
        let url = match env::var(format!("UPSTREAM_{n}_URL")) {
            Ok(u) if !u.trim().is_empty() => u,
            _ => continue,
        };
        let key = env::var(format!("UPSTREAM_{n}_KEY"))
            .ok()
            .filter(|s| !s.trim().is_empty());
        let models: Vec<String> = env::var(format!("UPSTREAM_{n}_MODELS"))
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let name = env::var(format!("UPSTREAM_{n}_NAME"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("upstream{n}"));
        let no_auth = key.is_none();
        out.push(ExtraProvider {
            id: name,
            base_url: normalize_chat_url(&url),
            models,
            static_headers: HashMap::new(),
            default_api_key: key,
            no_auth,
        });
    }
    out
}

#[derive(Debug, Default)]
pub struct BackupData {
    pub provider_keys: HashMap<String, String>,
    pub gateway_keys: Vec<String>,
    pub combos: HashMap<String, ComboConfig>,
    pub models: HashMap<String, Vec<String>>,
    pub connection_count: usize,
    pub model_count: usize,
}

impl Config {
    pub fn apply_backup(&mut self, backup: BackupData) {
        for (k, v) in backup.provider_keys {
            self.provider_keys.entry(k).or_insert(v);
        }
        if self.api_keys.is_empty() {
            self.api_keys.extend(backup.gateway_keys);
        }
        for (k, v) in backup.combos {
            self.combos.entry(k).or_insert(v);
        }
        if self.default_combo.is_none() && self.combos.contains_key("default") {
            self.default_combo = Some("default".to_string());
        }
    }
}

/// Import a 9routerx backup export (provider connections, combos, custom
/// models and the local gateway API key). Credentials stay in memory only.
pub fn load_backup(path: &str, catalog: &Catalog) -> Result<BackupData, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read backup: {e}"))?;
    let root: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("invalid backup JSON: {e}"))?;
    let mut data = BackupData::default();

    if let Some(conns) = root.get("providerConnections").and_then(|v| v.as_array()) {
        for c in conns {
            if c.get("isActive").and_then(|v| v.as_bool()) == Some(false) {
                continue;
            }
            let provider = c.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim();
            if provider.is_empty() {
                continue;
            }
            if let Some(token) = ["apiKey", "accessToken", "authToken"]
                .iter()
                .find_map(|f| c.get(*f).and_then(|v| v.as_str()))
                .filter(|s| !s.is_empty())
            {
                data.provider_keys.insert(provider.to_string(), token.to_string());
            }
            data.connection_count += 1;
        }
    }

    if let Some(keys) = root.get("apiKeys").and_then(|v| v.as_array()) {
        for k in keys {
            if k.get("isActive").and_then(|v| v.as_bool()) == Some(false) {
                continue;
            }
            if let Some(key) = k.get("key").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                data.gateway_keys.push(key.to_string());
            }
        }
    }

    if let Some(combos) = root.get("combos").and_then(|v| v.as_array()) {
        for c in combos {
            let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
            if name.is_empty() {
                continue;
            }
            let targets: Vec<String> = c
                .get("models")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            if targets.is_empty() {
                continue;
            }
            data.combos.insert(
                name.to_string(),
                ComboConfig {
                    strategy: "fallback".to_string(),
                    targets,
                    hedge_delay_ms: None,
                },
            );
        }
    }

    if let Some(models) = root.get("customModels").and_then(|v| v.as_array()) {
        for m in models {
            let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
            let alias = m.get("providerAlias").and_then(|v| v.as_str()).unwrap_or("").trim();
            if id.is_empty() || alias.is_empty() {
                continue;
            }
            let pid = catalog
                .resolve_provider_token(alias)
                .unwrap_or_else(|| alias.to_string());
            data.models.entry(pid).or_default().push(id.to_string());
            data.model_count += 1;
        }
    }

    Ok(data)
}
