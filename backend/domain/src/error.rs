//! Shared error types for the FullStackHex API.
//!
//! All domain crates (auth, cache, storage) convert their errors to `ApiError`.
//! The api crate converts `ApiError` to JSON response.

#[cfg(feature = "api")]
use axum::http::StatusCode;
#[cfg(feature = "api")]
use axum::response::{IntoResponse, Response};
#[cfg(feature = "api")]
use serde_json::json;

/// Unified API error type.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("validation error: {0}")]
    ValidationError(String),
    #[error("payload too large: {0}")]
    PayloadTooLarge(String),
    #[error("rate limited: {0}")]
    RateLimited(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("internal error: {0}")]
    InternalError(String),
    #[error("service unavailable: {0}")]
    ServiceUnavailable(String),
}

#[cfg(feature = "cache-conv")]
impl From<cache::CacheError> for ApiError {
    fn from(e: cache::CacheError) -> Self {
        match e {
            cache::CacheError::NotConfigured => {
                ApiError::ServiceUnavailable("Redis not configured".to_string())
            }
            cache::CacheError::ConnectionFailed(msg) => {
                ApiError::ServiceUnavailable(format!("Redis connection failed: {msg}"))
            }
            cache::CacheError::CommandFailed(e) => {
                ApiError::InternalError(format!("Redis error: {e}"))
            }
            cache::CacheError::SerializationFailed(msg) => ApiError::InternalError(msg),
            cache::CacheError::SessionNotFound => {
                ApiError::Unauthorized("Session not found".to_string())
            }
            cache::CacheError::RateLimitExceeded => {
                ApiError::RateLimited("Rate limit exceeded".to_string())
            }
            cache::CacheError::BackoffBlocked {
                remaining_secs,
                count,
                label,
            } => ApiError::RateLimited(format!(
                "Too many attempts ({} failures). Try again in {} seconds ({} cooldown).",
                count, remaining_secs, label
            )),
        }
    }
}

#[cfg(feature = "sqlx-conv")]
impl ApiError {
    /// A failed query, with `message` for the client. A database that gives no
    /// connection in time is busy or down: 503, not 500, as trying again helps.
    pub fn from_query(e: &sqlx::Error, message: &str) -> Self {
        match e {
            sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed => ApiError::ServiceUnavailable(
                "The database is not available. Try again in a moment.".to_string(),
            ),
            _ => ApiError::InternalError(message.to_string()),
        }
    }
}

#[cfg(feature = "sqlx-conv")]
impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        match &e {
            sqlx::Error::RowNotFound => ApiError::NotFound(e.to_string()),
            sqlx::Error::PoolTimedOut => {
                ApiError::ServiceUnavailable("Database pool timeout".to_string())
            }
            sqlx::Error::PoolClosed => {
                ApiError::ServiceUnavailable("Database pool closed".to_string())
            }
            _ => ApiError::InternalError(format!("Database query failed: {e}")),
        }
    }
}

#[cfg(feature = "db-conv")]
impl From<db::DbError> for ApiError {
    fn from(e: db::DbError) -> Self {
        match e {
            db::DbError::NotConfigured => {
                ApiError::ServiceUnavailable("Database not configured".to_string())
            }
            db::DbError::PoolTimeout(_) => {
                ApiError::ServiceUnavailable("Database pool timeout".to_string())
            }
            db::DbError::QueryFailed(e) => ApiError::InternalError(format!("Database error: {e}")),
            db::DbError::MigrationFailed(e) => {
                ApiError::InternalError(format!("Migration error: {e}"))
            }
        }
    }
}

/// The part of a server-side error that clients may see.
///
/// Such messages have the form `what failed: why`. The reason may quote a query,
/// an internal address or another server's answer, so it only goes to the log.
#[cfg(feature = "api")]
fn public_message(message: &str) -> String {
    match message.split_once(": ") {
        Some((what_failed, _)) => {
            tracing::warn!(error = message, "request failed");
            what_failed.to_string()
        }
        None => message.to_string(),
    }
}

#[cfg(feature = "api")]
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code, message) = match &self {
            ApiError::Unauthorized(msg) => (StatusCode::UNAUTHORIZED, "UNAUTHORIZED", msg.clone()),
            ApiError::Forbidden(msg) => (StatusCode::FORBIDDEN, "FORBIDDEN", msg.clone()),
            ApiError::NotFound(msg) => (StatusCode::NOT_FOUND, "NOT_FOUND", msg.clone()),
            ApiError::ValidationError(msg) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "VALIDATION_ERROR",
                msg.clone(),
            ),
            ApiError::PayloadTooLarge(msg) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "PAYLOAD_TOO_LARGE",
                msg.clone(),
            ),
            ApiError::Conflict(msg) => (StatusCode::CONFLICT, "CONFLICT", msg.clone()),
            ApiError::RateLimited(msg) => {
                (StatusCode::TOO_MANY_REQUESTS, "RATE_LIMITED", msg.clone())
            }
            ApiError::InternalError(msg) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                public_message(msg),
            ),
            ApiError::ServiceUnavailable(msg) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                public_message(msg),
            ),
        };

        let body = json!({
            "error": {
                "code": code,
                "message": message,
            }
        });

        (status, axum::Json(body)).into_response()
    }
}

