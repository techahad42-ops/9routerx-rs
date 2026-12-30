use crate::config::Config;
use crate::catalog::Catalog;
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone)]
pub struct Route {
    pub requested: String,
    pub combo: Option<String>,
    pub strategy: String,
    pub targets: Vec<Target>,
}

#[derive(Debug)]
pub enum ResolveError {
    EmptyModel,
    NotFound(String),
    NotRoutable { provider: String, reason: String },
}

impl ResolveError {
    pub fn message(&self) -> String {
        match self {
            ResolveError::EmptyModel => "model is required".to_string(),
            ResolveError::NotFound(m) => format!(
                "model '{m}' was not found. Use provider/model (for example 'oc/big-pickle'), a combo name, or 'auto'."
            ),
            ResolveError::NotRoutable { provider, reason } => {
                format!("provider '{provider}' is not routable through the OpenAI-compatible lane: {reason}")
            }
        }
    }
}

fn single_target(
    token: &str,
    catalog: &Catalog,
    config: &Config,
) -> Result<Target, ResolveError> {
    let token = token.trim();
    if token.is_empty() {
        return Err(ResolveError::EmptyModel);
    }
    if let Some((prefix, rest)) = token.split_once('/') {
        if !rest.is_empty() {
            if let Some(pid) = catalog.resolve_provider_token(prefix) {
                ensure_routable(&pid, catalog)?;
                return Ok(Target {
                    provider: pid,
                    model: rest.to_string(),
                });
            }
        }
    }
    if let Some((pid, model)) = catalog.find_free_by_model(token) {
        ensure_routable(&pid, catalog)?;
        return Ok(Target {
            provider: pid,
            model,
        });
    }
    if let Some((pid, model)) = catalog.find_in_provider_models(token) {
        ensure_routable(&pid, catalog)?;
        return Ok(Target {
            provider: pid,
            model,
        });
    }
    // Last resort: unprefixed id that matches a provider id means "model auto".
    if let Some(pid) = catalog.resolve_provider_token(token) {
        if config.provider_keys.contains_key(&pid) || catalog.is_keyless(&pid) {
            if let Some(first) = catalog.provider_models.get(&pid).and_then(|v| v.first()) {
                ensure_routable(&pid, catalog)?;
                return Ok(Target {
                    provider: pid,
                    model: first.clone(),
                });
            }
        }
    }
    Err(ResolveError::NotFound(token.to_string()))
}

fn ensure_routable(pid: &str, catalog: &Catalog) -> Result<(), ResolveError> {
    match catalog.providers.get(pid) {
        Some(p) if p.is_openai_routable() => Ok(()),
        Some(p) => {
            let reason = match p.base_url.as_deref() {
                None => "no OpenAI-compatible base URL in catalog".to_string(),
                Some(url) if p.format.as_deref() == Some("gemini-native") => {
                    format!("provider uses native Gemini protocol ({url})")
                }
                Some(url) if url.trim_end_matches('/').ends_with("/messages") => {
                    format!("provider speaks Anthropic Messages ({url})")
                }
                Some(url) => format!("cannot route {url}"),
            };
            Err(ResolveError::NotRoutable {
                provider: pid.to_string(),
                reason,
            })
        }
        None => Err(ResolveError::NotRoutable {
            provider: pid.to_string(),
            reason: "unknown provider".to_string(),
        }),
    }
}

pub fn resolve(model: &str, catalog: &Catalog, config: &Config) -> Result<Route, ResolveError> {
    resolve_with_depth(model, catalog, config, 0)
}

