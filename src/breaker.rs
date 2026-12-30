use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
struct Entry {
    consecutive_failures: u32,
    opened_until: Option<Instant>,
    total: u64,
    successes: u64,
    failures: u64,
    last_error: Option<String>,
    last_status: Option<u16>,
}

#[derive(Clone)]
pub struct Breaker {
    inner: Arc<Mutex<HashMap<String, Entry>>>,
    threshold: u32,
    cooldown: Duration,
}

impl Breaker {
    pub fn new(threshold: u32, cooldown_secs: u64) -> Self {
        Breaker {
            inner: Arc::new(Mutex::new(HashMap::new())),
            threshold: threshold.max(1),
            cooldown: Duration::from_secs(cooldown_secs.max(1)),
        }
    }

    pub fn is_open(&self, key: &str) -> bool {
        let map = self.inner.lock().unwrap();
        match map.get(key).and_then(|e| e.opened_until) {
            Some(until) => Instant::now() < until,
            None => false,
        }
    }

    pub fn record_success(&self, key: &str) {
        let mut map = self.inner.lock().unwrap();
        let e = map.entry(key.to_string()).or_default();
        e.consecutive_failures = 0;
        e.opened_until = None;
        e.total += 1;
        e.successes += 1;
        e.last_error = None;
        e.last_status = None;
    }

    pub fn record_failure(&self, key: &str, status: Option<u16>, error: &str) {
        let mut map = self.inner.lock().unwrap();
        let e = map.entry(key.to_string()).or_default();
        e.consecutive_failures += 1;
        e.total += 1;
        e.failures += 1;
        e.last_error = Some(error.chars().take(300).collect());
        e.last_status = status;
        if e.consecutive_failures >= self.threshold {
            e.opened_until = Some(Instant::now() + self.cooldown);
        }
    }

    pub fn reset(&self, key: Option<&str>) {
        let mut map = self.inner.lock().unwrap();
        match key {
            Some(k) => {
                map.remove(k);
            }
            None => map.clear(),
        }
    }

    pub fn snapshot(&self) -> Value {
        let map = self.inner.lock().unwrap();
        let mut out = serde_json::Map::new();
        for (k, e) in map.iter() {
            let open = e.opened_until.map(|t| t > Instant::now()).unwrap_or(false);
            out.insert(
                k.clone(),
                json!({
                    "open": open,
                    "consecutiveFailures": e.consecutive_failures,
                    "total": e.total,
                    "successes": e.successes,
                    "failures": e.failures,
                    "lastError": e.last_error,
                    "lastStatus": e.last_status,
                }),
            );
        }
        Value::Object(out)
    }
}
