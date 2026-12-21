//! Authentication middleware and extractors.
//!
//! Provides `AuthLayer` middleware and `AuthUser` extractor for Axum.

use super::{AuthMode, AuthService};
use axum::Json;
use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::{Method, request::Parts};
use axum::response::{IntoResponse, Response};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// In-process cache of blacklisted JTI values, keyed by JTI → expiry time.
///
/// Bounded to [`MAX_BLACKLIST_CACHE_ENTRIES`]; Redis remains the source of truth.
static BLACKLIST_CACHE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

/// Hard cap on the in-process blacklist cache to bound memory.
const MAX_BLACKLIST_CACHE_ENTRIES: usize = 100_000;

/// Look up a JTI in the in-process blacklist cache.
///
/// Returns `true` if the JTI is present and unexpired, `false` if absent or expired.
fn blacklisted_in_process(jti: &str) -> bool {
    let Some(cache) = BLACKLIST_CACHE.get() else {
        return false;
    };
    let Ok(mut map) = cache.lock() else {
        return false;
    };
    match map.get(jti) {
        Some(expiry) if *expiry > Instant::now() => true,
        Some(_) => {
            map.remove(jti);
            false
        }
        None => false,
    }
}

/// Remember a JTI as blacklisted until `expiry`.
fn cache_blacklisted(jti: &str, expiry: Instant) {
    let Some(cache) = BLACKLIST_CACHE.get() else {
        return;
    };
    if let Ok(mut map) = cache.lock()
        && map.len() < MAX_BLACKLIST_CACHE_ENTRIES
    {
        map.insert(jti.to_string(), expiry);
    }
}

/// Authenticated user context extracted from the request.
#[derive(Debug, Clone)]
pub struct AuthUser {
    /// Unique user identifier.
    pub user_id: String,
    /// User email address.
    pub email: String,
    /// Optional display name.
    pub name: Option<String>,
    /// Authentication provider (local, google, github).
    pub provider: String,
    /// JWT ID from the access token claims — used for logout blacklisting.
    pub jti: String,
    /// Session ID from the session cookie — None in bearer-only mode.
    pub session_id: Option<String>,
}

impl<S: Send + Sync> FromRequestParts<S> for AuthUser {
    type Rejection = AuthRejection;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<AuthUser>()
            .cloned()
            .ok_or(AuthRejection::Unauthorized)
    }
}

/// Rejection type for auth extraction failures.
#[derive(Debug)]
pub enum AuthRejection {
    Unauthorized,
    Forbidden,
}

impl IntoResponse for AuthRejection {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            AuthRejection::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
                "Authentication required",
            ),
            AuthRejection::Forbidden => (StatusCode::FORBIDDEN, "FORBIDDEN", "Access denied"),
        };
        let body = serde_json::json!({ "error": { "code": code, "message": message } });
        (status, Json(body)).into_response()
    }
}

