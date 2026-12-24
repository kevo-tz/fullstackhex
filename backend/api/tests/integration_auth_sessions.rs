//! Integration tests for the session and token lifecycle across logout,
//! refresh, password reset and account deletion, driven the way a browser
//! does it (cookies plus `X-CSRF-Token`).
//!
//! Requires `DATABASE_URL` (with applied migrations) and `REDIS_URL`.

use api::metrics::init_metrics_recorder;
use api::router_with_state;
use api::{AppState, DbStatus, HealthState, WebSocketState};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use py_sidecar::PythonSidecar;
use serde_json::{Value, json};
use serial_test::serial;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

struct TestApp {
    app: Router,
    redis: Arc<cache::RedisClient>,
    pool: sqlx::PgPool,
    auth: Arc<auth::AuthService>,
}

async fn test_app() -> Option<TestApp> {
    let state = connect().await;
    if state.is_none() {
        assert!(
            std::env::var_os("REQUIRE_SERVICES").is_none(),
            "required test service unavailable (REQUIRE_SERVICES is set)"
        );
        eprintln!("SKIP: DATABASE_URL or REDIS_URL not set");
    }
    state
}

async fn connect() -> Option<TestApp> {
    let database_url = std::env::var("DATABASE_URL").ok()?;
    let redis_url = std::env::var("REDIS_URL").ok()?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(3))
        .connect(&database_url)
        .await
        .ok()?;
    let redis = Arc::new(
        cache::RedisClient::new(&redis_url, "test-auth-sessions")
            .await
            .ok()?,
    );
    let auth = Arc::new(auth::AuthService::new(auth::AuthConfig {
        jwt_secret: "test-auth-sessions-secret".to_string(), // pragma: allowlist secret
        jwt_issuer: "test-issuer".to_string(),
        jwt_expiry: 900,
        refresh_expiry: 7200,
        auth_mode: auth::AuthMode::Both,
        google_client_id: Some("test-google-id".to_string()),
        google_client_secret: Some("test-google-secret".to_string()),
        github_client_id: None,
        github_client_secret: None,
        oauth_redirect_url: Some("http://localhost:8001/auth/oauth".to_string()),
        sidecar_shared_secret: None,
        fail_open_on_redis_error: true,
        rate_limits: auth::RateLimitConfig {
            register_max: 1000,
            forgot_max: 1000,
            oauth_callback_max: 1000,
            ..Default::default()
        },
        cookie_secure: false,
    }));
    let state = AppState {
        health: Arc::new(HealthState {
            db: DbStatus::Connected(pool.clone()),
            redis: Some(redis.clone()),
            sidecar: PythonSidecar::new(
                "/tmp/__nonexistent_test_socket__.sock",
                Duration::from_secs(1),
                0,
            ),
            gauge_task: None,
            feature_flags: domain::FeatureFlags {
                maintenance_mode: false,
            },
            db_health_cache: Arc::new(tokio::sync::RwLock::new(None)),
            redis_health_cache: Arc::new(tokio::sync::RwLock::new(None)),
            py_health_cache: Arc::new(tokio::sync::RwLock::new(None)),
        }),
        ws: Arc::new(WebSocketState {
            connection_permits: Arc::new(tokio::sync::Semaphore::new(100)),
            idle_timeout: Duration::from_secs(300),
            shutdown: Arc::new(tokio::sync::Notify::new()),
            user_connections: Arc::new(std::sync::Mutex::new(HashMap::new())),
            per_user_max: 10,
        }),
        auth: Some(auth.clone()),
        storage: None,
        prometheus_handle: init_metrics_recorder(),
        allowed_origin: None,
    };
    Some(TestApp {
        app: router_with_state(state),
        redis,
        pool,
        auth,
    })
}

/// What a browser keeps: the cookie jar, plus the tokens from the JSON body.
#[derive(Default, Clone)]
struct Browser {
    cookies: HashMap<String, String>,
    access_token: String,
    user_id: String,
}