fn resolve_with_depth(model: &str, catalog: &Catalog, config: &Config, depth: usize) -> Result<Route, ResolveError> {
    let model = model.trim();
    if model.is_empty() {
        return Err(ResolveError::EmptyModel);
    }

    if depth < 6 {
        if let Some(alias_target) = config.model_aliases.get(model) {
            let mut route = resolve_with_depth(alias_target, catalog, config, depth + 1)?;
            route.requested = model.to_string();
            return Ok(route);
        }
    }

    if crate::vision::is_vision_alias(model) {
        let targets = resolve_targets(&config.vision_models, catalog, config);
        if targets.is_empty() {
            return Err(ResolveError::NotFound(format!(
                "vision alias '{model}' has no routable vision targets configured"
            )));
        }
        return Ok(Route {
            requested: model.to_string(),
            combo: Some(model.to_string()),
            strategy: "fallback".to_string(),
            targets,
        });
    }

    if let Some(combo) = config.combos.get(model) {
        let mut targets = Vec::new();
        for t in &combo.targets {
            match single_target(t, catalog, config) {
                Ok(t) => targets.push(t),
                Err(ResolveError::NotRoutable { .. }) => continue,
                Err(e) => return Err(e),
            }
        }
        if targets.is_empty() {
            return Err(ResolveError::NotFound(format!(
                "combo '{model}' has no routable targets"
            )));
        }
        return Ok(Route {
            requested: model.to_string(),
            combo: Some(model.to_string()),
            strategy: combo.strategy.to_ascii_lowercase(),
            targets,
        });
    }

    if model == "auto" {
        if let Some(name) = &config.default_combo {
            if let Some(combo) = config.combos.get(name) {
                let mut targets = Vec::new();
                for t in &combo.targets {
                    if let Ok(t) = single_target(t, catalog, config) {
                        targets.push(t);
                    }
                }
                if !targets.is_empty() {
                    return Ok(Route {
                        requested: model.to_string(),
                        combo: Some(name.clone()),
                        strategy: combo.strategy.to_ascii_lowercase(),
                        targets,
                    });
                }
            }
        }
        let mut targets: Vec<Target> = catalog
            .models
            .iter()
            .filter(|m| m.keyless && m.routable)
            .map(|m| Target {
                provider: m.provider.clone(),
                model: m.upstream_model.clone(),
            })
            .collect();
        targets.dedup();
        targets.truncate(8);
        if !targets.is_empty() {
            return Ok(Route {
                requested: model.to_string(),
                combo: Some("auto".to_string()),
                strategy: "fallback".to_string(),
                targets,
            });
        }
    }

    let target = single_target(model, catalog, config)?;
    Ok(Route {
        requested: model.to_string(),
        combo: None,
        strategy: "fallback".to_string(),
        targets: vec![target],
    })
}

pub fn resolve_targets(tokens: &[String], catalog: &Catalog, config: &Config) -> Vec<Target> {
    let mut out = Vec::new();
    for t in tokens {
        match single_target(t, catalog, config) {
            Ok(target) => {
                if !out.contains(&target) {
                    out.push(target);
                }
            }
            Err(ResolveError::NotRoutable { .. }) => continue,
            Err(_) => continue,
        }
    }
    out
}

pub fn order_targets(
    route: &Route,
    breaker: &crate::breaker::Breaker,
    rr: &Mutex<HashMap<String, usize>>,
) -> Vec<Target> {
    let mut targets = route.targets.clone();
    if route.combo.is_some() {
        match route.strategy.as_str() {
            "round-robin" | "round_robin" | "rr" => {
                if targets.len() > 1 {
                    let mut map = rr.lock().unwrap();
                    let idx = map.entry(route.requested.clone()).or_insert(0);
                    let start = *idx % targets.len();
                    *idx = idx.wrapping_add(1);
                    targets.rotate_left(start);
                }
            }
            "random" => {
                if targets.len() > 1 {
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.subsec_nanos() as usize)
                        .unwrap_or(0);
                    let start = nanos % targets.len();
                    targets.rotate_left(start);
                }
            }
            _ => {}
        }
    }
    if route.combo.is_some() && targets.len() > 1 {
        let mut available: Vec<Target> = Vec::new();
        let mut open: Vec<Target> = Vec::new();
        for t in targets {
            if breaker.is_open(&t.provider) {
                open.push(t);
            } else {
                available.push(t);
            }
        }
        available.extend(open);
        targets = available;
    }
    targets
}