#[cfg(all(test, feature = "api"))]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn unauthorized_returns_401() {
        let err = ApiError::Unauthorized("test".to_string());
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["error"]["code"], "UNAUTHORIZED");
    }

    #[tokio::test]
    async fn validation_error_returns_422() {
        let err = ApiError::ValidationError("bad input".to_string());
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn rate_limited_returns_429() {
        let err = ApiError::RateLimited("slow down".to_string());
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn service_unavailable_returns_503() {
        let err = ApiError::ServiceUnavailable("down".to_string());
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn not_found_returns_404() {
        let err = ApiError::NotFound("missing".to_string());
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn forbidden_returns_403() {
        let err = ApiError::Forbidden("denied".to_string());
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn server_errors_do_not_reveal_the_reason() {
        for err in [
            ApiError::InternalError("Upload failed: <Error>secret</Error>".into()),
            ApiError::ServiceUnavailable("Upload failed: tcp 10.0.0.7: refused".into()),
        ] {
            let resp = err.into_response();
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["error"]["message"], "Upload failed");
        }
    }

    #[tokio::test]
    async fn internal_error_returns_500() {
        let err = ApiError::InternalError("oops".to_string());
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn conflict_returns_409() {
        let err = ApiError::Conflict("Email already registered".to_string());
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }
}

#[cfg(all(test, feature = "cache-conv"))]
mod cache_conv_tests {
    use super::ApiError;

    #[test]
    fn cache_error_not_configured_converts_to_service_unavailable() {
        let err = ApiError::from(cache::CacheError::NotConfigured);
        assert!(matches!(err, ApiError::ServiceUnavailable(_)));
    }

    #[test]
    fn cache_error_connection_failed_converts_to_service_unavailable() {
        let err = ApiError::from(cache::CacheError::ConnectionFailed("timeout".into()));
        assert!(matches!(err, ApiError::ServiceUnavailable(_)));
    }

    #[test]
    fn cache_error_backoff_blocked_converts_to_rate_limited() {
        let err = ApiError::from(cache::CacheError::BackoffBlocked {
            remaining_secs: 42,
            count: 5,
            label: "60s".into(),
        });
        assert!(matches!(err, ApiError::RateLimited(_)));
    }

    #[test]
    fn cache_error_session_not_found_converts_to_unauthorized() {
        let err = ApiError::from(cache::CacheError::SessionNotFound);
        assert!(matches!(err, ApiError::Unauthorized(_)));
    }
}

#[cfg(all(test, feature = "db-conv"))]
mod db_conv_tests {
    use super::ApiError;

    #[test]
    fn db_error_not_configured_converts_to_service_unavailable() {
        let err = ApiError::from(db::DbError::NotConfigured);
        assert!(matches!(err, ApiError::ServiceUnavailable(_)));
    }

    #[test]
    fn db_error_pool_timeout_converts_to_service_unavailable() {
        let err = ApiError::from(db::DbError::PoolTimeout(std::time::Duration::from_secs(3)));
        assert!(matches!(err, ApiError::ServiceUnavailable(_)));
    }
}

#[cfg(all(test, feature = "sqlx-conv"))]
mod sqlx_conv_tests {
    use super::ApiError;

    #[test]
    fn sqlx_error_not_found_converts_to_not_found() {
        let err = ApiError::from(sqlx::Error::RowNotFound);
        assert!(matches!(err, ApiError::NotFound(_)));
    }

    #[test]
    fn only_a_missing_connection_is_service_unavailable() {
        for e in [sqlx::Error::PoolTimedOut, sqlx::Error::PoolClosed] {
            let err = ApiError::from_query(&e, "failed");
            assert!(matches!(err, ApiError::ServiceUnavailable(_)));
        }
        let err = ApiError::from_query(&sqlx::Error::Protocol("secret".into()), "failed");
        assert!(matches!(err, ApiError::InternalError(m) if m == "failed"));
    }

    #[test]
    fn sqlx_error_pool_timed_out_converts_to_service_unavailable() {
        let err = ApiError::from(sqlx::Error::PoolTimedOut);
        assert!(matches!(err, ApiError::ServiceUnavailable(_)));
    }

    #[test]
    fn sqlx_error_database_converts_to_internal_error() {
        let err = ApiError::from(sqlx::Error::Protocol("test protocol error".into()));
        assert!(matches!(err, ApiError::InternalError(_)));
    }
}