impl Browser {
    fn absorb(&mut self, headers: &HeaderMap) {
        for value in headers.get_all(header::SET_COOKIE) {
            let raw = value.to_str().unwrap();
            let (name, rest) = raw.split_once('=').unwrap();
            let value = rest.split(';').next().unwrap();
            if value.is_empty() || raw.contains("Max-Age=0") {
                self.cookies.remove(name);
            } else {
                self.cookies.insert(name.to_string(), value.to_string());
            }
        }
    }

    fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

async fn send(app: &Router, req: Request<Body>) -> Reply {
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        headers,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

/// A request that carries the browser's cookies and CSRF header.
fn cookie_request(browser: &Browser, method: Method, uri: &str) -> Request<Body> {
    let mut req = Request::builder().method(method).uri(uri);
    if !browser.cookies.is_empty() {
        req = req.header(header::COOKIE, browser.cookie_header());
    }
    if let Some(csrf) = browser.cookies.get("csrf_token") {
        req = req.header("x-csrf-token", csrf);
    }
    req.body(Body::empty()).unwrap()
}

fn bearer_request(token: &str, method: Method, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

fn json_request(uri: &str, body: &Value) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .extension(unique_peer())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap()
}

/// A distinct documentation-range peer per request, so brute-force counters
/// kept in Redis never leak between tests or runs.
fn unique_peer() -> axum::extract::ConnectInfo<std::net::SocketAddr> {
    let n = uuid::Uuid::new_v4().as_u128();
    let ip = std::net::Ipv6Addr::from((0x2001_0db8_u128 << 96) | (n >> 32));
    axum::extract::ConnectInfo(std::net::SocketAddr::new(ip.into(), 40000))
}

fn unique_email(prefix: &str) -> String {
    format!("{prefix}-{}@test.fullstackhex.local", uuid::Uuid::new_v4())
}

const PASSWORD: &str = "OriginalP@ss1";

async fn sign_in(app: &Router, uri: &str, email: &str, password: &str) -> Browser {
    let reply = send(
        app,
        json_request(uri, &json!({ "email": email, "password": password })),
    )
    .await;
    assert!(
        reply.status.is_success(),
        "{uri}: {} {}",
        reply.status,
        reply.body
    );
    let mut browser = Browser {
        access_token: reply.body["access_token"].as_str().unwrap().to_string(),
        user_id: reply.body["user"]["id"].as_str().unwrap().to_string(),
        ..Default::default()
    };
    browser.absorb(&reply.headers);
    browser
}

async fn register(app: &Router, email: &str) -> Browser {
    sign_in(app, "/auth/register", email, PASSWORD).await
}

async fn me_status(app: &Router, browser: &Browser) -> StatusCode {
    send(app, cookie_request(browser, Method::GET, "/auth/me"))
        .await
        .status
}

async fn bearer_me_status(app: &Router, token: &str) -> StatusCode {
    send(app, bearer_request(token, Method::GET, "/auth/me"))
        .await
        .status
}

async fn refresh_status(app: &Router, browser: &Browser) -> StatusCode {
    send(app, cookie_request(browser, Method::POST, "/auth/refresh"))
        .await
        .status
}

async fn delete_user(pool: &sqlx::PgPool, email: &str) {
    let _ = sqlx::query("DELETE FROM users WHERE email = $1")
        .bind(email)
        .execute(pool)
        .await;
}

#[tokio::test]
#[serial]
async fn cookie_logout_revokes_every_credential_the_browser_held() {
    let Some(t) = test_app().await else { return };
    let email = unique_email("logout-cookie");
    let browser = register(&t.app, &email).await;
    assert_eq!(me_status(&t.app, &browser).await, StatusCode::OK);

    let reply = send(
        &t.app,
        cookie_request(&browser, Method::POST, "/auth/logout"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let mut after = browser.clone();
    after.absorb(&reply.headers);
    assert!(
        after.cookies.is_empty(),
        "logout must clear all auth cookies"
    );

    assert_eq!(me_status(&t.app, &browser).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        refresh_status(&t.app, &browser).await,
        StatusCode::UNAUTHORIZED,
        "the refresh cookie must die with the session"
    );
    assert_eq!(
        bearer_me_status(&t.app, &browser.access_token).await,
        StatusCode::UNAUTHORIZED,
        "the access_token cookie's JWT must be blacklisted"
    );
    delete_user(&t.pool, &email).await;
}

#[tokio::test]
#[serial]
async fn logout_with_a_bearer_header_ends_the_cookie_session_too() {
    let Some(t) = test_app().await else { return };
    let email = unique_email("logout-both");
    let browser = register(&t.app, &email).await;
    let mut request = cookie_request(&browser, Method::POST, "/auth/logout");
    request.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {}", browser.access_token).parse().unwrap(),
    );
    let reply = send(&t.app, request).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);

    let mut copied = browser.clone();
    copied.cookies.retain(|name, _| name == "session");
    assert_eq!(me_status(&t.app, &copied).await, StatusCode::UNAUTHORIZED);
    delete_user(&t.pool, &email).await;
}

#[tokio::test]
#[serial]
async fn logout_works_after_the_access_token_expired() {
    let Some(t) = test_app().await else { return };
    let email = unique_email("logout-idle");
    let mut browser = register(&t.app, &email).await;
    // What is left in the browser after JWT_EXPIRY without activity.
    browser.cookies.remove("session").unwrap();
    browser.cookies.remove("access_token").unwrap();

    let reply = send(
        &t.app,
        cookie_request(&browser, Method::POST, "/auth/logout"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let mut after = browser.clone();
    after.absorb(&reply.headers);
    assert!(
        after.cookies.is_empty(),
        "logout must clear all auth cookies"
    );
    assert_eq!(
        refresh_status(&t.app, &browser).await,
        StatusCode::UNAUTHORIZED,
        "an idle browser must not be signed in again after logout"
    );

    // Without any credential there is nobody to log out.
    let nobody = Browser::default();
    let reply = send(
        &t.app,
        cookie_request(&nobody, Method::POST, "/auth/logout"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(!reply.headers.contains_key(header::SET_COOKIE));
    delete_user(&t.pool, &email).await;
}

/// A login or refresh that is under way when the user's tokens are revoked
/// must not end with a login.
#[tokio::test]
#[serial]
async fn a_revocation_also_stops_logins_that_are_under_way() {
    let Some(t) = test_app().await else { return };
    let email = unique_email("revoke-race");
    let browser = register(&t.app, &email).await;

    let login = json_request(
        "/auth/login",
        &json!({ "email": email, "password": PASSWORD }),
    );
    let refresh = cookie_request(&browser, Method::POST, "/auth/refresh");
    // The refresh first: a revocation ends the login it continues.
    for request in [refresh, login] {
        let uri = request.uri().clone();
        // Both read the user from this table: hold them there.
        let mut hold = t.pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE users IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *hold)
            .await
            .unwrap();
        let running = tokio::spawn(t.app.clone().oneshot(request));
        for attempt in 0.. {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation = 'users'::regclass",
            )
            .fetch_one(&t.pool)
            .await
            .unwrap();
            if waiting > 0 {
                break;
            }
            assert!(attempt < 200, "{uri} never read the user");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        t.redis
            .revoke_user_tokens(&browser.user_id, Duration::from_secs(60))
            .await
            .unwrap();
        t.redis.session_destroy_all_for_user(&browser.user_id).await;
        hold.commit().await.unwrap();
        let reply = running.await.unwrap().unwrap();
        assert_eq!(reply.status(), StatusCode::UNAUTHORIZED, "{uri}");
        assert!(!reply.headers().contains_key(header::SET_COOKIE), "{uri}");
    }

    // A login made after it works at once.
    let again = sign_in(&t.app, "/auth/login", &email, PASSWORD).await;
    assert_eq!(me_status(&t.app, &again).await, StatusCode::OK);
    assert_eq!(
        bearer_me_status(&t.app, &again.access_token).await,
        StatusCode::OK
    );
    delete_user(&t.pool, &email).await;
}

#[tokio::test]
#[serial]
async fn deleting_a_new_account_revokes_the_token_at_once() {
    let Some(t) = test_app().await else { return };
    let browser = register(&t.app, &unique_email("delete-now")).await;
    let reply = send(&t.app, cookie_request(&browser, Method::DELETE, "/auth/me")).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    assert_eq!(
        bearer_me_status(&t.app, &browser.access_token).await,
        StatusCode::UNAUTHORIZED
    );
}

/// A busy database (503) must not use up the token: the next try works.
#[tokio::test]
#[serial]
async fn a_busy_database_leaves_refresh_and_reset_tokens_usable() {
    let Some(t) = test_app().await else { return };
    let email = unique_email("busy-tokens");
    let browser = register(&t.app, &email).await;
    let reset_token = uuid::Uuid::new_v4().to_string();
    let ttl = Duration::from_secs(60);
    t.redis
        .cache_set("reset", &reset_token, &browser.user_id, ttl)
        .await
        .unwrap();
    let refresh = || cookie_request(&browser, Method::POST, "/auth/refresh");
    let reset = || {
        let body = json!({ "token": reset_token, "password": "another-password-1" }); // pragma: allowlist secret
        json_request("/auth/reset-password", &body)
    };

    let mut taken = Vec::new();
    for _ in 0..5 {
        taken.push(t.pool.acquire().await.unwrap());
    }
    for request in [refresh(), reset()] {
        let reply = send(&t.app, request).await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    }
    drop(taken);
    for request in [refresh(), reset()] {
        let reply = send(&t.app, request).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    }
    delete_user(&t.pool, &email).await;
}

/// The clock of the server that issued a token may be ahead of the one that
/// records the revocation, so the caller's own tokens also end by their ID.
#[tokio::test]
#[serial]
async fn deleting_the_account_ends_the_callers_tokens_whatever_their_time() {
    let Some(t) = test_app().await else { return };
    let in_30_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 30_000;
    for by_cookie in [false, true] {
        let email = unique_email("delete-ahead");
        let mut browser = register(&t.app, &email).await;
        let token = t
            .auth
            .jwt
            .create_token_for_login(&browser.user_id, &email, None, "local", in_30_s)
            .unwrap();
        assert_eq!(bearer_me_status(&t.app, &token).await, StatusCode::OK);
        let request = if by_cookie {
            browser.cookies.insert("access_token".into(), token.clone());
            cookie_request(&browser, Method::DELETE, "/auth/me")
        } else {
            bearer_request(&token, Method::DELETE, "/auth/me")
        };
        let reply = send(&t.app, request).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT);
        assert_eq!(
            bearer_me_status(&t.app, &token).await,
            StatusCode::UNAUTHORIZED,
            "by_cookie: {by_cookie}"
        );
    }
}

#[tokio::test]
#[serial]
async fn refresh_renews_the_browser_session() {
    let Some(t) = test_app().await else { return };
    let email = unique_email("refresh-session");
    let mut browser = register(&t.app, &email).await;

    // The session cookie expires after JWT_EXPIRY; the refresh cookie remains.
    let old_session = browser.cookies.remove("session").unwrap();
    assert_eq!(me_status(&t.app, &browser).await, StatusCode::UNAUTHORIZED);

    // Pages used to announce JSON and send nothing, which was answered with 400.
    let mut request = cookie_request(&browser, Method::POST, "/auth/refresh");
    let json = "application/json".parse().unwrap();
    request.headers_mut().insert("content-type", json);
    let reply = send(&t.app, request).await;
    assert_eq!(reply.status, StatusCode::OK);
    browser.absorb(&reply.headers);
    let new_session = browser
        .cookies
        .get("session")
        .expect("refresh sets a session cookie");
    assert_ne!(new_session, &old_session);
    assert_eq!(me_status(&t.app, &browser).await, StatusCode::OK);
    delete_user(&t.pool, &email).await;
}

#[tokio::test]
#[serial]
async fn csrf_cookie_lives_as_long_as_the_refresh_token() {
    let Some(t) = test_app().await else { return };
    let email = unique_email("csrf-lifetime");
    let reply = send(
        &t.app,
        json_request(
            "/auth/register",
            &json!({ "email": email, "password": PASSWORD }),
        ),
    )
    .await;
    // It is the only cookie scripts can read, so it is how the frontend knows
    // that a refresh is worth trying once the session cookie has expired.
    let csrf = reply
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap())
        .find(|v| v.starts_with("csrf_token="))
        .unwrap();
    assert!(csrf.contains("Max-Age=7200"), "{csrf}");
    delete_user(&t.pool, &email).await;
}

#[tokio::test]
#[serial]
async fn password_reset_revokes_existing_logins() {
    let Some(t) = test_app().await else { return };
    let email = unique_email("reset-revokes");
    let stolen = register(&t.app, &email).await;
    let token = uuid::Uuid::new_v4().to_string();
    t.redis
        .cache_set("reset", &token, &stolen.user_id, Duration::from_secs(300))
        .await
        .unwrap();
    let reply = send(
        &t.app,
        json_request(
            "/auth/reset-password",
            &json!({ "token": token, "password": "BrandNewP@ss2" }), // pragma: allowlist secret
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);

    assert_eq!(me_status(&t.app, &stolen).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        refresh_status(&t.app, &stolen).await,
        StatusCode::UNAUTHORIZED,
        "refresh tokens issued before the reset must stop working"
    );
    assert_eq!(
        bearer_me_status(&t.app, &stolen.access_token).await,
        StatusCode::UNAUTHORIZED,
        "access tokens issued before the reset must stop working"
    );

    let fresh = sign_in(&t.app, "/auth/login", &email, "BrandNewP@ss2").await;
    assert_eq!(me_status(&t.app, &fresh).await, StatusCode::OK);
    assert_eq!(
        bearer_me_status(&t.app, &fresh.access_token).await,
        StatusCode::OK
    );
    assert_eq!(refresh_status(&t.app, &fresh).await, StatusCode::OK);
    delete_user(&t.pool, &email).await;
}

#[tokio::test]
#[serial]
async fn concurrent_resets_with_one_token_succeed_once() {
    let Some(t) = test_app().await else { return };
    let email = unique_email("reset-race");
    let user = register(&t.app, &email).await;
    let token = uuid::Uuid::new_v4().to_string();
    t.redis
        .cache_set("reset", &token, &user.user_id, Duration::from_secs(300))
        .await
        .unwrap();
    let attempt = |password: &'static str| {
        send(
            &t.app,
            json_request(
                "/auth/reset-password",
                &json!({ "token": token, "password": password }),
            ),
        )
    };
    let (a, b) = tokio::join!(attempt("FirstNewP@ss1"), attempt("SecondNewP@ss2"));
    let mut statuses = [a.status, b.status];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::UNAUTHORIZED]);
    delete_user(&t.pool, &email).await;
}

#[tokio::test]
#[serial]
async fn deleting_the_account_ends_every_session() {
    let Some(t) = test_app().await else { return };
    let email = unique_email("delete-all");
    let phone = register(&t.app, &email).await;
    let laptop = sign_in(&t.app, "/auth/login", &email, PASSWORD).await;
    assert_eq!(me_status(&t.app, &phone).await, StatusCode::OK);

    let reply = send(&t.app, cookie_request(&laptop, Method::DELETE, "/auth/me")).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let mut after = laptop.clone();
    after.absorb(&reply.headers);
    assert!(
        after.cookies.is_empty(),
        "deletion must clear the auth cookies"
    );

    for browser in [&phone, &laptop] {
        assert_eq!(me_status(&t.app, browser).await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            bearer_me_status(&t.app, &browser.access_token).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            refresh_status(&t.app, browser).await,
            StatusCode::UNAUTHORIZED
        );
    }
}

#[tokio::test]
#[serial]
async fn input_the_database_cannot_store_is_a_client_error() {
    let Some(t) = test_app().await else { return };
    let long = format!("{}@example.com", "a".repeat(300));
    let cases = [
        (
            "/auth/register",
            json!({ "email": "nul\u{0}@example.com", "password": PASSWORD }),
        ),
        (
            "/auth/register",
            json!({ "email": long, "password": PASSWORD }),
        ),
        (
            "/auth/register",
            json!({ "email": unique_email("name"), "password": PASSWORD, "name": "x".repeat(256) }),
        ),
        (
            "/auth/register",
            json!({ "email": unique_email("name"), "password": PASSWORD, "name": "nul\u{0}" }),
        ),
        (
            "/auth/login",
            json!({ "email": "nul\u{0}@example.com", "password": PASSWORD }),
        ),
        (
            "/auth/forgot-password",
            json!({ "email": "nul\u{0}@example.com" }),
        ),
    ];
    for (uri, body) in cases {
        let reply = send(&t.app, json_request(uri, &body)).await;
        assert!(
            reply.status.is_client_error(),
            "{uri} {body}: {}",
            reply.status
        );
    }
}

/// Start an OAuth login; returns the provider URL and the browser's cookies.
async fn start_oauth(app: &Router) -> (String, Browser) {
    let reply = send(
        app,
        Request::builder()
            .uri("/auth/oauth/google")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FOUND);
    let mut browser = Browser::default();
    browser.absorb(&reply.headers);
    let location = reply.headers[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string();
    (location, browser)
}

fn query_value<'a>(url: &'a str, name: &str) -> &'a str {
    url.split(['?', '&'])
        .find_map(|p| p.strip_prefix(name)?.strip_prefix('='))
        .unwrap()
}

