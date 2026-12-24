//! Storage routes against a real S3 server (RustFS, MinIO, …).
//!
//! Signing, key encoding and XML responses only mean something to a real
//! server, so these tests skip unless `S3_TEST_ENDPOINT`, `S3_TEST_ACCESS_KEY`
//! and `S3_TEST_SECRET_KEY` are set. Each run uses its own bucket.

use api::metrics::init_metrics_recorder;
use api::router_with_state;
use api::{AppState, DbStatus, HealthState, WebSocketState};
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use py_sidecar::PythonSidecar;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use storage::{StorageClient, StorageConfig};
use tower::ServiceExt;

struct S3App {
    app: Router,
    token: String,
}

async fn s3_app() -> Option<S3App> {
    s3_app_with(true).await
}

async fn s3_app_with(create_bucket: bool) -> Option<S3App> {
    let Ok(endpoint) = std::env::var("S3_TEST_ENDPOINT") else {
        eprintln!("SKIP: S3_TEST_ENDPOINT not set");
        return None;
    };
    let storage = StorageClient::new(StorageConfig {
        public_endpoint: endpoint.clone(),
        endpoint,
        access_key: std::env::var("S3_TEST_ACCESS_KEY").unwrap(),
        secret_key: std::env::var("S3_TEST_SECRET_KEY").unwrap(),
        bucket: format!("test-{}", uuid::Uuid::new_v4()),
        region: "us-east-1".to_string(),
        auto_create_bucket: create_bucket,
    });
    storage.ensure_bucket().await.expect("create bucket");
    let auth = auth::AuthService::new(auth::AuthConfig {
        jwt_secret: "test-storage-secret".to_string(), // pragma: allowlist secret
        jwt_issuer: "test-issuer".to_string(),
        jwt_expiry: 900,
        refresh_expiry: 7200,
        auth_mode: auth::AuthMode::Bearer,
        google_client_id: None,
        google_client_secret: None,
        github_client_id: None,
        github_client_secret: None,
        oauth_redirect_url: None,
        sidecar_shared_secret: None,
        fail_open_on_redis_error: true,
        rate_limits: Default::default(),
        cookie_secure: false,
    });
    let token = auth
        .jwt
        .create_token("user-1", "a@b.com", None, "local")
        .unwrap();
    let state = AppState {
        health: Arc::new(HealthState {
            db: DbStatus::NotConfigured,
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
            connection_permits: Arc::new(tokio::sync::Semaphore::new(100)),
            idle_timeout: Duration::from_secs(300),
            shutdown: Arc::new(tokio::sync::Notify::new()),
            user_connections: Arc::new(std::sync::Mutex::new(HashMap::new())),
            per_user_max: 10,
        }),
        auth: Some(Arc::new(auth)),
        storage: Some(storage),
        prometheus_handle: init_metrics_recorder(),
        allowed_origin: None,
    };
    Some(S3App {
        app: router_with_state(state),
        token,
    })
}

impl S3App {
    async fn send(&self, mut req: Request<Body>) -> (StatusCode, Bytes) {
        let bearer = format!("Bearer {}", self.token).parse().unwrap();
        req.headers_mut().insert(header::AUTHORIZATION, bearer);
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        (
            status,
            to_bytes(resp.into_body(), usize::MAX).await.unwrap(),
        )
    }

    /// PUT the way an HTTP client does it, with a Content-Length.
    async fn put(&self, uri: &str, body: impl Into<Bytes>) -> (StatusCode, Bytes) {
        let body: Bytes = body.into();
        let req = Request::put(uri)
            .header(header::CONTENT_LENGTH, body.len())
            .body(Body::from(body))
            .unwrap();
        self.send(req).await
    }

    async fn get(&self, uri: &str) -> (StatusCode, Bytes) {
        self.send(Request::get(uri).body(Body::empty()).unwrap())
            .await
    }