/// Axum middleware that extracts and validates authentication.
///
/// Based on `AUTH_MODE`:
/// - `cookie`: extract session cookie only
/// - `bearer`: extract Authorization header only
/// - `both`: bearer takes precedence, cookie is fallback
///
/// When Redis is available (injected via request extensions), the middleware
/// also checks whether the token's JTI has been blacklisted (e.g., after logout).
/// Blacklisted tokens are treated as unauthenticated — the request continues
/// without an AuthUser extension, and handlers using `AuthUser` extractor will
/// return 401.
pub async fn auth_middleware(
    mut req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Response {
    // Skip auth for public routes
    let path = req.uri().path();
    if path == "/live"
        || path.starts_with("/health")
        || path == "/metrics"
        || path.starts_with("/metrics/")
        // Public /auth endpoints — no session/bearer needed; paying the auth
        // cost here wastes a Redis round-trip per request for every login,
        // register, refresh, provider, and OAuth flow request.
        || path == "/auth/login"
        || path == "/auth/register"
        || path == "/auth/forgot-password"
        || path == "/auth/reset-password"
        || path == "/auth/refresh"
        || path == "/auth/providers"
        || path == "/auth/oauth/google"
        || path == "/auth/oauth/github"
        || path == "/auth/oauth/google/callback"
        || path == "/auth/oauth/github/callback"
    {
        return next.run(req).await;
    }

    let auth_service = req.extensions().get::<Arc<AuthService>>().cloned();
    let redis = req.extensions().get::<Arc<cache::RedisClient>>().cloned();

    let Some(auth_service) = auth_service else {
        return next.run(req).await;
    };

    // Bearer extraction (sync, always available)
    let bearer_user = extract_bearer(&req, &auth_service);

    // Determine the auth source and resolve the user.
    // Cookie auth (including CSRF validation) is only run when we actually
    // need cookie auth — bearer-authenticated requests skip it entirely.
    let auth_user: Option<AuthUser> = match auth_service.config.auth_mode {
        AuthMode::Bearer => bearer_user,
        AuthMode::Both if bearer_user.is_some() => bearer_user,
        _ => {
            // Cookie auth prep: parse session cookie + validate CSRF (sync)
            let cookie_session = match cookie_auth_prepare(&req) {
                Ok(s) => s,
                Err(rejection) => return rejection.into_response(),
            };
            let (sess, rd) = match (cookie_session, redis.as_ref()) {
                (Some(s), Some(r)) => (s, r),
                _ => return next.run(req).await,
            };
            match Box::pin(resolve_cookie_user(rd.clone(), sess)).await {
                Some(user) => Some(user),
                None => return next.run(req).await,
            }
        }
    };

    // JWT blacklist check. Cookie sessions carry no JTI (logout destroys the
    // session itself), so skip the Redis round-trip for them.
    if let (Some(user), Some(redis)) = (&auth_user, &redis)
        && !user.jti.is_empty()
    {
        // Fast path: in-process blacklist cache avoids a Redis round-trip
        // per authenticated request for repeat tokens.
        if blacklisted_in_process(&user.jti) {
            tracing::debug!(
                jti = %user.jti,
                user_id = %user.user_id,
                "blacklisted token rejected (in-process cache)"
            );
            return next.run(req).await;
        }

        let is_blacklisted: Option<bool> = match redis.cache_get("blacklist", &user.jti).await {
            Ok(Some(v)) => Some(v),
            Ok(None) => Some(false),
            Err(e) => {
                tracing::warn!(
                    jti = %user.jti,
                    error = %e,
                    "blacklist check failed — Redis error"
                );
                None
            }
        };
        match is_blacklisted {
            Some(true) => {
                tracing::debug!(
                    jti = %user.jti,
                    user_id = %user.user_id,
                    "blacklisted token rejected"
                );
                let expiry =
                    Instant::now() + std::time::Duration::from_secs(auth_service.config.jwt_expiry);
                cache_blacklisted(&user.jti, expiry);
                return next.run(req).await;
            }
            None if auth_service.config.fail_open_on_redis_error => {
                tracing::warn!(
                    jti = %user.jti,
                    "blacklist check failed — allowing request (Redis unavailable, fail-open)"
                );
            }
            None => {
                tracing::warn!(
                    jti = %user.jti,
                    "blacklist check failed — rejecting request (fail-closed)"
                );
                return next.run(req).await;
            }
            Some(false) => {}
        }
    }

    if let Some(user) = auth_user {
        req.extensions_mut().insert(user);
    }

    next.run(req).await
}

/// Extract and validate a Bearer token from the Authorization header.
pub(crate) fn extract_bearer(
    req: &axum::http::Request<axum::body::Body>,
    auth_service: &AuthService,
) -> Option<AuthUser> {
    let header = req.headers().get("authorization")?;
    let value = header.to_str().ok()?;
    // Case-insensitive Bearer prefix per RFC 9110 Section 11.6.2
    let (scheme, token_value) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return None;
    }
    let token = token_value.trim_start();

    let claims = auth_service.jwt.validate_token(token).ok()?;
    Some(AuthUser {
        user_id: claims.sub,
        email: claims.email,
        name: claims.name,
        provider: claims.provider,
        jti: claims.jti,
        session_id: None, // bearer auth has no session
    })
}

