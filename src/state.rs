use crate::breaker::Breaker;
use crate::catalog::Catalog;
use crate::config::Config;
use crate::store::Store;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RwLock<Arc<Config>>>,
    pub catalog: Arc<RwLock<Arc<Catalog>>>,
    pub store: Arc<Mutex<Store>>,
    pub sessions: Arc<Mutex<HashMap<String, u64>>>,
    pub oauth_pending: Arc<Mutex<HashMap<String, Value>>>,
    pub client: reqwest::Client,
    pub breaker: Breaker,
    pub stats: Arc<Stats>,
    pub combo_rr: Arc<Mutex<HashMap<String, usize>>>,
    pub rate: Arc<Mutex<HashMap<String, RateWindow>>>,
    pub vision_cache: Arc<Mutex<HashMap<String, crate::vision::VisionCacheEntry>>>,
    pub started: Instant,
}

#[derive(Debug, Clone, Copy)]
pub struct RateWindow {
    pub start: Instant,
    pub count: u32,
}

#[derive(Default)]
pub struct ProviderStats {
    pub requests: u64,
    pub successes: u64,
    pub failures: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

#[derive(Default)]
pub struct Stats {
    pub requests: AtomicU64,
    pub errors: AtomicU64,
    pub upstream_calls: AtomicU64,
    pub failovers: AtomicU64,
    pub prompt_tokens: AtomicU64,
    pub completion_tokens: AtomicU64,
    pub vision_calls: AtomicU64,
    pub vision_descriptions: AtomicU64,
    pub vision_failures: AtomicU64,
    pub vision_cache_hits: AtomicU64,
    pub vision_rewrites: AtomicU64,
    pub providers: Mutex<HashMap<String, ProviderStats>>,
}

impl Stats {
    pub fn record_request(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_upstream_call(&self) {
        self.upstream_calls.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_failover(&self) {
        self.failovers.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_success(&self, provider: &str, prompt: u64, completion: u64) {
        self.prompt_tokens.fetch_add(prompt, Ordering::Relaxed);
        self.completion_tokens.fetch_add(completion, Ordering::Relaxed);
        let mut map = self.providers.lock().unwrap();
        let e = map.entry(provider.to_string()).or_default();
        e.requests += 1;
        e.successes += 1;
        e.prompt_tokens += prompt;
        e.completion_tokens += completion;
    }
    pub fn record_failure(&self, provider: &str) {
        let mut map = self.providers.lock().unwrap();
        let e = map.entry(provider.to_string()).or_default();
        e.requests += 1;
        e.failures += 1;
    }
    pub fn snapshot(&self) -> Value {
        let providers = self.providers.lock().unwrap();
        let mut p = serde_json::Map::new();
        for (k, v) in providers.iter() {
            p.insert(
                k.clone(),
                json!({
                    "requests": v.requests,
                    "successes": v.successes,
                    "failures": v.failures,
                    "promptTokens": v.prompt_tokens,
                    "completionTokens": v.completion_tokens,
                }),
            );
        }
        json!({
            "requests": self.requests.load(Ordering::Relaxed),
            "errors": self.errors.load(Ordering::Relaxed),
            "upstreamCalls": self.upstream_calls.load(Ordering::Relaxed),
            "failovers": self.failovers.load(Ordering::Relaxed),
            "promptTokens": self.prompt_tokens.load(Ordering::Relaxed),
            "completionTokens": self.completion_tokens.load(Ordering::Relaxed),
            "vision": {
                "calls": self.vision_calls.load(Ordering::Relaxed),
                "descriptions": self.vision_descriptions.load(Ordering::Relaxed),
                "failures": self.vision_failures.load(Ordering::Relaxed),
                "cacheHits": self.vision_cache_hits.load(Ordering::Relaxed),
                "rewrites": self.vision_rewrites.load(Ordering::Relaxed),
            },
            "providers": Value::Object(p),
        })
    }
}

impl AppState {
    pub fn new(config: Config, catalog: Catalog) -> Self {
        let memory_store = Store::memory(config.clone());
        Self::build(config, catalog, memory_store)
    }

    pub fn new_with_store(config: Config, catalog: Catalog, store: Store) -> Self {
        Self::build(config, catalog, store)
    }

    fn build(config: Config, catalog: Catalog, store: Store) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(config.connect_timeout_secs))
            .pool_max_idle_per_host(64)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(60))
            .tcp_nodelay(true)
            .http2_adaptive_window(true)
            .http2_keep_alive_interval(Duration::from_secs(30))
            .http2_keep_alive_while_idle(true)
            .user_agent(concat!("9routerx-rs/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("building HTTP client");
        let breaker = Breaker::new(config.breaker_threshold, config.breaker_cooldown_secs);
        AppState {
            config: Arc::new(RwLock::new(Arc::new(config))),
            catalog: Arc::new(RwLock::new(Arc::new(catalog))),
            store: Arc::new(Mutex::new(store)),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            oauth_pending: Arc::new(Mutex::new(HashMap::new())),
            client,
            breaker,
            stats: Arc::new(Stats::default()),
            combo_rr: Arc::new(Mutex::new(HashMap::new())),
            rate: Arc::new(Mutex::new(HashMap::new())),
            vision_cache: Arc::new(Mutex::new(HashMap::new())),
            started: Instant::now(),
        }
    }

    pub fn cfg(&self) -> Arc<Config> {
        self.config.read().unwrap().clone()
    }

    pub fn cat(&self) -> Arc<Catalog> {
        self.catalog.read().unwrap().clone()
    }

    /// Rebuild the runtime config + catalog from the persisted store and swap them in.
    pub fn rebuild(&self) {
        let (cfg, cat) = {
            let s = self.store.lock().unwrap();
            s.build_runtime()
        };
        *self.config.write().unwrap() = Arc::new(cfg);
        *self.catalog.write().unwrap() = Arc::new(cat);
    }

    pub fn allow_rate(&self, key: &str) -> bool {
        let rpm_override = {
            let s = self.store.lock().unwrap();
            s.data.keys.iter().find(|k| k.key == key).and_then(|k| k.rate_limit_rpm)
        };
        let rpm = rpm_override.unwrap_or_else(|| self.cfg().rate_limit_rpm);
        if rpm == 0 {
            return true;
        }
        let mut map = self.rate.lock().unwrap();
        let now = Instant::now();
        let e = map.entry(key.to_string()).or_insert(RateWindow {
            start: now,
            count: 0,
        });
        if now.duration_since(e.start) >= Duration::from_secs(60) {
            e.start = now;
            e.count = 0;
        }
        if e.count >= rpm {
            return false;
        }
        e.count += 1;
        true
    }
}
