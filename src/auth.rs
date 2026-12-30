use crate::http_util::{extract_api_key, openai_error};
use crate::state::AppState;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;

fn constant_time_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        diff |= (x ^ y) as usize;
    }
    diff == 0
}

/// Returns Ok(Some(key)) when a local gateway key authenticated the request,
/// Ok(None) when no gateway keys are configured (open access), or an error
/// response when authentication or rate limiting fails.
pub fn check(st: &AppState, headers: &HeaderMap) -> Result<Option<String>, Response> {
    if st.config.api_keys.is_empty() {
        return Ok(None);
    }
    let provided = extract_api_key(headers);
    let matched = provided
        .as_ref()
        .map(|k| st.config.api_keys.iter().any(|c| constant_time_eq(c, k)))
        .unwrap_or(false);
    if !matched {
        return Err(openai_error(
            StatusCode::UNAUTHORIZED,
            "Invalid API key. Configure a local gateway key to send requests.",
            "authentication_error",
            "invalid_api_key",
        ));
    }
    let key = provided.unwrap_or_default();
    if !st.allow_rate(&key) {
        return Err(openai_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Rate limit exceeded for this gateway key",
            "rate_limit_error",
            "rate_limit_exceeded",
        ));
    }
    Ok(Some(key))
}