/// Sync preparation: parse session cookie and validate CSRF.
/// Returns `Ok(Some(session_id))` on success,
/// `Ok(None)` when no session cookie is present,
/// `Err(AuthRejection)` when CSRF validation fails.
fn cookie_auth_prepare(
    req: &axum::http::Request<axum::body::Body>,
) -> Result<Option<String>, AuthRejection> {
    let cookie_header = match req.headers().get("cookie").and_then(|v| v.to_str().ok()) {
        Some(c) => c,
        None => return Ok(None),
    };

    let session_id = match super::cookies::parse_cookie_value(cookie_header, "session") {
        Some(s) => s,
        None => return Ok(None),
    };

    // CSRF validation for state-changing methods
    let method = req.method().clone();
    if method == Method::POST
        || method == Method::PUT
        || method == Method::DELETE
        || method == Method::PATCH
    {
        let csrf_header = req
            .headers()
            .get("x-csrf-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");

        let csrf_cookie =
            super::cookies::parse_cookie_value(cookie_header, "csrf_token").unwrap_or("");

        if !super::csrf::validate_csrf_token(csrf_cookie, csrf_header) {
            return Err(AuthRejection::Forbidden);
        }
    }

    Ok(Some(session_id.to_string()))
}

/// Async: Resolve a cookie session via Redis lookup + JWT validation.
async fn resolve_cookie_user(
    redis: Arc<cache::RedisClient>,
    session_id: String,
) -> Option<AuthUser> {
    let session: cache::session::Session = redis.session_get(&session_id).await.ok()?;

    Some(AuthUser {
        user_id: session.user_id,
        email: session.email,
        name: session.name,
        provider: session.provider,
        jti: String::new(),
        session_id: Some(session_id),
    })
}

