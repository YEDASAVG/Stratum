use axum::{
    body::Body,
    http::{Request, StatusCode},
    middleware::Next,
    response::Response,
};
use subtle::ConstantTimeEq;

/// True when `provided` equals `expected`. The comparison takes the same
/// time wherever the first difference is, so response timing does not
/// reveal how much of a guessed key was right.
pub fn api_key_matches(provided: &str, expected: &str) -> bool {
    provided.as_bytes().ct_eq(expected.as_bytes()).into()
}

pub async fn require_api_key(
    request: Request<Body>,
    next: Next,
) -> Result<Response, (StatusCode, &'static str)> {
    let expected_key = std::env::var("LOGAI_API_KEY").ok();

    let Some(expected) = expected_key else {
        return Ok(next.run(request).await);
    };

    if expected.is_empty() {
        return Ok(next.run(request).await);
    }

    let provided = request
        .headers()
        .get("X-API-Key")
        .and_then(|v| v.to_str().ok());

    match provided {
        Some(key) if api_key_matches(key, &expected) => Ok(next.run(request).await),
        Some(_) => Err((StatusCode::UNAUTHORIZED, "Invalid API key")),
        None => Err((StatusCode::UNAUTHORIZED, "Missing X-API-Key header")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_key_comparison() {
        assert!(api_key_matches("s3cret", "s3cret"));
        assert!(!api_key_matches("s3creT", "s3cret"));
        assert!(!api_key_matches("s3cre", "s3cret"));
        assert!(!api_key_matches("s3crets", "s3cret"));
        assert!(!api_key_matches("", "s3cret"));
    }
}
