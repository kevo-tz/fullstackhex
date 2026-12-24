//! Authentication routes.
//!
//! POST /auth/register, POST /auth/login, POST /auth/logout,
//! POST /auth/refresh, GET /auth/me,
//! GET /auth/oauth/{provider}, GET /auth/oauth/{provider}/callback

use super::AuthService;
use super::middleware::AuthUser;
use super::password;
use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use domain::error::ApiError;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// Shared state for auth routes.
#[derive(Clone)]
pub struct AuthState {
    pub auth: Arc<AuthService>,
    pub db: sqlx::PgPool,
    pub redis: Arc<cache::RedisClient>,
    pub oauth: Arc<super::oauth::OAuthService>,
}

/// Find-or-create for OAuth logins. Updates and returns an existing row only
/// when it belongs to the same provider; otherwise returns no row.
const OAUTH_UPSERT_SQL: &str = "INSERT INTO users (id, email, name, provider, password_hash)
     VALUES ($1::uuid, $2, $3, $4, NULL)
     ON CONFLICT (email) DO UPDATE SET
       name = EXCLUDED.name
     WHERE users.provider = EXCLUDED.provider
     RETURNING id::text";

/// Extract client IP from the connection peer and proxy headers.
///
/// When `TRUST_PROXY` is set, `X-Forwarded-For`/`X-Real-IP` are trusted only if
/// the direct peer is a loopback or private address (the reverse proxy). A
/// public peer means the client reached us directly, so its forwarded headers
/// are spoofable and must be ignored. Without a peer (e.g. tests, or a server
/// started without connect-info), this falls back to "unknown".
fn client_ip(headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    if std::env::var("TRUST_PROXY").is_ok() {
        // Only trust forwarded headers when the direct peer is the reverse proxy.
        if peer.map(|a| is_proxy_peer(&a.ip())).unwrap_or(false)
            && let Some(ip) = forwarded_ip(headers)
        {
            return ip;
        }
    }
    peer.map(|a| a.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// The client IP according to proxy-added headers.
///
/// Each proxy appends the address it saw, so only the right end of
/// `X-Forwarded-For` can be trusted; everything further left is whatever the
/// client chose to send. Reading from the right, the first address that is not
/// one of our own proxies is the client.
fn forwarded_ip(headers: &HeaderMap) -> Option<String> {
    let forwarded: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .collect();
    let mut leftmost_private = None;
    for entry in forwarded.iter().rev() {
        let Ok(ip) = entry.parse::<std::net::IpAddr>() else {
            break; // not written by a proxy
        };
        if !is_proxy_peer(&ip) {
            return Some(ip.to_string());
        }
        leftmost_private = Some(ip.to_string());
    }
    // All private: a client on the local network.
    leftmost_private.or_else(|| {
        let real_ip = headers.get("x-real-ip")?.to_str().ok()?.trim();
        Some(real_ip.parse::<std::net::IpAddr>().ok()?.to_string())
    })
}

/// True when the address belongs to a reverse proxy (loopback, private, or
/// link-local), as opposed to a client connecting to us directly.
fn is_proxy_peer(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
        }
    }
}

/// Check rate limit for auth endpoints.
async fn check_rate_limit(
    redis: &cache::RedisClient,
    key: &str,
    window: Duration,
    max_requests: u64,
) -> Result<(), ApiError> {
    let result = redis.rate_limit_check(key, window, max_requests).await?;
    if !result.allowed {
        return Err(ApiError::RateLimited(format!(
            "Rate limit exceeded. Try again after {} seconds.",
            (result
                .reset_at
                .saturating_sub(domain::time::unix_timestamp_ms()))
                / 1000
        )));
    }
    Ok(())
}

/// Register request body.
#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub email: String,
    pub password: String,
    pub name: Option<String>,
}

/// Login request body.
#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
}

/// Token response.
#[derive(Debug, Serialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: u64,
    pub refresh_token: String,
    pub csrf_token: String,
    pub user: UserInfo,
}

/// User info in token response.
#[derive(Debug, Serialize)]
pub struct UserInfo {
    pub id: String,
    pub email: String,
    pub name: Option<String>,
    pub provider: String,
}

/// Whether PostgreSQL can hold `value` in a `VARCHAR(255)`: text columns count
/// characters and reject NUL.
fn fits_varchar_255(value: &str) -> bool {
    value.chars().count() <= 255 && !value.contains('\0')
}

fn validate_email(email: &str) -> Result<(), ApiError> {
    if !email.contains('@') || !fits_varchar_255(email) {
        return Err(ApiError::ValidationError("Invalid email".to_string()));
    }
    Ok(())
}

fn validate_password(password: &str) -> Result<(), ApiError> {
    if password.len() < 8 {
        return Err(ApiError::ValidationError(
            "Password must be at least 8 characters".to_string(),
        ));
    }
    if password.len() > 1024 {
        return Err(ApiError::ValidationError(
            "Password must be at most 1024 characters".to_string(),
        ));
    }
    Ok(())
}

/// Validate registration request fields.
pub(crate) fn validate_registration(body: &RegisterRequest) -> Result<(), ApiError> {
    validate_email(&body.email)?;
    validate_password(&body.password)?;
    if !body.name.as_deref().is_none_or(fits_varchar_255) {
        return Err(ApiError::ValidationError(
            "Name must be at most 255 characters".to_string(),
        ));
    }
    Ok(())
}