/// Compute HMAC-SHA256 signature for forwarding auth headers to Python sidecar.
///
/// Signs a JSON payload: `{"user_id":"...","email":"...","name":"...","timestamp":...}`
/// sorted by key, using the shared secret. The timestamp is included so the
/// Python sidecar can validate against clock skew (±30s window).
/// Returns an error if the secret is empty.
pub fn compute_auth_signature(
    secret: &str,
    user_id: &str,
    email: &str,
    name: &str,
    timestamp: u64,
) -> Result<String, domain::error::ApiError> {
    if secret.is_empty() {
        return Err(domain::error::ApiError::InternalError(
            "SIDECAR_SHARED_SECRET is empty".to_string(),
        ));
    }
    let payload = serde_json::json!({
        "user_id": user_id,
        "email": email,
        "name": name,
        "timestamp": timestamp,
    })
    .to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .map_err(|e| domain::error::ApiError::InternalError(format!("HMAC init failed: {e}")))?;
    mac.update(payload.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// Verify an HMAC-SHA256 signature from the Python sidecar.
pub fn verify_auth_signature(
    secret: &str,
    user_id: &str,
    email: &str,
    name: &str,
    timestamp: u64,
    signature: &str,
) -> bool {
    let Ok(expected) = compute_auth_signature(secret, user_id, email, name, timestamp) else {
        return false;
    };
    super::util::constant_time_str_eq(&expected, signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AuthConfig;

    fn test_auth_service(mode: AuthMode) -> AuthService {
        let config = AuthConfig {
            jwt_secret: "test-secret-key-for-testing".to_string(),
            jwt_issuer: "test-issuer".to_string(),
            jwt_expiry: 900,
            refresh_expiry: 604800,
            auth_mode: mode,
            google_client_id: None,
            google_client_secret: None,
            github_client_id: None,
            github_client_secret: None,
            oauth_redirect_url: None,
            sidecar_shared_secret: None,
            fail_open_on_redis_error: true,
            rate_limits: Default::default(),
            cookie_secure: true,
        };
        AuthService::new(config)
    }

    const TEST_TS: u64 = 1_712_345_678;

    #[test]
    fn hmac_roundtrip() {
        let secret = "test-shared-secret";
        let sig = compute_auth_signature(secret, "user-123", "test@example.com", "Test", TEST_TS)
            .unwrap();
        assert!(verify_auth_signature(
            secret,
            "user-123",
            "test@example.com",
            "Test",
            TEST_TS,
            &sig
        ));
    }

    /// Shared cross-stack vector; py-api's
    /// `test_hmac_utf8_name_matches_rust_signature` uses the same values.
    #[test]
    fn hmac_utf8_name_matches_cross_stack_vector() {
        let sig = compute_auth_signature(
            "vector-secret",
            "u-1",
            "jose@example.com",
            "José Ñandú 测试",
            1_712_345_678,
        )
        .unwrap();
        assert_eq!(
            sig,
            "3d5becdfab92681a42b65dd97c54084c29e49236ffaedde1da40af025d75ef34"
        );
    }

    #[test]
    fn hmac_wrong_secret_fails() {
        let sig = compute_auth_signature("secret1", "user-123", "a@b.com", "T", TEST_TS).unwrap();
        assert!(!verify_auth_signature(
            "secret2", "user-123", "a@b.com", "T", TEST_TS, &sig
        ));
    }

    #[test]
    fn hmac_wrong_payload_fails() {
        let sig = compute_auth_signature("secret", "user-123", "a@b.com", "T", TEST_TS).unwrap();
        assert!(!verify_auth_signature(
            "secret", "user-456", "a@b.com", "T", TEST_TS, &sig
        ));
    }

    #[test]
    fn hmac_empty_secret_fails() {
        let result = compute_auth_signature("", "user-123", "a@b.com", "T", TEST_TS);
        assert!(result.is_err());
    }

    #[test]
    fn extract_bearer_missing_header() {
        let req = axum::http::Request::builder()
            .uri("/")
            .body(axum::body::Body::empty())
            .unwrap();
        let auth = test_auth_service(AuthMode::Bearer);
        assert!(extract_bearer(&req, &auth).is_none());
    }

    #[test]
    fn extract_bearer_invalid_token() {
        let req = axum::http::Request::builder()
            .uri("/")
            .header("authorization", "Bearer invalid-token")
            .body(axum::body::Body::empty())
            .unwrap();
        let auth = test_auth_service(AuthMode::Bearer);
        assert!(extract_bearer(&req, &auth).is_none());
    }

    #[test]
    fn extract_bearer_valid_token() {
        let auth = test_auth_service(AuthMode::Bearer);
        let token = auth
            .jwt
            .create_token("u1", "a@b.com", None, "local")
            .unwrap();
        let req = axum::http::Request::builder()
            .uri("/")
            .header("authorization", format!("Bearer {}", token))
            .body(axum::body::Body::empty())
            .unwrap();
        let user = extract_bearer(&req, &auth).unwrap();
        assert_eq!(user.user_id, "u1");
        assert_eq!(user.email, "a@b.com");
        assert!(!user.jti.is_empty(), "jti should be populated");
        assert!(user.session_id.is_none(), "bearer auth has no session");
    }

    #[test]
    fn compute_auth_signature_sidecar_secret_roundtrip() {
        let sig = compute_auth_signature("my-shared-secret", "user-1", "a@b.com", "Alice", TEST_TS)
            .unwrap();
        assert!(verify_auth_signature(
            "my-shared-secret",
            "user-1",
            "a@b.com",
            "Alice",
            TEST_TS,
            &sig,
        ));
        assert!(!verify_auth_signature(
            "my-shared-secret",
            "user-1",
            "a@b.com",
            "Eve",
            TEST_TS,
            &sig,
        ));
    }
}
