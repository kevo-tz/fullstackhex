//! Authentication middleware and extractors.
//!
//! Provides `AuthLayer` middleware and `AuthUser` extractor for Axum.

use super::{AuthMode, AuthService};
use axum::Json;
use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::{Method, request::Parts};
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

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
    let bearer = extract_bearer_with_login_time(&req, &auth_service);

    // Determine the auth source and resolve the user.
    // Cookie auth (including CSRF validation) is only run when we actually
    // need cookie auth — bearer-authenticated requests skip it entirely.
    let auth_user: Option<AuthUser> = match (&auth_service.config.auth_mode, bearer) {
        (AuthMode::Bearer | AuthMode::Both, Some((user, auth_ms))) => {
            // Cookie sessions carry no JTI (logout destroys the session
            // itself), so only bearer tokens need this Redis lookup.
            if let Some(redis) = &redis
                && token_rejected(redis, &auth_service, &user, auth_ms).await
            {
                return next.run(req).await;
            }
            Some(user)
        }
        (AuthMode::Bearer, None) => None,
        (AuthMode::Cookie, _) | (AuthMode::Both, None) => {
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

    if let Some(user) = auth_user {
        req.extensions_mut().insert(user);
    }

    next.run(req).await
}

/// Whether a valid access token must be refused because it was revoked (logout,
/// password reset, account deletion). When Redis cannot answer, the result
/// follows `fail_open_on_redis_error`.
async fn token_rejected(
    redis: &cache::RedisClient,
    auth_service: &AuthService,
    user: &AuthUser,
    auth_ms: u64,
) -> bool {
    match redis
        .access_token_revoked(&user.jti, &user.user_id, auth_ms)
        .await
    {
        Ok(revoked) => {
            if revoked {
                tracing::debug!(jti = %user.jti, user_id = %user.user_id, "revoked token rejected");
            }
            revoked
        }
        Err(e) => {
            let fail_open = auth_service.config.fail_open_on_redis_error;
            tracing::warn!(
                jti = %user.jti,
                error = %e,
                fail_open,
                "token revocation check failed — Redis error"
            );
            !fail_open
        }
    }
}

/// Extract and validate a Bearer token from the Authorization header.
#[cfg(test)]
pub(crate) fn extract_bearer(
    req: &axum::http::Request<axum::body::Body>,
    auth_service: &AuthService,
) -> Option<AuthUser> {
    extract_bearer_with_login_time(req, auth_service).map(|(user, _)| user)
}

/// The bearer token's user, and when that user signed in (Unix ms).
fn extract_bearer_with_login_time(
    req: &axum::http::Request<axum::body::Body>,
    auth_service: &AuthService,
) -> Option<(AuthUser, u64)> {
    let header = req.headers().get("authorization")?;
    let value = header.to_str().ok()?;
    // Case-insensitive Bearer prefix per RFC 9110 Section 11.6.2
    let (scheme, token_value) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return None;
    }
    let token = token_value.trim_start();

    let claims = auth_service.jwt.validate_token(token).ok()?;
    let auth_ms = claims.authenticated_ms();
    let user = AuthUser {
        user_id: claims.sub,
        email: claims.email,
        name: claims.name,
        provider: claims.provider,
        jti: claims.jti,
        session_id: None, // bearer auth has no session
    };
    Some((user, auth_ms))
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
}
