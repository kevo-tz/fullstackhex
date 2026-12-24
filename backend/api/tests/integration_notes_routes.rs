//! Integration tests for note CRUD routes.
//!
//! Requires `DATABASE_URL` to be set pointing to a test database with
//! migrations applied.  Tests that create stateful data are marked
//! `#[serial]` to prevent concurrent interference.

use api::AppState;
use api::DbStatus;
use api::HealthState;
use api::WebSocketState;
use api::metrics::init_metrics_recorder;
use api::router_with_state;
use auth::AuthConfig;
use auth::AuthMode;
use auth::AuthService;
use axum::body::to_bytes;
use axum::http::{Request, StatusCode};
use py_sidecar::PythonSidecar;
use serde_json::Value;
use serial_test::serial;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;
use uuid::Uuid;

fn test_prometheus_handle() -> metrics_exporter_prometheus::PrometheusHandle {
    init_metrics_recorder()
}

fn test_auth_service() -> Arc<AuthService> {
    let config = AuthConfig {
        jwt_secret: "test-secret-key-for-testing".to_string(),
        jwt_issuer: "test-issuer".to_string(),
        jwt_expiry: 900,
        refresh_expiry: 604800,
        auth_mode: AuthMode::Bearer,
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
    Arc::new(AuthService::new(config))
}

/// Connect to the database and build a minimal AppState with auth (no Redis).
async fn connect_db() -> Option<(AppState, PgPool)> {
    let database_url = std::env::var("DATABASE_URL").ok()?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(3))
        .connect(&database_url)
        .await
        .ok()?;

    let state = AppState {
        health: Arc::new(HealthState {
            db: DbStatus::Connected(pool.clone()),
            redis: None,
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
            connection_permits: std::sync::Arc::new(tokio::sync::Semaphore::new(100)),
            idle_timeout: Duration::from_secs(300),
            shutdown: std::sync::Arc::new(tokio::sync::Notify::new()),
            user_connections: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            per_user_max: 10,
        }),
        auth: Some(test_auth_service()),
        storage: None,
        prometheus_handle: test_prometheus_handle(),
        allowed_origin: None,
    };

    Some((state, pool))
}

/// Register a test user in the database and return (user_id, token_string).
async fn create_test_user(pool: &PgPool, auth: &AuthService, email: &str) -> (Uuid, String) {
    let user_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO users (id, email, provider, password_hash) VALUES ($1::uuid, $2, 'local', 'test')",
    )
    .bind(user_id.to_string())
    .bind(email)
    .execute(pool)
    .await
    .expect("failed to create test user");

    let token = auth
        .jwt
        .create_token(&user_id.to_string(), email, None, "local")
        .expect("failed to create JWT");

    (user_id, token)
}