/// The `Cookie` header, or an empty string.
fn cookie_header(headers: &HeaderMap) -> &str {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// Sign a user in: new access token, refresh token and session, with the
/// cookies that carry them.
///
/// `auth_ms` is a time (Unix ms) before the credential was looked up: the
/// password hash, the OAuth code, or for a refresh the login it continues.
/// A password reset or account deletion since then makes it worthless, also one
/// that runs at the same time as this request.
///
/// # Errors
///
/// Returns `Unauthorized` if the user's tokens were revoked since `auth_ms`.
async fn issue_tokens(
    state: &AuthState,
    user: UserInfo,
    auth_ms: u64,
) -> Result<(HeaderMap, TokenResponse), ApiError> {
    let config = &state.auth.config;
    let access_token = state.auth.jwt.create_token_for_login(
        &user.id,
        &user.email,
        user.name.as_deref(),
        &user.provider,
        auth_ms,
    )?;

    let mut refresh_token_bytes = [0u8; 32];
    getrandom::fill(&mut refresh_token_bytes)
        .map_err(|e| ApiError::InternalError(format!("failed to generate refresh token: {e}")))?;
    let refresh_token = hex::encode(refresh_token_bytes);
    // The time of the login lets `refresh` refuse tokens from before a revocation.
    let refresh_value = format!("{}|{auth_ms}", user.id);

    let session = cache::session::Session {
        user_id: user.id.clone(),
        email: user.email.clone(),
        name: user.name.clone(),
        provider: user.provider.clone(),
        created_at: domain::time::unix_timestamp_secs(),
    };
    let ((), session_id) = tokio::try_join!(
        state.redis.cache_set(
            "refresh",
            &refresh_token,
            &refresh_value,
            Duration::from_secs(config.refresh_expiry),
        ),
        state
            .redis
            .session_create(&session, Duration::from_secs(config.jwt_expiry)),
    )?;

    // Tokens carry `auth_ms` and are refused by it, but a session does not. So
    // look only now that it is stored: a revocation that this read misses comes
    // later, and then destroys the session itself.
    if revoked_since(state, &user.id, auth_ms).await? {
        state.redis.cache_delete("refresh", &refresh_token).await?;
        state.redis.session_destroy(&session_id).await?;
        return Err(ApiError::Unauthorized("Invalid credentials".to_string()));
    }

    let mut headers = HeaderMap::new();
    let csrf_token = super::cookies::set_auth_cookies(
        &mut headers,
        &access_token,
        &refresh_token,
        &session_id,
        config.jwt_expiry,
        config.refresh_expiry,
        config.cookie_secure,
    )?;

    Ok((
        headers,
        TokenResponse {
            access_token,
            refresh_token,
            token_type: "Bearer".to_string(),
            expires_in: config.jwt_expiry,
            csrf_token,
            user,
        },
    ))
}

const INTERNAL: &str = "Internal server error";

/// For `map_err` after a query: logs the reason under `context` and answers
/// `message`, or 503 when the database is busy or down.
fn query_failed(
    context: &'static str,
    message: &'static str,
) -> impl FnOnce(sqlx::Error) -> ApiError {
    move |e| {
        tracing::error!(error = %e, "{context}");
        ApiError::from_query(&e, message)
    }
}

/// Whether the user's tokens were revoked at or after `auth_ms`.
async fn revoked_since(state: &AuthState, user_id: &str, auth_ms: u64) -> Result<bool, ApiError> {
    let revoked_at = state.redis.user_tokens_revoked_at(user_id).await?;
    Ok(revoked_at.is_some_and(|revoked_at| auth_ms <= revoked_at))
}

/// Split a stored refresh-token value into user ID and time of login (Unix ms).
/// Values written before that time was added carry none and count as oldest.
fn parse_refresh_value(value: &str) -> (&str, u64) {
    match value.split_once('|') {
        Some((user_id, auth_ms)) => (user_id, auth_ms.parse().unwrap_or(0)),
        None => (value, 0),
    }
}

/// Refuse the access tokens of this request from now on: the bearer token and
/// the one in the `access_token` cookie.
async fn blacklist_access_tokens(
    state: &AuthState,
    auth_user: Option<&AuthUser>,
    cookies: &str,
) -> Result<(), ApiError> {
    let cookie_jti = super::cookies::parse_cookie_value(cookies, "access_token")
        .and_then(|t| state.auth.jwt.validate_token(t).ok())
        .map(|claims| claims.jti);
    // A token is accepted for 60 s after it expires, and the clock of the server
    // that issued it may be ahead: keep its ID longer than that.
    let ttl = Duration::from_secs(state.auth.config.jwt_expiry + 120);
    for jti in [auth_user.map(|u| &u.jti), cookie_jti.as_ref()]
        .into_iter()
        .flatten()
        .filter(|jti| !jti.is_empty())
    {
        state.redis.cache_set("blacklist", jti, &true, ttl).await?;
    }
    Ok(())
}

/// Invalidate every token and session the user has.
async fn revoke_all(state: &AuthState, user_id: &str) -> Result<(), ApiError> {
    let config = &state.auth.config;
    let ttl = Duration::from_secs(config.refresh_expiry.max(config.jwt_expiry));
    let revoked = state.redis.revoke_user_tokens(user_id, ttl).await;
    state.redis.session_destroy_all_for_user(user_id).await;
    Ok(revoked?)
}

/// POST /auth/register — create user with email/password, return JWT.
///
/// # Errors
///
/// Returns `ValidationError` if email is invalid, password is weak, or user already exists.
/// Returns `InternalError` on database or token generation failure.
pub async fn register(
    State(state): State<AuthState>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(body): Json<RegisterRequest>,
) -> Result<impl IntoResponse, ApiError> {
    // Rate limit by IP (configurable, default: 5 per 15 minutes)
    let ip = client_ip(&headers, peer.map(|Extension(ConnectInfo(addr))| addr));
    check_rate_limit(
        &state.redis,
        &format!("register:{ip}"),
        Duration::from_secs(state.auth.config.rate_limits.register_window_secs),
        state.auth.config.rate_limits.register_max,
    )
    .await?;

    validate_registration(&body)?;

    // Check if user exists
    let existing: Option<(String,)> = sqlx::query_as("SELECT id::text FROM users WHERE email = $1")
        .bind(&body.email)
        .fetch_optional(&state.db)
        .await
        .map_err(query_failed("database query failed", INTERNAL))?;

    if existing.is_some() {
        return Err(ApiError::Conflict("Email already registered".to_string()));
    }

    // Hash password (Argon2 is CPU-bound — run off the async runtime)
    let password = body.password.clone();
    let password_hash = tokio::task::spawn_blocking(move || password::hash_password(&password))
        .await
        .map_err(|e| ApiError::InternalError(format!("Password hashing task failed: {e}")))??;

    // Insert user. The email column has a UNIQUE constraint; the SELECT above is
    // only a fast path — a concurrent registration racing for the same email
    // surfaces here as a unique violation, mapped back to 409 instead of 500.
    let user_id: String = sqlx::query_scalar(
        "INSERT INTO users (email, name, provider, password_hash) VALUES ($1, $2, 'local', $3) RETURNING id::text",
    )
    .bind(&body.email)
    .bind(&body.name)
    .bind(&password_hash)
    .fetch_one(&state.db)
    .await
    .map_err(|e| {
            if e.as_database_error()
                .map(|d| d.is_unique_violation())
                .unwrap_or(false)
            {
                return ApiError::Conflict("Email already registered".to_string());
            }
            query_failed("database query failed", INTERNAL)(e)
        })?;

    let (headers, response) = issue_tokens(
        &state,
        UserInfo {
            id: user_id,
            email: body.email,
            name: body.name,
            provider: "local".to_string(),
        },
        domain::time::unix_timestamp_ms(),
    )
    .await?;

    Ok((StatusCode::CREATED, headers, Json(response)))
}

/// POST /auth/login — authenticate with email/password, return JWT.
///
/// # Errors
///
/// Returns `Unauthorized` for invalid credentials or rate-limited requests.
/// Returns `InternalError` on database or token generation failure.
pub async fn login(
    State(state): State<AuthState>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(body): Json<LoginRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let ip = client_ip(&headers, peer.map(|Extension(ConnectInfo(addr))| addr));

    // Progressive brute-force backoff by IP + email/IP rate limits. The three
    // Lua EVALs hit independent keys, so run them concurrently.
    let email_key = format!("login:email:{}", body.email);
    let ip_key = format!("login:ip:{ip}");
    let email_window = Duration::from_secs(state.auth.config.rate_limits.login_email_window_secs);
    let email_max = state.auth.config.rate_limits.login_email_max;
    let ip_window = Duration::from_secs(state.auth.config.rate_limits.login_ip_window_secs);
    let ip_max = state.auth.config.rate_limits.login_ip_max;

    let (backoff, email_limit, ip_limit) = tokio::join!(
        state.redis.backoff_check(&ip, "login"),
        check_rate_limit(&state.redis, &email_key, email_window, email_max),
        check_rate_limit(&state.redis, &ip_key, ip_window, ip_max),
    );

    match backoff {
        Ok(()) => {}
        Err(cache::CacheError::BackoffBlocked {
            remaining_secs,
            count,
            label,
        }) => {
            return Err(ApiError::RateLimited(format!(
                "Too many login attempts ({} failures). Try again in {} seconds ({} cooldown).",
                count, remaining_secs, label
            )));
        }
        Err(e) => {
            return Err(ApiError::InternalError(format!(
                "Backoff check failed: {e}"
            )));
        }
    }

    email_limit?;
    ip_limit?;

    // Before the password hash is read, see `issue_tokens`
    let auth_ms = domain::time::unix_timestamp_ms();

    // Find user. An email no account can have needs no query (and would fail it).
    #[allow(clippy::type_complexity)]
    let user: Option<(String, String, Option<String>, String, Option<String>)> =
        if validate_email(&body.email).is_ok() {
            sqlx::query_as(
                "SELECT id::text, email, name, provider, password_hash FROM users WHERE email = $1",
            )
            .bind(&body.email)
            .fetch_optional(&state.db)
            .await
            .map_err(query_failed("database query failed", INTERNAL))?
        } else {
            None
        };

    let (user_id, email, name, provider, password_hash) = match user {
        Some(u) => u,
        None => {
            if let Err(e) = state.redis.backoff_increment(&ip, "login").await {
                tracing::warn!(ip = %ip, error = %e, "backoff_increment failed");
            }
            return Err(ApiError::Unauthorized("Invalid credentials".to_string()));
        }
    };

    // Verify password
    let hash = match password_hash {
        Some(h) => h,
        None => {
            if let Err(e) = state.redis.backoff_increment(&ip, "login").await {
                tracing::warn!(ip = %ip, error = %e, "backoff_increment failed");
            }
            return Err(ApiError::Unauthorized("Invalid credentials".to_string()));
        }
    };

    // Argon2 verify is CPU-bound — run off the async runtime
    let password = body.password.clone();
    if !tokio::task::spawn_blocking(move || password::verify_password(&password, &hash))
        .await
        .map_err(|e| ApiError::InternalError(format!("Password verification task failed: {e}")))??
    {
        if let Err(e) = state.redis.backoff_increment(&ip, "login").await {
            tracing::warn!(ip = %ip, error = %e, "backoff_increment failed");
        }
        return Err(ApiError::Unauthorized("Invalid credentials".to_string()));
    }

    let (headers, response) = issue_tokens(
        &state,
        UserInfo {
            id: user_id,
            email,
            name,
            provider,
        },
        auth_ms,
    )
    .await?;

    Ok((headers, Json(response)))
}

/// POST /auth/logout — destroy session, blacklist tokens, delete refresh token.
///
/// Covers what the client names (bearer token, `refresh_token` in the body) and
/// what the browser holds in cookies. A refresh token is enough: the access
/// token has usually expired when somebody returns to an idle page to log out.
///
/// # Errors
///
/// Returns `Unauthorized` without a valid login and without a refresh token,
/// and `InternalError` if Redis operations fail.
pub async fn logout(
    State(state): State<AuthState>,
    auth_user: Option<Extension<AuthUser>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<impl IntoResponse, ApiError> {
    use super::cookies::parse_cookie_value;
    let cookies = cookie_header(&headers);
    let auth_user = auth_user.map(|Extension(user)| user);

    let named = refresh_token_in(&body)?;
    let held = parse_cookie_value(cookies, "refresh_token").filter(|token| !token.is_empty());
    // The cookies are SameSite=Lax, so another site's POST has neither: it must
    // not be able to clear them.
    if auth_user.is_none() && named.is_none() && held.is_none() {
        return Err(ApiError::Unauthorized(
            "Authentication required".to_string(),
        ));
    }

    // Delete the refresh tokens from Redis so they cannot be reused
    for token in [named.as_deref(), held].into_iter().flatten() {
        state.redis.cache_delete("refresh", token).await?;
    }

    blacklist_access_tokens(&state, auth_user.as_ref(), cookies).await?;

    // Destroy the cookie's session, also when a bearer header did the login
    if let Some(session_id) = parse_cookie_value(cookies, "session") {
        // Best-effort: session might already be expired or destroyed
        if let Err(e) = state.redis.session_destroy(session_id).await {
            tracing::warn!(error = %e, "session_destroy failed");
        }
    }

    match &auth_user {
        Some(user) => {
            tracing::info!(user_id = %user.user_id, jti = %user.jti, "user logged out");
        }
        None => tracing::info!("logged out with a refresh token only"),
    }

    let mut headers = HeaderMap::new();
    super::cookies::clear_auth_cookies(&mut headers, state.auth.config.cookie_secure)?;
    Ok((StatusCode::NO_CONTENT, headers))
}

/// Refresh token request.
#[derive(Debug, Deserialize)]
pub struct RefreshRequest {
    #[serde(default)]
    pub refresh_token: String,
}

/// The refresh token named in an optional JSON body.
///
/// Browsers hold the token in a cookie and send an empty body, some with a JSON
/// content type; `Option<Json<_>>` answers that with 400.
fn refresh_token_in(body: &[u8]) -> Result<Option<String>, ApiError> {
    if body.is_empty() {
        return Ok(None);
    }
    let request: RefreshRequest = serde_json::from_slice(body)
        .map_err(|e| ApiError::ValidationError(format!("Invalid JSON body: {e}")))?;
    Ok(Some(request.refresh_token).filter(|token| !token.is_empty()))
}

/// Forgot-password request body.
#[derive(Debug, Deserialize)]
pub struct ForgotPasswordRequest {
    pub email: String,
}

/// Reset-password request body.
#[derive(Debug, Deserialize)]
pub struct ResetPasswordRequest {
    pub token: String,
    pub password: String,
}

const RESET_TOKEN_TTL_SECS: u64 = 3600; // 1 hour

/// POST /auth/forgot-password — generate a password reset token.
///
/// Always returns 202 to prevent email enumeration. If the email exists,
/// a reset token is stored in Redis with a 1-hour TTL and the reset URL
/// is logged server-side.
pub async fn forgot_password(
    State(state): State<AuthState>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(body): Json<ForgotPasswordRequest>,
) -> Result<impl IntoResponse, ApiError> {
    // Rate limit by IP
    let ip = client_ip(&headers, peer.map(|Extension(ConnectInfo(addr))| addr));
    check_rate_limit(
        &state.redis,
        &format!("forgot:{ip}"),
        Duration::from_secs(state.auth.config.rate_limits.forgot_window_secs),
        state.auth.config.rate_limits.forgot_max,
    )
    .await?;

    validate_email(&body.email)?;

    // Look up user by email
    let user: Option<(String,)> = sqlx::query_as("SELECT id::text FROM users WHERE email = $1")
        .bind(&body.email)
        .fetch_optional(&state.db)
        .await
        .map_err(query_failed("forgot-password query failed", INTERNAL))?;

    if let Some((user_id,)) = user {
        // Generate reset token and store in Redis with TTL
        let reset_token = uuid::Uuid::new_v4().to_string();
        state
            .redis
            .cache_set(
                "reset",
                &reset_token,
                &user_id,
                std::time::Duration::from_secs(RESET_TOKEN_TTL_SECS),
            )
            .await?;

        // Do NOT log the reset token itself — it would let anyone with log
        // access reset the user's password. The dev-mode URL below is the only
        // place the token is emitted, and only outside PRODUCTION.
        tracing::info!(user_id = %user_id, "password reset token generated");

        // In development, log the reset URL for testing
        if std::env::var("PRODUCTION").is_err() {
            tracing::info!(
                reset_token = %reset_token,
                "dev mode: password reset URL: /reset-password?token={reset_token}"
            );
        }
    }

    let resp = serde_json::json!({
        "message": "If the email exists, a reset link has been generated",
    });

    // Always return 202 to prevent email enumeration
    Ok((StatusCode::ACCEPTED, Json(resp)))
}

/// POST /auth/reset-password — reset password using a reset token.
///
/// Validates and consumes the token, updates the password hash, and revokes
/// every session, access token and refresh token issued before the reset.
pub async fn reset_password(
    State(state): State<AuthState>,
    Json(body): Json<ResetPasswordRequest>,
) -> Result<impl IntoResponse, ApiError> {
    validate_password(&body.password)?;

    if body.token.is_empty() {
        return Err(ApiError::ValidationError(
            "Reset token is required".to_string(),
        ));
    }

    // Look the token up first, so that a made-up one costs no Argon2 run
    let invalid = || ApiError::Unauthorized("Invalid or expired reset token".to_string());
    state
        .redis
        .cache_get::<String>("reset", &body.token)
        .await?
        .ok_or_else(invalid)?;

    // Hash the new password (Argon2 is CPU-bound — run off the async runtime)
    let password = body.password.clone();
    let password_hash = tokio::task::spawn_blocking(move || password::hash_password(&password))
        .await
        .map_err(|e| ApiError::InternalError(format!("Password hashing task failed: {e}")))??;

    // First a database connection, so that a busy database (503) leaves the
    // token for another try
    let mut db = (state.db.acquire().await)
        .map_err(query_failed("no connection for a password reset", INTERNAL))?;

    // Consume the token: of several requests racing with it, only one gets here
    let user_id: String = state
        .redis
        .cache_get_delete("reset", &body.token)
        .await?
        .ok_or_else(invalid)?;

    // Update password in DB (only local provider users — OAuth users don't have password_hash)
    let result = sqlx::query(
        "UPDATE users SET password_hash = $1, updated_at = NOW() WHERE id = $2::uuid AND provider = 'local'",
    )
    .bind(&password_hash)
    .bind(&user_id)
    .execute(&mut *db)
    .await
    .map_err(query_failed("reset-password update failed", INTERNAL))?;
    drop(db);

    if result.rows_affected() == 0 {
        return Err(ApiError::Unauthorized(
            "Cannot reset password for OAuth-linked accounts".to_string(),
        ));
    }

    // Whoever was signed in before the reset must sign in again
    revoke_all(&state, &user_id).await?;

    tracing::info!(user_id = %user_id, "password reset completed");

    Ok(Json(
        serde_json::json!({ "message": "Password updated successfully" }),
    ))
}

/// POST /auth/refresh — refresh access token using refresh token.
///
/// # Errors
///
/// Returns `Unauthorized` if refresh token is invalid, expired, or not found.
/// Returns `InternalError` on database or token generation failure.
pub async fn refresh(
    State(state): State<AuthState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(HeaderMap, Json<TokenResponse>), ApiError> {
    // Read refresh token from JSON body first, fall back to cookie
    let named = refresh_token_in(&body)?;
    let refresh_token_str = named
        .as_deref()
        .or_else(|| super::cookies::parse_cookie_value(cookie_header(&headers), "refresh_token"))
        .ok_or_else(|| ApiError::Unauthorized("Invalid or expired refresh token".to_string()))?;

    let refused = || {
        metrics::counter!("token_refresh_total", "status" => "failure").increment(1);
        ApiError::Unauthorized("Invalid or expired refresh token".to_string())
    };

    // Look the token up first, so that a made-up one costs no database
    // connection. Then take the connection before the token is used up, so that
    // a busy database (503) leaves it for another try.
    state
        .redis
        .cache_get::<String>("refresh", refresh_token_str)
        .await?
        .ok_or_else(refused)?;
    let mut db = (state.db.acquire().await)
        .map_err(query_failed("no connection for a token refresh", INTERNAL))?;

    // Atomically read and delete the refresh token (prevents token family leak)
    let stored = state
        .redis
        .refresh_token_rotate(refresh_token_str)
        .await?
        .ok_or_else(refused)?;
    let (user_id, auth_ms) = parse_refresh_value(&stored);
    if revoked_since(&state, user_id, auth_ms).await? {
        return Err(refused());
    }

    // Get user info
    let user: Option<(String, String, Option<String>, String)> =
        sqlx::query_as("SELECT id::text, email, name, provider FROM users WHERE id = $1::uuid")
            .bind(user_id)
            .fetch_optional(&mut *db)
            .await
            .map_err(query_failed("database query failed", INTERNAL))?;
    drop(db);

    let (user_id, email, name, provider) =
        user.ok_or_else(|| ApiError::Unauthorized("Invalid credentials".to_string()))?;

    // A new session too: the browser's cookie auth runs on the session cookie,
    // which expires together with the access token.
    let (resp_headers, response) = issue_tokens(
        &state,
        UserInfo {
            id: user_id,
            email,
            name,
            provider,
        },
        auth_ms,
    )
    .await?;

    metrics::counter!("token_refresh_total", "status" => "success").increment(1);

    Ok((resp_headers, Json(response)))
}

/// List configured OAuth providers from the auth config.
fn list_providers(config: &super::AuthConfig) -> Vec<&'static str> {
    let mut list: Vec<&str> = Vec::new();
    if config.google_client_id.is_some() {
        list.push("google");
    }
    if config.github_client_id.is_some() {
        list.push("github");
    }
    list
}

/// GET /auth/providers — list configured OAuth providers.
pub async fn providers(State(state): State<AuthState>) -> impl IntoResponse {
    Json(serde_json::json!({ "providers": list_providers(&state.auth.config) }))
}

/// GET /auth/me — return current user info.
///
/// # Errors
///
/// Returns `Unauthorized` if auth token is missing, invalid, or expired.
pub async fn me(auth_user: AuthUser) -> impl IntoResponse {
    Json(serde_json::json!({
        "user_id": auth_user.user_id,
        "email": auth_user.email,
        "name": auth_user.name,
        "provider": auth_user.provider,
    }))
}

/// DELETE /auth/me — delete the authenticated user's account.
///
/// Removes the user from the database (their notes go with them: `ON DELETE
/// CASCADE`), then revokes every token and session they had, on all devices.
/// Returns 204 on success. Subsequent calls with the old tokens return 401.
///
/// # Errors
///
/// Returns `Unauthorized` if auth token is missing, invalid, or expired.
/// Returns `InternalError` on database failure; nothing has changed then.
pub async fn delete_account(
    State(state): State<AuthState>,
    auth_user: AuthUser,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let result = sqlx::query("DELETE FROM users WHERE id = $1::uuid")
        .bind(&auth_user.user_id)
        .execute(&state.db)
        .await
        .map_err(query_failed(
            "delete user failed",
            "Failed to delete account",
        ))?;

    // The account is gone either way, so a Redis failure must not be reported
    // as a failed deletion.
    // The tokens of this request also end by their ID, whatever the clock of
    // the server that issued them says.
    let revoked = revoke_all(&state, &auth_user.user_id).await;
    let blacklisted =
        blacklist_access_tokens(&state, Some(&auth_user), cookie_header(&headers)).await;
    if let Err(e) = revoked.and(blacklisted) {
        tracing::error!(user_id = %auth_user.user_id, error = %e, "token revocation failed after account deletion");
    }

    if result.rows_affected() == 0 {
        return Err(ApiError::NotFound("User not found".to_string()));
    }

    tracing::info!(user_id = %auth_user.user_id, "account deleted");
    let mut headers = HeaderMap::new();
    super::cookies::clear_auth_cookies(&mut headers, state.auth.config.cookie_secure)?;
    Ok((StatusCode::NO_CONTENT, headers))
}

/// Cookie that ties an OAuth login to the browser that started it.
const OAUTH_STATE_COOKIE: &str = "oauth_state";

/// How long a started OAuth login may take.
const OAUTH_STATE_TTL_SECS: u64 = 600;

/// The callback URL for `provider`; the same one is needed to start the login
/// and to exchange the code.
fn oauth_callback_url(
    state: &AuthState,
    provider: &super::oauth::OAuthProvider,
) -> Result<String, ApiError> {
    let base = state
        .auth
        .config
        .oauth_redirect_url
        .as_deref()
        .ok_or_else(|| ApiError::InternalError("OAUTH_REDIRECT_URL not configured".to_string()))?;
    Ok(super::oauth::callback_url(base, provider))
}

/// GET /auth/oauth/{provider} — redirect to OAuth provider.
pub async fn oauth_redirect(
    State(state): State<AuthState>,
    Path(provider): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let provider = parse_provider(&provider)?;

    if !state.oauth.is_configured(&provider) {
        return Err(ApiError::ServiceUnavailable(format!(
            "{provider} OAuth not configured"
        )));
    }

    let redirect_url = oauth_callback_url(&state, &provider)?;
    let (url, csrf) = state.oauth.get_redirect_url(&provider, &redirect_url)?;

    state
        .redis
        .cache_set(
            "oauth_csrf",
            csrf.secret(),
            &provider.to_string(),
            Duration::from_secs(OAUTH_STATE_TTL_SECS),
        )
        .await?;

    let mut headers = HeaderMap::new();
    super::cookies::set_cookie(
        &mut headers,
        OAUTH_STATE_COOKIE,
        csrf.secret(),
        OAUTH_STATE_TTL_SECS,
        true,
        state.auth.config.cookie_secure,
    )?;
    let location = url
        .parse()
        .map_err(|_| ApiError::InternalError("invalid provider URL".to_string()))?;
    headers.insert(header::LOCATION, location);
    Ok((StatusCode::FOUND, headers))
}

/// OAuth callback query parameters. The provider sends `error` instead of
/// `code` when the user cancels.
#[derive(Debug, Deserialize)]
pub struct OAuthCallbackQuery {
    pub code: Option<String>,
    pub state: String,
}

/// GET /auth/oauth/{provider}/callback — handle OAuth callback.
///
/// A browser arrives here by a redirect from the provider, so it is sent on to
/// the frontend: `/` when signed in, `/login?error=…` otherwise. Clients that do
/// not ask for HTML get the tokens, or the error, as JSON.
pub async fn oauth_callback(
    State(state): State<AuthState>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Path(provider): Path<String>,
    Query(query): Query<OAuthCallbackQuery>,
) -> Response {
    let wants_html = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/html"));
    let ip = client_ip(&headers, peer.map(|Extension(ConnectInfo(addr))| addr));

    let result = complete_oauth(&state, &headers, &ip, &provider, query).await;
    if !wants_html {
        return match result {
            Ok((cookies, body)) => (StatusCode::OK, cookies, Json(body)).into_response(),
            Err(e) => e.into_response(),
        };
    }
    let (cookies, path) = match result {
        Ok((cookies, _)) => (cookies, "/"),
        Err(ApiError::Conflict(_)) => (HeaderMap::new(), "/login?error=oauth_account_exists"),
        Err(e) => {
            tracing::warn!(error = %e, "OAuth login failed");
            (HeaderMap::new(), "/login?error=oauth_failed")
        }
    };
    // ALLOWED_ORIGIN is the frontend's origin. Unset means that it shares ours.
    let origin = std::env::var("ALLOWED_ORIGIN").unwrap_or_default();
    let location = format!("{}{path}", origin.trim_end_matches('/'));
    (
        StatusCode::SEE_OTHER,
        cookies,
        [(header::LOCATION, location)],
    )
        .into_response()
}

async fn complete_oauth(
    state: &AuthState,
    headers: &HeaderMap,
    ip: &str,
    provider: &str,
    query: OAuthCallbackQuery,
) -> Result<(HeaderMap, TokenResponse), ApiError> {
    let provider = parse_provider(provider)?;

    // Rate limit by IP
    check_rate_limit(
        &state.redis,
        &format!("oauth_callback:{ip}"),
        Duration::from_secs(state.auth.config.rate_limits.oauth_callback_window_secs),
        state.auth.config.rate_limits.oauth_callback_max,
    )
    .await?;

    // The login must finish in the browser that started it. Otherwise an
    // attacker could have a victim open the attacker's own callback link and
    // end up signed in to the attacker's account.
    let started_here =
        super::cookies::parse_cookie_value(cookie_header(headers), OAUTH_STATE_COOKIE)
            .is_some_and(|c| super::util::constant_time_str_eq(c, &query.state));
    let invalid = || ApiError::Unauthorized("Invalid or expired OAuth state".to_string());
    if !started_here {
        return Err(invalid());
    }

    // Validate CSRF state token — atomic GETDEL prevents replay attacks
    // even when multiple callbacks race for the same state value
    let stored_provider: String = state
        .redis
        .cache_get_delete("oauth_csrf", &query.state)
        .await?
        .ok_or_else(invalid)?;
    if stored_provider != provider.to_string() {
        return Err(ApiError::Unauthorized(
            "OAuth provider mismatch".to_string(),
        ));
    }

    let code = query
        .code
        .ok_or_else(|| ApiError::Unauthorized("OAuth login was cancelled".to_string()))?;

    // Exchange code for access token
    let auth_ms = domain::time::unix_timestamp_ms();
    let redirect_url = oauth_callback_url(state, &provider)?;
    let user_info = state
        .oauth
        .exchange_code(&provider, &code, &redirect_url)
        .await
        .map_err(|e| {
            tracing::warn!(provider = %provider, error = %e, "OAuth code exchange failed");
            ApiError::Unauthorized("OAuth authentication failed".to_string())
        })?;
    let name: Option<String> = user_info.name.map(|n| n.chars().take(255).collect());

    // Find or create user (UPSERT to handle concurrent OAuth callbacks).
    // An existing account is only signed into when it was created with this
    // same provider: the conditional DO UPDATE returns no row for an account
    // that belongs to another provider or to a local password, so an OAuth
    // identity can never take over an account it did not create.
    let id = uuid::Uuid::new_v4().to_string();
    let user_id = sqlx::query_scalar::<_, String>(OAUTH_UPSERT_SQL)
    .bind(&id)
    .bind(&user_info.email)
    .bind(&name)
    .bind(provider.to_string())
    .fetch_optional(&state.db)
    .await
    .map_err(query_failed("database query failed during OAuth callback", INTERNAL))?
    .ok_or_else(|| {
        tracing::warn!(provider = %provider, "OAuth email belongs to an account with another sign-in method");
        ApiError::Conflict(
            "An account with this email already exists. Sign in with the method you used to create it."
                .to_string(),
        )
    })?;

    let (mut cookies, response) = issue_tokens(
        state,
        UserInfo {
            id: user_id,
            email: user_info.email,
            name,
            provider: provider.to_string(),
        },
        auth_ms,
    )
    .await?;
    super::cookies::set_cookie(
        &mut cookies,
        OAUTH_STATE_COOKIE,
        "",
        0,
        true,
        state.auth.config.cookie_secure,
    )?;

    metrics::counter!("oauth_callbacks_total", "provider" => provider.to_string()).increment(1);
    Ok((cookies, response))
}

fn parse_provider(s: &str) -> Result<super::oauth::OAuthProvider, ApiError> {
    match s.to_lowercase().as_str() {
        "google" => Ok(super::oauth::OAuthProvider::Google),
        "github" => Ok(super::oauth::OAuthProvider::GitHub),
        _ => Err(ApiError::ValidationError(format!(
            "Unknown OAuth provider: {s}"
        ))),
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;

    /// Real-DB check of the OAuth find-or-create rule: same provider signs in,
    /// any other existing account (local password or another provider) yields
    /// no row, which the callback turns into 409.
    #[tokio::test]
    async fn oauth_upsert_only_matches_same_provider() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            assert!(
                std::env::var_os("REQUIRE_SERVICES").is_none(),
                "required test service unavailable (REQUIRE_SERVICES is set)"
            );
            eprintln!("SKIP: DATABASE_URL not set");
            return;
        };
        let pool = sqlx::PgPool::connect(&url).await.expect("connect");
        let email = format!("oauth-link-{}@example.com", uuid::Uuid::new_v4());
        let upsert = |provider: &'static str| {
            let pool = pool.clone();
            let email = email.clone();
            async move {
                sqlx::query_scalar::<_, String>(OAUTH_UPSERT_SQL)
                    .bind(uuid::Uuid::new_v4().to_string())
                    .bind(&email)
                    .bind(Some("N"))
                    .bind(provider)
                    .fetch_optional(&pool)
                    .await
                    .expect("query")
            }
        };
        let first = upsert("github").await.expect("new user created");
        assert_eq!(upsert("github").await, Some(first.clone()));
        assert_eq!(upsert("google").await, None);

        let local = format!("oauth-local-{}@example.com", uuid::Uuid::new_v4());
        sqlx::query(
            "INSERT INTO users (id, email, name, provider, password_hash) VALUES ($1::uuid, $2, NULL, 'local', 'x')",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&local)
        .execute(&pool)
        .await
        .expect("seed local user");
        let hijack = sqlx::query_scalar::<_, String>(OAUTH_UPSERT_SQL)
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(&local)
            .bind(Some("N"))
            .bind("google")
            .fetch_optional(&pool)
            .await
            .expect("query");
        assert_eq!(
            hijack, None,
            "OAuth must not sign into a local-password account"
        );

        sqlx::query("DELETE FROM users WHERE email = ANY($1)")
            .bind(vec![email, local])
            .execute(&pool)
            .await
            .expect("cleanup");
    }
    use serial_test::serial;

    #[test]
    fn client_ip_ignores_forwarded_without_trust_proxy() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "192.168.1.1, 10.0.0.1".parse().unwrap());
        // Without TRUST_PROXY, forwarded headers are ignored; a real peer is
        // used directly instead of collapsing to "unknown".
        let peer: SocketAddr = "203.0.113.9:4000".parse().unwrap();
        assert_eq!(client_ip(&headers, Some(peer)), "203.0.113.9");
    }

    #[test]
    #[serial]
    fn client_ip_trusts_forwarded_when_peer_is_proxy() {
        unsafe { std::env::set_var("TRUST_PROXY", "true") };
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "192.168.1.1, 10.0.0.1".parse().unwrap());
        let peer: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        assert_eq!(client_ip(&headers, Some(peer)), "192.168.1.1");
        unsafe { std::env::remove_var("TRUST_PROXY") };
    }

    #[test]
    #[serial]
    fn client_ip_ignores_forwarded_from_public_peer() {
        unsafe { std::env::set_var("TRUST_PROXY", "true") };
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "192.168.1.1".parse().unwrap());
        // A public peer means the client reached us directly — the forwarded
        // header is spoofable and must be ignored.
        let peer: SocketAddr = "8.8.8.8:1234".parse().unwrap();
        assert_eq!(client_ip(&headers, Some(peer)), "8.8.8.8");
        unsafe { std::env::remove_var("TRUST_PROXY") };
    }

    #[test]
    fn client_ip_from_x_real_ip() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", "10.0.0.2".parse().unwrap());
        assert_eq!(client_ip(&headers, None), "unknown");
    }

    #[test]
    fn client_ip_defaults_to_unknown() {
        let headers = HeaderMap::new();
        assert_eq!(client_ip(&headers, None), "unknown");
    }

    #[test]
    fn parse_provider_google() {
        assert!(matches!(
            parse_provider("google"),
            Ok(super::super::oauth::OAuthProvider::Google)
        ));
    }

    #[test]
    fn parse_provider_github() {
        assert!(matches!(
            parse_provider("github"),
            Ok(super::super::oauth::OAuthProvider::GitHub)
        ));
    }

    #[test]
    fn parse_provider_invalid() {
        assert!(parse_provider("invalid").is_err());
    }

    #[tokio::test]
    async fn me_handler_returns_user_info() {
        let auth_user = AuthUser {
            user_id: "user-123".to_string(),
            email: "test@example.com".to_string(),
            name: Some("Test User".to_string()),
            provider: "local".to_string(),
            jti: "test-jti-1".to_string(),
            session_id: None,
        };
        let response = me(auth_user).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["user_id"], "user-123");
        assert_eq!(json["email"], "test@example.com");
        assert_eq!(json["name"], "Test User");
        assert_eq!(json["provider"], "local");
    }

    #[tokio::test]
    async fn me_handler_returns_user_info_without_name() {
        let auth_user = AuthUser {
            user_id: "user-456".to_string(),
            email: "anon@example.com".to_string(),
            name: None,
            provider: "google".to_string(),
            jti: "test-jti-2".to_string(),
            session_id: None,
        };
        let response = me(auth_user).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["user_id"], "user-456");
        assert_eq!(json["email"], "anon@example.com");
        assert!(json["name"].is_null());
        assert_eq!(json["provider"], "google");
    }

    #[test]
    fn validate_registration_rejects_empty_email() {
        let body = RegisterRequest {
            email: "".to_string(),
            password: "password123".to_string(),
            name: None,
        };
        let err = validate_registration(&body).unwrap_err();
        assert!(matches!(err, ApiError::ValidationError(_)));
    }

    #[test]
    fn validate_registration_rejects_email_without_at() {
        let body = RegisterRequest {
            email: "notanemail".to_string(),
            password: "password123".to_string(),
            name: None,
        };
        let err = validate_registration(&body).unwrap_err();
        assert!(matches!(err, ApiError::ValidationError(_)));
    }

    #[test]
    fn validate_registration_rejects_short_password() {
        let body = RegisterRequest {
            email: "a@b.com".to_string(),
            password: "short".to_string(),
            name: None,
        };
        let err = validate_registration(&body).unwrap_err();
        assert!(matches!(err, ApiError::ValidationError(_)));
    }

    #[test]
    fn validate_registration_accepts_valid_input() {
        let body = RegisterRequest {
            email: "user@example.com".to_string(),
            password: "password123".to_string(),
            name: Some("Test".to_string()),
        };
        assert!(validate_registration(&body).is_ok());
    }

    #[test]
    fn list_providers_empty_when_no_oauth() {
        let config = crate::AuthConfig {
            jwt_secret: "test".to_string(),
            jwt_issuer: "test".to_string(),
            jwt_expiry: 900,
            refresh_expiry: 604800,
            auth_mode: crate::AuthMode::Both,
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
        let list = list_providers(&config);
        assert!(list.is_empty());
    }

    #[test]
    fn list_providers_google_only() {
        let config = crate::AuthConfig {
            jwt_secret: "test".to_string(),
            jwt_issuer: "test".to_string(),
            jwt_expiry: 900,
            refresh_expiry: 604800,
            auth_mode: crate::AuthMode::Both,
            google_client_id: Some("g-id".to_string()),
            google_client_secret: Some("g-secret".to_string()),
            github_client_id: None,
            github_client_secret: None,
            oauth_redirect_url: None,
            sidecar_shared_secret: None,
            fail_open_on_redis_error: true,
            rate_limits: Default::default(),
            cookie_secure: true,
        };
        let list = list_providers(&config);
        assert_eq!(list, vec!["google"]);
    }

    #[test]
    fn list_providers_github_only() {
        let config = crate::AuthConfig {
            jwt_secret: "test".to_string(),
            jwt_issuer: "test".to_string(),
            jwt_expiry: 900,
            refresh_expiry: 604800,
            auth_mode: crate::AuthMode::Both,
            google_client_id: None,
            google_client_secret: None,
            github_client_id: Some("gh-id".to_string()),
            github_client_secret: Some("gh-secret".to_string()),
            oauth_redirect_url: None,
            sidecar_shared_secret: None,
            fail_open_on_redis_error: true,
            rate_limits: Default::default(),
            cookie_secure: true,
        };
        let list = list_providers(&config);
        assert_eq!(list, vec!["github"]);
    }

    #[test]
    fn list_providers_both_providers() {
        let config = crate::AuthConfig {
            jwt_secret: "test".to_string(),
            jwt_issuer: "test".to_string(),
            jwt_expiry: 900,
            refresh_expiry: 604800,
            auth_mode: crate::AuthMode::Both,
            google_client_id: Some("g-id".to_string()),
            google_client_secret: Some("g-secret".to_string()),
            github_client_id: Some("gh-id".to_string()),
            github_client_secret: Some("gh-secret".to_string()),
            oauth_redirect_url: None,
            sidecar_shared_secret: None,
            fail_open_on_redis_error: true,
            rate_limits: Default::default(),
            cookie_secure: true,
        };
        let list = list_providers(&config);
        assert_eq!(list, vec!["google", "github"]);
    }

    #[test]
    fn refresh_value_carries_the_issue_time() {
        assert_eq!(parse_refresh_value("user-1|1700"), ("user-1", 1700));
        assert_eq!(parse_refresh_value("user-1"), ("user-1", 0));
    }

    fn forwarded(value: &str) -> Option<String> {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", value.parse().unwrap());
        forwarded_ip(&headers)
    }

    #[test]
    fn forwarded_ip_ignores_what_the_client_prepended() {
        // nginx appends the peer it saw; the entries before it are the client's.
        let real = Some("198.51.100.7".to_string());
        assert_eq!(forwarded("203.0.113.66, 198.51.100.7"), real);
        assert_eq!(forwarded("203.0.113.66, 198.51.100.7, 172.18.0.5"), real);
        assert_eq!(forwarded("not-an-ip, 198.51.100.7"), real);
        assert_eq!(forwarded("198.51.100.7"), real);
    }

    #[test]
    fn forwarded_ip_falls_back_to_x_real_ip() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "garbage".parse().unwrap());
        headers.insert("x-real-ip", "198.51.100.7".parse().unwrap());
        assert_eq!(forwarded_ip(&headers).as_deref(), Some("198.51.100.7"));
    }

    #[test]
    fn token_response_includes_csrf_token() {
        let resp = TokenResponse {
            access_token: "at".to_string(),
            refresh_token: "rt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 900,
            csrf_token: "test-csrf-token".to_string(),
            user: UserInfo {
                id: "u1".to_string(),
                email: "a@b.com".to_string(),
                name: None,
                provider: "local".to_string(),
            },
        };
        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["csrf_token"], "test-csrf-token");
        assert_eq!(json["access_token"], "at");
        assert_eq!(json["user"]["email"], "a@b.com");
    }
}
