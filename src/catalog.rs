use crate::config::ExtraProvider;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub const PROVIDERS_JSON: &str = include_str!("../catalog/providers.json");
pub const ALIASES_JSON: &str = include_str!("../catalog/aliases.json");
pub const FREE_MODELS_JSON: &str = include_str!("../catalog/free_models.json");
pub const PROVIDER_MODELS_JSON: &str = include_str!("../catalog/provider_models.json");
pub const CUSTOM_MODELS_JSON: &str = include_str!("../catalog/custom_models.json");
pub const RECOMMENDED_JSON: &str = include_str!("../catalog/recommended_models.json");

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Provider {
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub auth_header: Option<String>,
    #[serde(default)]
    pub auth_scheme: Option<String>,
    #[serde(default)]
    pub default_api_key: Option<String>,
    #[serde(default)]
    pub no_auth: bool,
    #[serde(default)]
    pub auth_optional: bool,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub static_headers: Option<HashMap<String, String>>,
    #[serde(default)]
    pub upstream_is_anthropic: bool,
    #[serde(default)]
    pub local_by_design: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub preserve_cache_control: bool,
    #[serde(default)]
    pub thinking_format: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub auth_type: Option<String>,
    #[serde(default)]
    pub website: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub auth_hint: Option<String>,
    #[serde(default)]
    pub passthrough_models: bool,
}