    async fn post(&self, uri: &str, body: Value) -> (StatusCode, Bytes) {
        let req = Request::post(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        self.send(req).await
    }

    async fn list(&self, query: &str) -> Vec<Value> {
        let (status, body) = self.get(&format!("/storage{query}")).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        serde_json::from_slice(&body).unwrap()
    }
}

fn encode(key: &str) -> String {
    key.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

const AWKWARD_KEYS: [&str; 7] = [
    "plain.txt",
    "dir/sp ace.txt",
    "a#1",
    "a#2",
    "q?x=1&y=2",
    "p+q (1)'!*,;:@$.txt",
    "caf\u{e9} %41 <&>.txt",
];

#[tokio::test]
async fn storage_health_asks_the_storage() {
    let Some(ready) = s3_app().await else { return };
    let (status, body) = ready.get("/health/storage").await;
    assert_eq!(status, StatusCode::OK, "{body:?}");

    // It answers, but the bucket is not there
    let missing = s3_app_with(false).await.unwrap();
    let (status, body) = missing.get("/health/storage").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let health: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(health, serde_json::json!({ "status": "error" }));
    let (_, body) = missing.get("/health").await;
    let health: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(health["storage"]["status"], "error");
}

#[tokio::test]
async fn any_key_round_trips() {
    let Some(s3) = s3_app().await else { return };
    for key in AWKWARD_KEYS {
        let uri = format!("/storage/{}", encode(key));
        let (status, body) = s3.put(&uri, format!("content of {key}")).await;
        assert_eq!(status, StatusCode::CREATED, "PUT {key}: {body:?}");
    }
    for key in AWKWARD_KEYS {
        let (status, body) = s3.get(&format!("/storage/{}", encode(key))).await;
        assert_eq!(status, StatusCode::OK, "GET {key}: {body:?}");
        assert_eq!(body, format!("content of {key}"), "{key}");
    }

    let listed = s3.list("").await;
    let mut keys: Vec<_> = listed.iter().map(|o| o["key"].as_str().unwrap()).collect();
    keys.sort_unstable();
    let mut expected = AWKWARD_KEYS.to_vec();
    expected.sort_unstable();
    assert_eq!(keys, expected, "listed keys are the ones to GET");
    let plain = listed.iter().find(|o| o["key"] == "plain.txt").unwrap();
    assert_eq!(plain["size"], "content of plain.txt".len());
    assert!(
        plain["last_modified"].as_str().unwrap().starts_with("20"),
        "{plain}"
    );

    let spaced = s3.list("?prefix=dir%2Fsp%20a").await;
    assert_eq!(spaced.len(), 1);

    for key in AWKWARD_KEYS {
        let req = Request::delete(format!("/storage/{}", encode(key)))
            .body(Body::empty())
            .unwrap();
        assert_eq!(s3.send(req).await.0, StatusCode::NO_CONTENT);
    }
    assert!(s3.list("").await.is_empty());
    assert_eq!(s3.get("/storage/plain.txt").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn upload_limit_and_unknown_length() {
    let Some(s3) = s3_app().await else { return };
    const MB: usize = 1024 * 1024;
    let (status, _) = s3.put("/storage/big", vec![7u8; 10 * MB + 1]).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // Chunked transfer: S3 itself refuses uploads without a length.
    let chunked = |size: usize| {
        let chunks = (0..size.div_ceil(MB)).map(move |i| {
            let len = MB.min(size - i * MB);
            Ok::<_, std::io::Error>(Bytes::from(vec![7u8; len]))
        });
        Request::put("/storage/chunked")
            .body(Body::from_stream(futures_util::stream::iter(chunks)))
            .unwrap()
    };
    let (status, _) = s3.send(chunked(10 * MB + 1)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let (status, body) = s3.send(chunked(3 * MB)).await;
    assert_eq!(status, StatusCode::CREATED, "{body:?}");
    let (_, body) = s3.get("/storage/chunked").await;
    assert_eq!(body.len(), 3 * MB);
}

#[tokio::test]
async fn presigned_urls_work_on_a_non_default_port() {
    let Some(s3) = s3_app().await else { return };
    let http = reqwest::Client::new();
    let key = "shared/r\u{e9}sum\u{e9} #1.txt";
    let presign = async |method: &str| {
        let (status, body) = s3
            .post(
                "/storage/presign",
                json!({ "key": key, "method": method, "expiry_secs": 60 }),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let body: Value = serde_json::from_slice(&body).unwrap();
        body["url"].as_str().unwrap().to_string()
    };
    let put = http.put(presign("PUT").await).body("shared").send().await;
    let put = put.unwrap();
    assert_eq!(put.status(), 200, "{}", put.text().await.unwrap());
    let got = http.get(presign("GET").await).send().await.unwrap();
    assert_eq!(got.status(), 200);
    assert_eq!(got.text().await.unwrap(), "shared");

    for expiry in [0, 604_801] {
        let (status, _) = s3
            .post(
                "/storage/presign",
                json!({ "key": key, "expiry_secs": expiry }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{expiry}");
    }
}

#[tokio::test]
async fn multipart_upload_through_the_routes() {
    let Some(s3) = s3_app().await else { return };
    let (status, body) = s3
        .post("/storage/multipart/init", json!({ "key": "big file.bin" }))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body:?}");
    let init: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(init["key"], "big file.bin");
    let base = format!(
        "/storage/multipart/{}/{}",
        encode(init["key"].as_str().unwrap()),
        encode(init["upload_id"].as_str().unwrap())
    );
    let mut parts = Vec::new();
    for (number, size) in [(2, 1000), (1, 5 * 1024 * 1024)] {
        let (status, body) = s3
            .put(
                &format!("{base}/part/{number}"),
                vec![b'0' + number as u8; size],
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        parts.push(serde_json::from_slice::<Value>(&body).unwrap());
    }
    // Parts finish in any order, and are reported in that order.
    let (status, body) = s3
        .post(&format!("{base}/complete"), json!({ "parts": parts }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let (_, body) = s3.get("/storage/big%20file.bin").await;
    assert_eq!(body.len(), 5 * 1024 * 1024 + 1000);
    assert_eq!((body[0], body[body.len() - 1]), (b'1', b'2'));
}