#[tokio::test]
#[serial]
async fn oauth_redirect_uri_is_the_documented_callback() {
    let Some(t) = test_app().await else { return };
    let (location, _) = start_oauth(&t.app).await;
    assert_eq!(
        query_value(&location, "redirect_uri"),
        "http%3A%2F%2Flocalhost%3A8001%2Fauth%2Foauth%2Fgoogle%2Fcallback"
    );
}

#[tokio::test]
#[serial]
async fn oauth_state_only_works_in_the_browser_that_started_it() {
    let Some(t) = test_app().await else { return };
    let (location, browser) = start_oauth(&t.app).await;
    let state = query_value(&location, "state");
    assert_eq!(
        browser.cookies.get("oauth_state").map(String::as_str),
        Some(state)
    );

    // An attacker's callback link opened in a victim's browser: no cookie.
    let uri = format!("/auth/oauth/google/callback?code=attacker&state={state}");
    let reply = send(
        &t.app,
        Request::builder().uri(&uri).body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        t.redis
            .cache_get::<String>("oauth_csrf", state)
            .await
            .unwrap()
            .as_deref(),
        Some("google"),
        "a foreign browser must not burn the state"
    );
}

#[tokio::test]
#[serial]
async fn cancelled_oauth_sends_a_browser_back_to_login() {
    let Some(t) = test_app().await else { return };
    let (location, browser) = start_oauth(&t.app).await;
    let state = query_value(&location, "state");
    let mut req = cookie_request(
        &browser,
        Method::GET,
        &format!("/auth/oauth/google/callback?error=access_denied&state={state}"),
    );
    req.headers_mut().insert(
        header::ACCEPT,
        "text/html,application/xhtml+xml".parse().unwrap(),
    );
    let reply = send(&t.app, req).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert!(
        reply.headers[header::LOCATION]
            .to_str()
            .unwrap()
            .ends_with("/login?error=oauth_failed")
    );
}