impl Provider {
    pub fn display_name(&self, id: &str) -> String {
        self.name.clone().unwrap_or_else(|| id.to_string())
    }
    pub fn is_free_category(&self) -> bool {
        matches!(self.category.as_deref(), Some("free") | Some("freetier"))
    }
    pub fn is_openai_routable(&self) -> bool {
        match self.base_url.as_deref() {
            Some(url) if url.starts_with("http://") || url.starts_with("https://") => {
                let fmt = self.format.as_deref().unwrap_or("");
                if fmt == "gemini-native" {
                    return false;
                }
                !url.trim_end_matches('/').ends_with("/messages")
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FreeModel {
    pub provider: String,
    pub model: String,
    pub regime: String,
    #[serde(default)]
    pub display: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelEntry {
    pub id: String,
    pub provider: String,
    pub upstream_model: String,
    pub regime: Option<String>,
    pub free: bool,
    pub keyless: bool,
    pub routable: bool,
}

pub struct Catalog {
    pub providers: HashMap<String, Provider>,
    pub aliases: HashMap<String, String>,
    pub free_models: Vec<FreeModel>,
    pub provider_models: HashMap<String, Vec<String>>,
    pub keyless: HashSet<String>,
    pub models: Vec<ModelEntry>,
    pub extra_keyless: Vec<FreeModel>,
}

impl Catalog {
    pub fn load(extras: &[ExtraProvider]) -> Self {
        let providers: HashMap<String, Provider> =
            serde_json::from_str(PROVIDERS_JSON).expect("embedded providers.json is valid");
        let aliases: HashMap<String, String> =
            serde_json::from_str(ALIASES_JSON).expect("embedded aliases.json is valid");
        let free_models: Vec<FreeModel> =
            serde_json::from_str(FREE_MODELS_JSON).expect("embedded free_models.json is valid");
        let provider_models: HashMap<String, Vec<String>> =
            serde_json::from_str(PROVIDER_MODELS_JSON).expect("embedded provider_models.json is valid");

        let mut cat = Catalog {
            providers,
            aliases,
            free_models,
            provider_models,
            keyless: HashSet::new(),
            models: Vec::new(),
            extra_keyless: Vec::new(),
        };

        for (pid, p) in cat.providers.iter() {
            if let Some(alias) = p.alias.as_ref() {
                if !alias.is_empty() && alias != pid {
                    cat.aliases.entry(alias.clone()).or_insert_with(|| pid.clone());
                }
            }
        }

        // Identity headers the Go registry builds dynamically (not in JSON).
        if let Some(p) = cat.providers.get_mut("codebuddy-intl") {
            let h = p.static_headers.get_or_insert_with(HashMap::new);
            h.entry("User-Agent".to_string()).or_insert_with(|| "CLI/2.175.0 CodeBuddy/2.175.0".to_string());
            h.entry("X-Product".to_string()).or_insert_with(|| "SaaS".to_string());
            h.entry("X-IDE-Type".to_string()).or_insert_with(|| "CLI".to_string());
            h.entry("X-IDE-Name".to_string()).or_insert_with(|| "CLI".to_string());
            h.entry("X-IDE-Version".to_string()).or_insert_with(|| "2.175.0".to_string());
            h.entry("x-requested-with".to_string()).or_insert_with(|| "XMLHttpRequest".to_string());
            h.entry("x-codebuddy-request".to_string()).or_insert_with(|| "1".to_string());
        }
        for cid in ["cline", "clinepass"] {
            if let Some(p) = cat.providers.get_mut(cid) {
                let h = p.static_headers.get_or_insert_with(HashMap::new);
                h.entry("HTTP-Referer".to_string()).or_insert_with(|| "https://cline.bot".to_string());
                h.entry("X-Title".to_string()).or_insert_with(|| "Cline".to_string());
                h.entry("User-Agent".to_string()).or_insert_with(|| "9Router/1.0.0".to_string());
                h.entry("X-PLATFORM".to_string()).or_insert_with(|| "win32".to_string());
                h.entry("X-PLATFORM-VERSION".to_string()).or_insert_with(|| "v1.0".to_string());
                h.entry("X-CLIENT-TYPE".to_string()).or_insert_with(|| "9router".to_string());
                h.entry("X-CLIENT-VERSION".to_string()).or_insert_with(|| "1.0.0".to_string());
                h.entry("X-CORE-VERSION".to_string()).or_insert_with(|| "1.0.0".to_string());
                h.entry("X-IS-MULTIROOT".to_string()).or_insert_with(|| "false".to_string());
            }
        }

        // Extra keyless public providers bundled on top of the upstream catalog.
        cat.register_extra(ExtraProvider {
            id: "pollinations".to_string(),
            base_url: "https://text.pollinations.ai/openai".to_string(),
            models: vec!["openai-fast".to_string()],
            static_headers: HashMap::new(),
            default_api_key: None,
            no_auth: true,
        });
        cat.aliases.insert("poll".to_string(), "pollinations".to_string());

        for extra in extras {
            cat.register_extra(extra.clone());
        }

        let custom: HashMap<String, Vec<String>> =
            serde_json::from_str(CUSTOM_MODELS_JSON).expect("embedded custom_models.json is valid");
        for (alias, list) in custom {
            let pid = cat
                .resolve_provider_token(&alias)
                .unwrap_or_else(|| alias.clone());
            let entry = cat.provider_models.entry(pid).or_default();
            for m in list {
                if !entry.contains(&m) {
                    entry.push(m);
                }
            }
        }

        cat.rebuild_index();
        cat
    }

    fn register_extra(&mut self, extra: ExtraProvider) {
        let id = extra.id.clone();
        let provider = self.providers.entry(id.clone()).or_insert_with(|| Provider {
            base_url: Some(extra.base_url.clone()),
            auth_header: Some("Authorization".to_string()),
            auth_scheme: Some("bearer".to_string()),
            default_api_key: extra.default_api_key.clone(),
            no_auth: extra.no_auth || extra.default_api_key.is_none(),
            static_headers: if extra.static_headers.is_empty() {
                None
            } else {
                Some(extra.static_headers.clone())
            },
            name: Some(id.clone()),
            alias: Some(id.clone()),
            category: Some("free".to_string()),
            auth_type: Some("none".to_string()),
            ..Default::default()
        });
        provider.base_url = Some(extra.base_url.clone());
        provider.no_auth = extra.no_auth || extra.default_api_key.is_none();
        if !extra.static_headers.is_empty() {
            provider.static_headers = Some(extra.static_headers.clone());
        }
        for m in extra.models {
            self.extra_keyless.push(FreeModel {
                provider: id.clone(),
                model: m.clone(),
                regime: "keyless".to_string(),
                display: None,
            });
            self.free_models.push(FreeModel {
                provider: id.clone(),
                model: m,
                regime: "keyless".to_string(),
                display: None,
            });
        }
        self.keyless.insert(id);
    }

    fn rebuild_index(&mut self) {
        // Keyless providers: no_auth, category free, auth type none, or any keyless free row.
        self.keyless.clear();
        for (pid, p) in &self.providers {
            if p.no_auth || p.is_free_category() || p.auth_type.as_deref() == Some("none") {
                self.keyless.insert(pid.clone());
            }
        }
        for f in &self.free_models {
            if f.regime == "keyless" {
                let pid = self.canonical(&f.provider);
                self.keyless.insert(pid);
            }
        }

        let mut models = Vec::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        for f in &self.free_models {
            let pid = self.canonical(&f.provider);
            if !seen.insert((pid.clone(), f.model.clone())) {
                continue;
            }
            let prefix = self.display_prefix(&pid);
            let keyless = f.regime == "keyless" || self.keyless.contains(&pid);
            let routable = self
                .providers
                .get(&pid)
                .map(|p| p.is_openai_routable())
                .unwrap_or(false);
            models.push(ModelEntry {
                id: format!("{}/{}", prefix, f.model),
                provider: pid,
                upstream_model: f.model.clone(),
                regime: Some(f.regime.clone()),
                free: true,
                keyless,
                routable,
            });
        }
        let mut ids: Vec<&String> = self.provider_models.keys().collect();
        ids.sort();
        for key in ids {
            let pid = self.canonical(key);
            let Some(p) = self.providers.get(&pid) else { continue };
            let prefix = self.display_prefix(&pid);
            let routable = p.is_openai_routable();
            let keyless = self.keyless.contains(&pid);
            for m in &self.provider_models[key] {
                if !seen.insert((pid.clone(), m.clone())) {
                    continue;
                }
                models.push(ModelEntry {
                    id: format!("{}/{}", prefix, m),
                    provider: pid.clone(),
                    upstream_model: m.clone(),
                    regime: None,
                    free: false,
                    keyless,
                    routable,
                });
            }
        }
        self.models = models;
    }

    pub fn canonical(&self, token: &str) -> String {
        if self.providers.contains_key(token) {
            return token.to_string();
        }
        if let Some(c) = self.aliases.get(token) {
            return c.clone();
        }
        token.to_ascii_lowercase()
    }

    pub fn resolve_provider_token(&self, token: &str) -> Option<String> {
        let lower = token.to_ascii_lowercase();
        if self.providers.contains_key(token) {
            return Some(token.to_string());
        }
        if self.providers.contains_key(&lower) {
            return Some(lower);
        }
        if let Some(c) = self.aliases.get(token).or_else(|| self.aliases.get(&lower)) {
            return Some(c.clone());
        }
        for (pid, p) in &self.providers {
            if let Some(a) = p.alias.as_ref() {
                if a == token || a.eq_ignore_ascii_case(token) {
                    return Some(pid.clone());
                }
            }
        }
        None
    }

    pub fn display_prefix(&self, pid: &str) -> String {
        self.providers
            .get(pid)
            .and_then(|p| p.alias.clone())
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| pid.to_string())
    }

    pub fn is_keyless(&self, pid: &str) -> bool {
        self.keyless.contains(pid)
    }


    pub fn find_free_by_model(&self, model: &str) -> Option<(String, String)> {
        let lower = model.to_ascii_lowercase();
        let mut fallback: Option<(String, String)> = None;
        for f in &self.free_models {
            let pid = self.canonical(&f.provider);
            if f.model == model || f.model.eq_ignore_ascii_case(&lower) {
                let keyless = f.regime == "keyless" || self.is_keyless(&pid);
                if keyless {
                    return Some((pid, f.model.clone()));
                }
                if fallback.is_none() {
                    fallback = Some((pid, f.model.clone()));
                }
            }
        }
        fallback
    }

    pub fn find_in_provider_models(&self, model: &str) -> Option<(String, String)> {
        for (key, list) in &self.provider_models {
            let pid = self.canonical(key);
            if !self.providers.contains_key(&pid) {
                continue;
            }
            if let Some(m) = list.iter().find(|m| *m == model) {
                return Some((pid, m.clone()));
            }
        }
        None
    }

    /// Expose the verified working model ids (from the MANA-9 probe) even if they
    /// are not in the embedded provider_models catalog, adding them to the catalog
    /// index so unprefixed lookup and routing resolve them too.
    pub fn add_recommended(&mut self, ids: &[String]) -> HashSet<(String, String)> {
        let mut pairs = HashSet::new();
        for id in ids {
            let Some((prefix, rest)) = id.split_once('/') else { continue };
            let Some(pid) = self.resolve_provider_token(prefix) else { continue };
            let Some(p) = self.providers.get(&pid) else { continue };
            let routable = p.is_openai_routable();
            let keyless = self.keyless.contains(&pid);
            let display_prefix = self.display_prefix(&pid);
            let model_id = format!("{display_prefix}/{rest}");
            if !self.models.iter().any(|m| m.id == model_id) {
                self.models.push(ModelEntry {
                    id: model_id,
                    provider: pid.clone(),
                    upstream_model: rest.to_string(),
                    regime: Some("recommended".to_string()),
                    free: true,
                    keyless,
                    routable,
                });
            }
            let entry = self.provider_models.entry(pid.clone()).or_default();
            if !entry.iter().any(|m| m == rest) {
                entry.push(rest.to_string());
            }
            pairs.insert((pid, rest.to_string()));
        }
        pairs
    }

    pub fn trim_to_allowed(&mut self, allowed: &HashSet<(String, String)>, keep_providers: &HashSet<String>) {
        let keep = keep_providers.clone();
        self.models.retain(|m| {
            keep.contains(&m.provider) || allowed.contains(&(m.provider.clone(), m.upstream_model.clone()))
        });
        let mut kept: HashSet<(String, String)> = HashSet::new();
        for m in &self.models {
            kept.insert((m.provider.clone(), m.upstream_model.clone()));
        }
        let keys: Vec<String> = self.provider_models.keys().cloned().collect();
        for pid in keys {
            let canonical = self.canonical(&pid);
            if let Some(list) = self.provider_models.get_mut(&pid) {
                list.retain(|m| keep.contains(&canonical) || kept.contains(&(canonical.clone(), m.clone())));
            }
        }
    }

    pub fn free_count(&self) -> usize {
        let mut seen: HashSet<(String, String)> = HashSet::new();
        for f in &self.free_models {
            seen.insert((self.canonical(&f.provider), f.model.clone()));
        }
        seen.len()
    }

    pub fn keyless_model_count(&self) -> usize {
        self.free_models
            .iter()
            .filter(|f| f.regime == "keyless")
            .count()
    }

    pub fn model_json(&self, m: &ModelEntry) -> Value {
        let mut obj = json!({
            "id": m.id,
            "object": "model",
            "created": 1798700000u64,
            "owned_by": m.provider,
            "provider": m.provider,
            "root": m.upstream_model,
            "free": m.free,
            "keyless": m.keyless,
            "routable": m.routable,
        });
        if let Some(regime) = m.regime.as_ref() {
            obj["regime"] = json!(regime);
        }
        obj
    }

    pub fn models_list_json(&self, provider_filter: Option<&str>, free_only: bool, keyless_only: bool) -> Value {
        let filter_pid = provider_filter.map(|p| self.canonical(p));
        let mut data: Vec<Value> = Vec::new();
        for m in &self.models {
            if let Some(pid) = filter_pid.as_ref() {
                if &m.provider != pid {
                    continue;
                }
            }
            if free_only && !m.free {
                continue;
            }
            if keyless_only && !m.keyless {
                continue;
            }
            data.push(self.model_json(m));
        }
        json!({ "object": "list", "data": data })
    }

    pub fn providers_json(&self) -> Value {
        let mut free_counts: HashMap<String, usize> = HashMap::new();
        for f in &self.free_models {
            *free_counts.entry(self.canonical(&f.provider)).or_default() += 1;
        }
        let mut ids: Vec<&String> = self.providers.keys().collect();
        ids.sort();
        let data: Vec<Value> = ids
            .into_iter()
            .map(|pid| {
                let p = &self.providers[pid];
                json!({
                    "id": pid,
                    "name": p.display_name(pid),
                    "alias": p.alias,
                    "category": p.category,
                    "authType": p.auth_type,
                    "baseUrl": p.base_url,
                    "noAuth": p.no_auth,
                    "keyless": self.keyless.contains(pid),
                    "freeModels": free_counts.get(pid).copied().unwrap_or(0),
                    "routable": p.is_openai_routable(),
                    "hasKey": false,
                })
            })
            .collect();
        json!({ "object": "list", "total": data.len(), "data": data })
    }
}

impl Catalog {
    pub fn import_models(&mut self, models: &HashMap<String, Vec<String>>) {
        for (pid, list) in models {
            let entry = self.provider_models.entry(pid.clone()).or_default();
            for m in list {
                if !entry.contains(m) {
                    entry.push(m.clone());
                }
            }
        }
        self.rebuild_index();
    }
}