#[tokio::test]
#[serial]
async fn notes_create_list_get_delete() {
    let Some((state, pool)) = connect_db().await else {
        assert!(
            std::env::var_os("REQUIRE_SERVICES").is_none(),
            "required test service unavailable (REQUIRE_SERVICES is set)"
        );
        eprintln!("SKIP: DATABASE_URL not set or unreachable — skipping notes CRUD test");
        return;
    };

    let app = router_with_state(state);
    let auth = test_auth_service();
    let email = format!("notes-crud-{}@example.com", Uuid::new_v4());
    let (_user_id, token) = create_test_user(&pool, &auth, &email).await;

    // CREATE a note
    let body = serde_json::json!({
        "title": "Integration Test Note",
        "body": "Created during note CRUD integration test",
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/notes")
                .method("POST")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);

    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let note: Value = serde_json::from_slice(&bytes).unwrap();
    let note_id = note["id"].as_str().unwrap().to_string();
    assert_eq!(note["title"], "Integration Test Note");
    assert_eq!(note["body"], "Created during note CRUD integration test");
    assert!(note["created_at"].is_string());
    assert!(note["updated_at"].is_string());

    // LIST notes
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/notes")
                .method("GET")
                .header("authorization", format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let list: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(list["has_more"].is_boolean());
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    // Exactly one page: no more notes, and no cursor is offered.
    assert_eq!(list["has_more"], false);
    assert!(list["next_cursor"].is_null());
    assert_eq!(list["per_page"].as_i64(), Some(20));

    // GET note by ID
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/notes/{note_id}"))
                .method("GET")
                .header("authorization", format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let fetched: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(fetched["id"], note_id);
    assert_eq!(fetched["title"], "Integration Test Note");

    // DELETE note
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/notes/{note_id}"))
                .method("DELETE")
                .header("authorization", format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    // GET deleted note → 404
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/notes/{note_id}"))
                .method("GET")
                .header("authorization", format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
#[serial]
async fn notes_create_validation_title_required() {
    let Some((state, pool)) = connect_db().await else {
        assert!(
            std::env::var_os("REQUIRE_SERVICES").is_none(),
            "required test service unavailable (REQUIRE_SERVICES is set)"
        );
        eprintln!("SKIP: DATABASE_URL not set or unreachable");
        return;
    };

    let app = router_with_state(state);
    let auth = test_auth_service();
    let email = format!("notes-val-{}@example.com", Uuid::new_v4());
    let (_user_id, token) = create_test_user(&pool, &auth, &email).await;

    let body = serde_json::json!({
        "title": "   ",
        "body": "whitespace-only title",
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/notes")
                .method("POST")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
#[serial]
async fn notes_get_nonexistent_returns_404() {
    let Some((state, pool)) = connect_db().await else {
        assert!(
            std::env::var_os("REQUIRE_SERVICES").is_none(),
            "required test service unavailable (REQUIRE_SERVICES is set)"
        );
        eprintln!("SKIP: DATABASE_URL not set or unreachable");
        return;
    };

    let app = router_with_state(state);
    let auth = test_auth_service();
    let email = format!("notes-404-{}@example.com", Uuid::new_v4());
    let (_user_id, token) = create_test_user(&pool, &auth, &email).await;

    let fake_id = Uuid::new_v4().to_string();

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/notes/{fake_id}"))
                .method("GET")
                .header("authorization", format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
#[serial]
async fn notes_authorization_user_b_cannot_access_user_a_note() {
    let Some((state, pool)) = connect_db().await else {
        assert!(
            std::env::var_os("REQUIRE_SERVICES").is_none(),
            "required test service unavailable (REQUIRE_SERVICES is set)"
        );
        eprintln!("SKIP: DATABASE_URL not set or unreachable");
        return;
    };

    let app = router_with_state(state);
    let auth = test_auth_service();

    // Create user A and a note
    let email_a = format!("notes-auth-a-{}@example.com", Uuid::new_v4());
    let (_user_a_id, token_a) = create_test_user(&pool, &auth, &email_a).await;

    let create_body = serde_json::json!({
        "title": "User A's secret note",
        "body": "This should not be visible to User B",
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/notes")
                .method("POST")
                .header("authorization", format!("Bearer {token_a}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::to_vec(&create_body).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let note: Value = serde_json::from_slice(&bytes).unwrap();
    let note_id = note["id"].as_str().unwrap().to_string();

    // Create user B
    let email_b = format!("notes-auth-b-{}@example.com", Uuid::new_v4());
    let (_user_b_id, token_b) = create_test_user(&pool, &auth, &email_b).await;

    // User B GETs user A's note → 404
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/notes/{note_id}"))
                .method("GET")
                .header("authorization", format!("Bearer {token_b}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "user B should not see user A's note"
    );

    // User B PUTs user A's note → 404
    let update_body = serde_json::json!({
        "title": "Hacked title",
        "body": "Hacked body",
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/notes/{note_id}"))
                .method("PUT")
                .header("authorization", format!("Bearer {token_b}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::to_vec(&update_body).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "user B should not update user A's note"
    );

    // User B DELETEs user A's note → 404
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/notes/{note_id}"))
                .method("DELETE")
                .header("authorization", format!("Bearer {token_b}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "user B should not delete user A's note"
    );

    // User B's list does not include user A's note
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/notes")
                .method("GET")
                .header("authorization", format!("Bearer {token_b}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let list: Value = serde_json::from_slice(&bytes).unwrap();
    let items = list["items"].as_array().unwrap();
    let note_ids: Vec<&str> = items.iter().filter_map(|i| i["id"].as_str()).collect();
    assert!(
        !note_ids.contains(&note_id.as_str()),
        "user B's note list should not contain user A's note"
    );

    // Verify user A can still access their own note
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/notes/{note_id}"))
                .method("GET")
                .header("authorization", format!("Bearer {token_a}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "user A should still see their own note"
    );
}

#[tokio::test]
#[serial]
async fn notes_list_returns_empty_for_new_user() {
    let Some((state, pool)) = connect_db().await else {
        assert!(
            std::env::var_os("REQUIRE_SERVICES").is_none(),
            "required test service unavailable (REQUIRE_SERVICES is set)"
        );
        eprintln!("SKIP: DATABASE_URL not set or unreachable");
        return;
    };

    let app = router_with_state(state);
    let auth = test_auth_service();
    let email = format!("notes-empty-{}@example.com", Uuid::new_v4());
    let (_user_id, token) = create_test_user(&pool, &auth, &email).await;

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/notes")
                .method("GET")
                .header("authorization", format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let list: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(list["items"].as_array().unwrap().len(), 0);
    assert_eq!(list["has_more"], false);
    assert!(list["next_cursor"].is_null());
}

/// Helper: GET the notes list and return the parsed JSON body.
async fn get_notes_json(app: axum::Router, token: &str, uri: &str) -> Value {
    let response = app
        .oneshot(
            Request::builder()
                .uri(uri)
                .method("GET")
                .header("authorization", format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
#[serial]
async fn notes_list_keyset_pagination() {
    let Some((state, pool)) = connect_db().await else {
        assert!(
            std::env::var_os("REQUIRE_SERVICES").is_none(),
            "required test service unavailable (REQUIRE_SERVICES is set)"
        );
        eprintln!("SKIP: DATABASE_URL not set or unreachable");
        return;
    };

    let app = router_with_state(state);
    let auth = test_auth_service();
    let email = format!("notes-pagination-{}@example.com", Uuid::new_v4());
    let (user_id, token) = create_test_user(&pool, &auth, &email).await;

    // Insert 25 notes with deterministic, strictly increasing timestamps so
    // keyset ordering (created_at DESC, id DESC) is fully predictable.
    for i in 0..25 {
        let ts = format!("2026-01-01T00:00:{i:02}Z");
        sqlx::query(
            "INSERT INTO notes (user_id, title, body, created_at, updated_at) \
             VALUES ($1::uuid, $2, 'body', $3::timestamptz, $3::timestamptz)",
        )
        .bind(user_id.to_string())
        .bind(format!("Note {i}"))
        .bind(ts)
        .execute(&pool)
        .await
        .expect("failed to insert pagination notes");
    }

    // Page 1: newest 10 of 25, has_more true, cursor present.
    let page1 = get_notes_json(app.clone(), &token, "/notes?per_page=10").await;
    let page1_items = page1["items"].as_array().unwrap().clone();
    assert_eq!(page1_items.len(), 10);
    assert_eq!(page1["has_more"], true);
    let cursor1 = page1["next_cursor"].as_str().unwrap().to_string();

    // Page 2 via cursor: next 10, no overlap with page 1.
    let page2 = get_notes_json(
        app.clone(),
        &token,
        &format!("/notes?per_page=10&cursor={cursor1}"),
    )
    .await;
    let page2_items = page2["items"].as_array().unwrap().clone();
    assert_eq!(page2_items.len(), 10);
    assert_eq!(page2["has_more"], true);
    let cursor2 = page2["next_cursor"].as_str().unwrap().to_string();

    let page1_ids: Vec<&str> = page1_items
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    let page2_ids: Vec<&str> = page2_items
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    for id in &page2_ids {
        assert!(
            !page1_ids.contains(id),
            "page 2 should not overlap with page 1"
        );
    }

    // Page 3 via cursor: final 5, has_more false, no next_cursor.
    let page3 = get_notes_json(
        app.clone(),
        &token,
        &format!("/notes?per_page=10&cursor={cursor2}"),
    )
    .await;
    let page3_items = page3["items"].as_array().unwrap().clone();
    assert_eq!(page3_items.len(), 5);
    assert_eq!(page3["has_more"], false);
    assert!(page3["next_cursor"].is_null());

    // 25 distinct notes across all three pages.
    let page3_ids: Vec<&str> = page3_items
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    let mut all_ids: Vec<&str> = page1_ids;
    all_ids.extend(page2_ids);
    all_ids.extend(page3_ids);
    all_ids.sort();
    all_ids.dedup();
    assert_eq!(all_ids.len(), 25);

    // Garbage cursor is treated as no cursor: same as page 1.
    let garbage = get_notes_json(
        app.clone(),
        &token,
        "/notes?per_page=10&cursor=!!!not-a-cursor",
    )
    .await;
    assert_eq!(garbage["items"].as_array().unwrap().len(), 10);
    assert_eq!(garbage["has_more"], true);
}

async fn send_json(
    app: &axum::Router,
    token: &str,
    method: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, String) {
    let request = Request::builder()
        .uri(uri)
        .method(method)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
#[serial]
async fn notes_limits_count_characters_and_reject_nul() {
    let Some((state, pool)) = connect_db().await else {
        assert!(
            std::env::var_os("REQUIRE_SERVICES").is_none(),
            "required test service unavailable (REQUIRE_SERVICES is set)"
        );
        eprintln!("SKIP: DATABASE_URL not set or unreachable");
        return;
    };
    let app = router_with_state(state);
    let email = format!("notes-limits-{}@example.com", Uuid::new_v4());
    let (_, token) = create_test_user(&pool, &test_auth_service(), &email).await;
    let post = |title: String, body: String| {
        let note = serde_json::json!({ "title": title, "body": body });
        let (app, token) = (&app, &token);
        async move { send_json(app, token, "POST", "/notes", note).await.0 }
    };

    assert_eq!(post("é".repeat(255), "".into()).await, 201);
    assert_eq!(post("é".repeat(256), "".into()).await, 422);
    // 100 KB of text that needs escaping is about 200 KB of JSON.
    assert_eq!(post("lines".into(), "\n".repeat(100_000)).await, 201);
    assert_eq!(post("lines".into(), "\n".repeat(100_001)).await, 422);
    // Postgres cannot store NUL in text columns.
    assert_eq!(post("nul\0".into(), "".into()).await, 422);
    assert_eq!(post("nul".into(), "a\0b".into()).await, 422);
}

#[tokio::test]
#[serial]
async fn maintenance_mode_and_metrics_cover_nested_routes() {
    let Some((state, pool)) = connect_db().await else {
        assert!(
            std::env::var_os("REQUIRE_SERVICES").is_none(),
            "required test service unavailable (REQUIRE_SERVICES is set)"
        );
        eprintln!("SKIP: DATABASE_URL not set or unreachable");
        return;
    };
    let email = format!("notes-maint-{}@example.com", Uuid::new_v4());
    let (_, token) = create_test_user(&pool, &test_auth_service(), &email).await;

    let app = router_with_state(state);
    let uri = format!("/notes/{}", Uuid::new_v4());
    let (status, _) = send_json(&app, &token, "GET", &uri, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, metrics) = send_json(&app, &token, "GET", "/metrics", Value::Null).await;
    assert!(metrics.contains(r#"route="/notes/{id}",status="404""#));

    let (mut state, _) = connect_db().await.unwrap();
    Arc::get_mut(&mut state.health)
        .unwrap()
        .feature_flags
        .maintenance_mode = true;
    let app = router_with_state(state);
    let (status, body) = send_json(&app, &token, "GET", "/notes", Value::Null).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let (status, _) = send_json(&app, &token, "GET", "/health", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
}
