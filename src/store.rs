use crate::catalog::Catalog;
use crate::config::{normalize_chat_url, ComboConfig, Config, ExtraProvider};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GatewayKey {
    pub id: String,
    pub name: String,
    pub key: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub rate_limit_rpm: Option<u32>,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub id: String,
    pub provider: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub auth_type: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub is_active: bool,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub is_custom: bool,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub provider_specific_data: Value,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl Connection {
    pub fn credential(&self) -> &str {
        if !self.api_key.is_empty() {
            &self.api_key
        } else {
            &self.access_token
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct StoreData {
    #[serde(default)]
    pub keys: Vec<GatewayKey>,
    #[serde(default)]
    pub connections: Vec<Connection>,
    #[serde(default)]
    pub combos: HashMap<String, ComboConfig>,
    #[serde(default)]
    pub aliases: HashMap<String, String>,
}

pub struct Store {
    pub data_dir: PathBuf,
    pub data: StoreData,
    pub base: Config,
    pub model_scope: String,
}

pub fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{}", secs)
}

pub fn random_hex(n_bytes: usize) -> String {
    let mut buf = vec![0u8; n_bytes];
    if getrandom::getrandom(&mut buf).is_err() {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for (i, b) in buf.iter_mut().enumerate() {
            *b = ((t >> (i % 16)) & 0xff) as u8;
        }
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn write_probe(dir: &PathBuf) -> bool {
    if dir.as_os_str().is_empty() {
        return false;
    }
    let probe = dir.join(".write-test");
    match std::fs::write(&probe, b"ok") {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

pub fn data_dir_from_env() -> PathBuf {
    if let Ok(d) = std::env::var("ROUTERX_DATA_DIR") {
        let d = d.trim();
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    PathBuf::from("/data")
}


fn target_priority() -> Vec<String> {
    std::env::var("ROUTERX_TARGET_PRIORITY")
        .unwrap_or_else(|_| "kgw/openrouter/free,kc/openrouter/free".to_string())
        .split(",")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn reorder_targets(targets: &mut Vec<String>, priority: &[String]) {
    let mut ordered: Vec<String> = Vec::new();
    for p in priority {
        if let Some(pos) = targets.iter().position(|t| t == p) {
            ordered.push(targets.remove(pos));
        }
    }
    ordered.append(targets);
    *targets = ordered;
}

impl Store {
    pub fn load(base: Config) -> Store {
        let model_scope = std::env::var("ROUTERX_MODEL_SCOPE")
            .unwrap_or_else(|_| "combos".to_string())
            .trim()
            .to_ascii_lowercase();
        let mut dir = data_dir_from_env();
        if std::fs::create_dir_all(&dir).is_err() || !write_probe(&dir) {
            eprintln!(
                "warning: data dir {} is not writable; trying ./routerx-data",
                dir.display()
            );
            let fallback = PathBuf::from("./routerx-data");
            if std::fs::create_dir_all(&fallback).is_ok() && write_probe(&fallback) {
                dir = fallback;
            } else {
                let tmp = std::env::temp_dir().join("routerx-data");
                if std::fs::create_dir_all(&tmp).is_ok() && write_probe(&tmp) {
                    dir = tmp;
                } else {
                    eprintln!("warning: no writable data dir; running with in-memory state only");
                    dir = PathBuf::new();
                }
            }
        }
        let path = dir.join("state.json");
        let mut store = Store {
            data_dir: dir,
            data: StoreData::default(),
            base,
            model_scope,
        };
        if let Ok(text) = std::fs::read_to_string(&path) {
            match serde_json::from_str::<StoreData>(&text) {
                Ok(d) => store.data = d,
                Err(e) => eprintln!("warning: ignoring invalid {}: {e}", path.display()),
            }
        }
        let changed = store.seed_from_base();
        if changed || !path.exists() {
            if let Err(e) = store.save() {
                eprintln!("warning: failed to write state file: {e}");
            }
        }
        println!(
            "store: data_dir={} ({} keys, {} connections, {} combos, model_scope={})",
            store.data_dir.display(),
            store.data.keys.len(),
            store.data.connections.len(),
            store.data.combos.len(),
            store.model_scope
        );
        store
    }

    pub fn memory(base: Config) -> Store {
        let mut store = Store {
            data_dir: PathBuf::from(""),
            data: StoreData::default(),
            base,
            model_scope: "all".to_string(),
        };
        store.data.combos = store.base.combos.clone();
        store
    }

    fn seed_from_base(&mut self) -> bool {
        let mut changed = false;
        if self.data.combos.is_empty() && !self.base.combos.is_empty() {
            self.data.combos = self.base.combos.clone();
            changed = true;
        }
        for (provider, key) in self.base.provider_keys.clone() {
            if provider.is_empty() || key.is_empty() {
                continue;
            }
            if !self.data.connections.iter().any(|c| c.provider == provider && !c.is_custom) {
                self.data.connections.push(Connection {
                    id: format!("env-{provider}"),
                    provider: provider.clone(),
                    name: provider.clone(),
                    auth_type: "apikey".to_string(),
                    is_active: true,
                    api_key: key,
                    status: "active".to_string(),
                    created_at: now_iso(),
                    updated_at: now_iso(),
                    ..Default::default()
                });
                changed = true;
            }
        }
        changed
    }

    pub fn state_path(&self) -> PathBuf {
        self.data_dir.join("state.json")
    }

    pub fn save(&self) -> Result<(), String> {
        if self.data_dir.as_os_str().is_empty() {
            return Ok(());
        }
        let path = self.state_path();
        let tmp = self.data_dir.join("state.json.tmp");
        let json = serde_json::to_string_pretty(&self.data).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, json).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &path).map_err(|e| format!("rename {}: {e}", path.display()))?;
        Ok(())
    }

    pub fn trim_enabled(&self) -> bool {
        self.model_scope != "all" && self.model_scope != "off"
    }

    pub fn custom_providers(&self) -> Vec<&Connection> {
        self.data.connections.iter().filter(|c| c.is_custom).collect()
    }

    pub fn build_runtime(&self) -> (Config, Catalog) {
        let mut cfg = self.base.clone();

        let mut keys: Vec<String> = Vec::new();
        for k in self.base.api_keys.iter() {
            if !keys.contains(k) {
                keys.push(k.clone());
            }
        }
        for k in self.data.keys.iter() {
            if !k.disabled && !k.key.is_empty() && !keys.contains(&k.key) {
                keys.push(k.key.clone());
            }
        }
        cfg.api_keys = keys;

        for c in self.data.connections.iter() {
            if !c.is_active || c.is_custom {
                continue;
            }
            let cred = c.credential();
            if !cred.is_empty() {
                cfg.provider_keys.insert(c.provider.clone(), cred.to_string());
            }
        }

        let mut extras: Vec<ExtraProvider> = self.base.extra_providers.clone();
        for c in self.custom_providers() {
            if !c.is_active {
                continue;
            }
            let raw = c.base_url.clone().unwrap_or_default();
            if raw.trim().is_empty() {
                continue;
            }
            extras.push(ExtraProvider {
                id: c.provider.clone(),
                base_url: normalize_chat_url(&raw),
                models: c.models.clone(),
                static_headers: c.headers.clone(),
                default_api_key: if c.api_key.is_empty() { None } else { Some(c.api_key.clone()) },
                no_auth: c.api_key.is_empty(),
            });
        }
        cfg.extra_providers = extras.clone();

        cfg.combos = self.data.combos.clone();
        let priority = target_priority();
        if !priority.is_empty() {
            for combo in cfg.combos.values_mut() {
                reorder_targets(&mut combo.targets, &priority);
            }
        }
        if cfg.default_combo.is_none() && cfg.combos.contains_key("claude-astra-6.44") {
            cfg.default_combo = Some("claude-astra-6.44".to_string());
        }
        for (k, v) in self.data.aliases.iter() {
            cfg.model_aliases.insert(k.clone(), v.clone());
        }

        let mut cat = Catalog::load(&extras);
        let recommended: Vec<String> = serde_json::from_str(crate::catalog::RECOMMENDED_JSON).unwrap_or_default();
        let recommended_pairs = cat.add_recommended(&recommended);
        if self.trim_enabled() {
            let mut allowed: HashSet<(String, String)> = recommended_pairs.clone();
            for combo in cfg.combos.values() {
                for t in &combo.targets {
                    if let Some((prefix, rest)) = t.split_once('/') {
                        if let Some(pid) = cat.resolve_provider_token(prefix) {
                            allowed.insert((pid, rest.to_string()));
                        }
                    } else if let Some((pid, m)) = cat.find_free_by_model(t).or_else(|| cat.find_in_provider_models(t)) {
                        allowed.insert((pid, m));
                    }
                }
            }
            let mut keep_providers: HashSet<String> = HashSet::new();
            for c in self.data.connections.iter() {
                if !c.is_active {
                    continue;
                }
                if c.is_custom {
                    keep_providers.insert(c.provider.clone());
                }
                for m in &c.models {
                    let t = if m.contains('/') { m.clone() } else { format!("{}/{}", c.provider, m) };
                    for cand in [m.clone(), t] {
                        if let Some((prefix, rest)) = cand.split_once('/') {
                            if let Some(pid) = cat.resolve_provider_token(prefix) {
                                allowed.insert((pid, rest.to_string()));
                            }
                        }
                    }
                }
            }
            cat.trim_to_allowed(&allowed, &keep_providers);
        }
        (cfg, cat)
    }

    /// Merge a 9routerx backup JSON into the store. Returns counts only.
    pub fn import_backup(&mut self, root: &Value, catalog_lookup: &Catalog) -> Value {
        let mut conns = 0usize;
        let mut models = 0usize;
        let mut combos = 0usize;
        let mut keys = 0usize;
        let mut model_map: HashMap<String, Vec<String>> = HashMap::new();

        if let Some(list) = root.get("customModels").and_then(|v| v.as_array()) {
            for m in list {
                let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
                let alias = m.get("providerAlias").and_then(|v| v.as_str()).unwrap_or("").trim();
                if id.is_empty() || alias.is_empty() {
                    continue;
                }
                let pid = catalog_lookup
                    .resolve_provider_token(alias)
                    .unwrap_or_else(|| alias.to_string());
                model_map.entry(pid).or_default().push(id.to_string());
                models += 1;
            }
        }

        if let Some(list) = root.get("providerConnections").and_then(|v| v.as_array()) {
            for c in list {
                if c.get("isActive").and_then(|v| v.as_bool()) == Some(false) {
                    continue;
                }
                let provider = c.get("provider").and_then(|v| v.as_str()).unwrap_or("").trim();
                if provider.is_empty() {
                    continue;
                }
                let mut locked: Vec<String> = Vec::new();
                if let Some(obj) = c.as_object() {
                    for (k, v) in obj {
                        if let Some(rest) = k.strip_prefix("modelLock_") {
                            if !v.is_null() {
                                locked.push(rest.to_string());
                            }
                        }
                    }
                }
                let mut entry_models: Vec<String> = model_map.get(provider).cloned().unwrap_or_default();
                for m in locked {
                    if !entry_models.contains(&m) {
                        entry_models.push(m);
                    }
                }
                let api_key = c.get("apiKey").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let access_token = c.get("accessToken").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let refresh_token = c.get("refreshToken").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let auth_type = c.get("authType").and_then(|v| v.as_str()).unwrap_or("apikey").to_string();
                let ct = c.get("createdAt").and_then(|v| v.as_str()).map(|s| s.to_string()).unwrap_or_else(now_iso);
                let ut = c.get("updatedAt").and_then(|v| v.as_str()).map(|s| s.to_string()).unwrap_or_else(now_iso);
                let existing = self.data.connections.iter_mut().find(|x| x.provider == provider && !x.is_custom);
                if let Some(e) = existing {
                    if !api_key.is_empty() {
                        e.api_key = api_key;
                    }
                    if !access_token.is_empty() {
                        e.access_token = access_token;
                    }
                    if !refresh_token.is_empty() {
                        e.refresh_token = refresh_token;
                    }
                    e.auth_type = auth_type;
                    e.status = "active".to_string();
                    e.is_active = true;
                    for m in entry_models {
                        if !e.models.contains(&m) {
                            e.models.push(m);
                        }
                    }
                    if let Some(exp) = c.get("expiresAt").and_then(|v| v.as_str()) {
                        e.expires_at = Some(exp.to_string());
                    }
                    if let Some(email) = c.get("name").and_then(|v| v.as_str()) {
                        if e.email.is_none() && email.contains('@') {
                            e.email = Some(email.to_string());
                        }
                    }
                    if let Some(psd) = c.get("providerSpecificData") {
                        e.provider_specific_data = psd.clone();
                    }
                    e.updated_at = ut;
                } else {
                    self.data.connections.push(Connection {
                        id: c.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()).unwrap_or_else(|| format!("{provider}-{}", random_hex(4))),
                        provider: provider.to_string(),
                        name: c.get("name").and_then(|v| v.as_str()).map(|s| s.to_string()).unwrap_or_else(|| provider.to_string()),
                        auth_type,
                        api_key,
                        access_token,
                        refresh_token,
                        expires_at: c.get("expiresAt").and_then(|v| v.as_str()).map(|s| s.to_string()),
                        is_active: true,
                        status: "active".to_string(),
                        email: c.get("name").and_then(|v| v.as_str()).filter(|s| s.contains('@')).map(|s| s.to_string()),
                        models: entry_models,
                        is_custom: false,
                        headers: HashMap::new(),
                        provider_specific_data: c.get("providerSpecificData").cloned().unwrap_or(Value::Null),
                        created_at: ct,
                        updated_at: ut,
                        base_url: None,
                    });
                }
                conns += 1;
            }
        }

        if let Some(list) = root.get("combos").and_then(|v| v.as_array()) {
            for c in list {
                let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
                if name.is_empty() {
                    continue;
                }
                let targets: Vec<String> = c
                    .get("models")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default();
                if targets.is_empty() {
                    continue;
                }
                self.data.combos.insert(
                    name.to_string(),
                    ComboConfig { strategy: "fallback".to_string(), targets, hedge_delay_ms: None },
                );
                combos += 1;
            }
        }

        if let Some(list) = root.get("apiKeys").and_then(|v| v.as_array()) {
            for k in list {
                if k.get("isActive").and_then(|v| v.as_bool()) == Some(false) {
                    continue;
                }
                let key = k.get("key").and_then(|v| v.as_str()).unwrap_or("").trim();
                if key.is_empty() || !key.is_ascii() || key.chars().any(|c| c.is_control()) {
                    continue;
                }
                if self.data.keys.iter().any(|x| x.key == key) || self.base.api_keys.iter().any(|x| x == key) {
                    continue;
                }
                self.data.keys.push(GatewayKey {
                    id: format!("key-{}", random_hex(5)),
                    name: k.get("name").and_then(|v| v.as_str()).unwrap_or("imported").to_string(),
                    key: key.to_string(),
                    created_at: now_iso(),
                    rate_limit_rpm: k.get("rateLimitRPM").and_then(|v| v.as_u64()).map(|v| v as u32),
                    disabled: false,
                });
                keys += 1;
            }
        }

        json!({"connections": conns, "customModels": models, "combos": combos, "keys": keys})
    }

    /// Add a custom model to a provider connection if not already present.
    pub fn add_connection_model(&mut self, provider: &str, model: &str) -> bool {
        if let Some(c) = self.data.connections.iter_mut().find(|c| c.provider == provider) {
            if !c.models.iter().any(|m| m == model) {
                c.models.push(model.to_string());
                return true;
            }
        }
        false
    }
}
