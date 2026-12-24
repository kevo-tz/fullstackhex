//! Storage routes.
//!
//! PUT /storage/{key}, GET /storage/{key}, DELETE /storage/{key},
//! GET /storage?prefix={prefix}, POST /storage/presign
//!
//! All routes require authentication. Object keys are prefixed with
//! `users/{user_id}/` to enforce per-user isolation.

use auth::middleware::AuthUser;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use domain::error::ApiError;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use super::client::{IDLE_TIMEOUT, UploadBody, body_stream};

/// Shared state for storage routes.
#[derive(Clone)]
pub struct StorageState {
    client: reqwest::Client,
    /// Without a read timeout, for the requests that watch the time themselves:
    /// object bodies ([`UploadBody`], [`body_stream`]) and assembling parts.
    streaming_client: reqwest::Client,
    idle_timeout: Duration,
    config: super::StorageConfig,
}

impl StorageState {
    /// No total timeout: a large transfer may take long, but a server that
    /// stops answering must not hold the request forever.
    pub fn new(config: super::StorageConfig) -> Self {
        Self::with_idle_timeout(config, IDLE_TIMEOUT)
    }

    /// With another limit than [`IDLE_TIMEOUT`] for a storage that goes silent.
    fn with_idle_timeout(config: super::StorageConfig, idle_timeout: Duration) -> Self {
        let builder = || reqwest::Client::builder().connect_timeout(Duration::from_secs(5));
        Self {
            client: builder()
                .read_timeout(idle_timeout)
                .build()
                .expect("static client configuration"),
            streaming_client: builder().build().expect("static client configuration"),
            idle_timeout,
            config,
        }
    }
}

/// Presigned URL request body.
#[derive(Debug, Deserialize)]
pub struct PresignRequest {
    pub key: String,
    pub method: Option<String>,
    pub expiry_secs: Option<u64>,
}

/// Presigned URL response.
#[derive(Debug, Serialize)]
pub struct PresignResponse {
    pub url: String,
    pub method: String,
    pub expires_in: u64,
}

/// Query params for listing.
#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub prefix: Option<String>,
}

/// Largest single upload, and largest body accepted without a Content-Length
/// (which has to be buffered to learn its size).
pub const MAX_UPLOAD_BYTES: u64 = 10 * 1024 * 1024;

/// Largest part S3 accepts in a multipart upload.
const MAX_PART_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Turn a request body into one whose length is known, as S3 requires.
///
/// With a Content-Length the body is streamed through (the HTTP server holds
/// the client to it). Without one (chunked) it is buffered.
async fn sized_body(
    headers: &HeaderMap,
    body: Body,
    max_bytes: u64,
) -> Result<UploadBody, ApiError> {
    let too_large =
        |max: u64| ApiError::PayloadTooLarge(format!("Upload exceeds the maximum of {max} bytes"));
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if let Some(length) = declared {
        if length > max_bytes {
            return Err(too_large(max_bytes));
        }
        return Ok(UploadBody::new(length, body.into_data_stream()));
    }
    let max_buffered = max_bytes.min(MAX_UPLOAD_BYTES);
    let mut stream = body.into_data_stream();
    let mut buffer = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk
            .map_err(|e| ApiError::ValidationError(format!("Failed to read the upload: {e}")))?;
        if (buffer.len() + chunk.len()) as u64 > max_buffered {
            return Err(too_large(max_buffered));
        }
        buffer.extend_from_slice(&chunk);
    }
    let length = buffer.len() as u64;
    let whole = futures_util::stream::iter([Ok::<_, std::convert::Infallible>(buffer.into())]);
    Ok(UploadBody::new(length, whole))
}

/// PUT /storage/{key} — upload a file with streaming body.
pub async fn upload(
    State(state): State<StorageState>,
    auth_user: AuthUser,
    Path(key): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<impl IntoResponse, ApiError> {
    validate_storage_key(&key)?;
    let key = user_key(&auth_user.user_id, &key);
    let body = sized_body(&headers, body, MAX_UPLOAD_BYTES).await?;
    super::client::upload_streaming(
        &state.streaming_client,
        &state.config,
        &key,
        "application/octet-stream",
        body,
    )
    .await?;

    Ok(StatusCode::CREATED)
}

/// GET /storage/{key} — download a file with streaming body.
pub async fn download(
    State(state): State<StorageState>,
    auth_user: AuthUser,
    Path(key): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    validate_storage_key(&key)?;
    let key = user_key(&auth_user.user_id, &key);
    let resp =
        super::client::download_streaming(&state.streaming_client, &state.config, &key).await?;

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    let mut headers = HeaderMap::new();
    if let Ok(value) = content_type.parse() {
        headers.insert(header::CONTENT_TYPE, value);
    }
    // Lets the client show progress and notice a cut-off download.
    if let Some(length) = resp.content_length() {
        headers.insert(header::CONTENT_LENGTH, length.into());
    }

    // The status is already sent, so a failure can only cut the download off.
    let stream = body_stream(resp, state.idle_timeout).inspect(move |chunk| {
        if let Err(e) = chunk {
            tracing::warn!(key = %key, error = %e, "download cut off");
        }
    });
    let body = Body::from_stream(stream);

    Ok((StatusCode::OK, headers, body))
}

/// DELETE /storage/{key} — delete file.
pub async fn delete(
    State(state): State<StorageState>,
    auth_user: AuthUser,
    Path(key): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    validate_storage_key(&key)?;
    let key = user_key(&auth_user.user_id, &key);
    super::client::delete(&state.client, &state.config, &key).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// GET /storage — list objects with optional prefix.
pub async fn list(
    State(state): State<StorageState>,
    auth_user: AuthUser,
    Query(query): Query<ListQuery>,
) -> Result<impl IntoResponse, ApiError> {
    if let Some(p) = query.prefix.as_deref()
        && !p.is_empty()
    {
        validate_storage_key(p)?;
    }
    let prefix = query
        .prefix
        .map(|p| user_key(&auth_user.user_id, &p))
        .unwrap_or_else(|| format!("users/{}/", auth_user.user_id));
    let mut objects = super::client::list(&state.client, &state.config, &prefix).await?;
    // Report keys the way the other routes take them, without the namespace.
    let namespace = user_key(&auth_user.user_id, "");
    for object in &mut objects {
        if let Some(key) = object.key.strip_prefix(&namespace) {
            object.key = key.to_string();
        }
    }
    Ok(Json(objects))
}

/// POST /storage/presign — generate a presigned URL.
pub async fn presign(
    State(state): State<StorageState>,
    auth_user: AuthUser,
    Json(body): Json<PresignRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let method = body
        .method
        .as_deref()
        .map(str::to_ascii_uppercase)
        .unwrap_or_else(|| "GET".to_string());
    if method != "GET" && method != "PUT" {
        return Err(ApiError::ValidationError(
            "method must be GET or PUT".into(),
        ));
    }
    let expiry_secs = body.expiry_secs.unwrap_or(3600);
    let max_expiry = super::client::MAX_PRESIGN_EXPIRY.as_secs();
    if !(1..=max_expiry).contains(&expiry_secs) {
        return Err(ApiError::ValidationError(format!(
            "expiry_secs must be between 1 and {max_expiry}"
        )));
    }
    validate_storage_key(&body.key)?;
    let key = user_key(&auth_user.user_id, &body.key);

    let url = super::client::presigned_url(
        &state.config,
        &key,
        &method,
        std::time::Duration::from_secs(expiry_secs),
    )?;

    Ok(Json(PresignResponse {
        url,
        method,
        expires_in: expiry_secs,
    }))
}

// ── Multipart upload handlers ──────────────────────────────────────────

/// Request body for initiating a multipart upload.
#[derive(Debug, Deserialize)]
pub struct MultipartInitRequest {
    pub key: String,
    pub content_type: Option<String>,
}

/// Request body for completing a multipart upload.
#[derive(Debug, Deserialize)]
pub struct MultipartCompleteRequest {
    pub parts: Vec<super::client::PartInfo>,
}

/// POST /storage/multipart/init — initiate a multipart upload.
pub async fn init_multipart(
    State(state): State<StorageState>,
    auth_user: AuthUser,
    Json(body): Json<MultipartInitRequest>,
) -> Result<impl IntoResponse, ApiError> {
    validate_storage_key(&body.key)?;
    let key = user_key(&auth_user.user_id, &body.key);
    let content_type = body
        .content_type
        .as_deref()
        .unwrap_or("application/octet-stream");
    if content_type.parse::<HeaderValue>().is_err() {
        return Err(ApiError::ValidationError("Invalid content type".into()));
    }
    let mut upload =
        super::client::create_multipart_upload(&state.client, &state.config, &key, content_type)
            .await?;
    // The key for the part and complete routes, which add the namespace again.
    upload.key = body.key;
    Ok((StatusCode::CREATED, Json(upload)))
}

/// PUT /storage/multipart/{key}/{upload_id}/part/{part_number} — upload a part.
pub async fn upload_part(
    State(state): State<StorageState>,
    auth_user: AuthUser,
    Path((key, upload_id, part_number)): Path<(String, String, u32)>,
    headers: HeaderMap,
    body: Body,
) -> Result<impl IntoResponse, ApiError> {
    validate_storage_key(&key)?;
    validate_upload_id(&upload_id)?;
    let key = user_key(&auth_user.user_id, &key);
    let body = sized_body(&headers, body, MAX_PART_BYTES).await?;
    let part = super::client::upload_part_streaming(
        &state.streaming_client,
        &state.config,
        &key,
        &upload_id,
        part_number,
        body,
    )
    .await?;
    Ok((StatusCode::OK, Json(part)))
}

/// POST /storage/multipart/{key}/{upload_id}/complete — complete a multipart upload.
pub async fn complete_multipart(
    State(state): State<StorageState>,
    auth_user: AuthUser,
    Path((key, upload_id)): Path<(String, String)>,
    Json(body): Json<MultipartCompleteRequest>,
) -> Result<impl IntoResponse, ApiError> {
    validate_storage_key(&key)?;
    validate_upload_id(&upload_id)?;
    let key = user_key(&auth_user.user_id, &key);
    super::client::complete_multipart_upload(
        &state.streaming_client,
        &state.config,
        &key,
        &upload_id,
        &body.parts,
    )
    .await?;
    Ok(StatusCode::OK)
}

/// DELETE /storage/multipart/{key}/{upload_id} — abort a multipart upload.
pub async fn abort_multipart(
    State(state): State<StorageState>,
    auth_user: AuthUser,
    Path((key, upload_id)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    validate_storage_key(&key)?;
    validate_upload_id(&upload_id)?;
    let key = user_key(&auth_user.user_id, &key);
    super::client::abort_multipart_upload(&state.client, &state.config, &key, &upload_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Validate a storage key — prevents path traversal and injection attacks.
fn validate_storage_key(key: &str) -> Result<(), ApiError> {
    if key.is_empty() {
        return Err(ApiError::ValidationError("Invalid storage key".to_string()));
    }
    let decoded = urlencoding::decode(key)
        .map_err(|_| ApiError::ValidationError("Invalid storage key encoding".to_string()))?;
    if decoded.contains('\0') || decoded.contains('\\') {
        return Err(ApiError::ValidationError("Invalid storage key".to_string()));
    }
    // `.` and `..` segments would be resolved away in the URL sent to S3.
    if decoded
        .split('/')
        .any(|segment| matches!(segment, "." | ".."))
    {
        return Err(ApiError::ValidationError("Invalid storage key".to_string()));
    }
    Ok(())
}

/// Validate a multipart upload ID before it is placed in an S3 query string.
///
/// Upload IDs are opaque, but they must not carry characters that would add
/// or end query parameters (`&`, `#`, `?`), pre-encoded sequences (`%`), or
/// whitespace/control characters.
fn validate_upload_id(upload_id: &str) -> Result<(), ApiError> {
    let bad = upload_id.is_empty()
        || upload_id.len() > 1024
        || upload_id
            .chars()
            .any(|c| matches!(c, '&' | '#' | '?' | '%') || c.is_whitespace() || c.is_control());
    if bad {
        return Err(ApiError::ValidationError("Invalid upload id".to_string()));
    }
    Ok(())
}

/// Prefix a storage key with the user's namespace.
fn user_key(user_id: &str, key: &str) -> String {
    format!("users/{}/{}", user_id, key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_key_rejects_parent_dir() {
        assert!(validate_storage_key("../../users/other/x").is_err());
        assert!(validate_storage_key("a/..%2F..%2Fb").is_err());
        assert!(validate_storage_key("a/./b").is_err());
        assert!(validate_storage_key("a/b.txt").is_ok());
        assert!(validate_storage_key("..a/b..").is_ok());
    }

    #[test]
    fn upload_id_rejects_query_injection() {
        assert!(validate_upload_id("abc&partNumber=1").is_err());
        assert!(validate_upload_id("abc#x").is_err());
        assert!(validate_upload_id("abc%26").is_err());
        assert!(validate_upload_id("a b").is_err());
        assert!(validate_upload_id("").is_err());
        assert!(validate_upload_id("VXBsb2FkSUQ.x_y-z=+/").is_ok());
    }

    #[tokio::test]
    async fn multipart_handlers_reject_traversal_keys() {
        let state = StorageState::new(crate::StorageConfig {
            endpoint: "http://127.0.0.1:9".to_string(),
            public_endpoint: "http://127.0.0.1:9".to_string(),
            access_key: "k".to_string(),
            secret_key: "s".to_string(),
            bucket: "b".to_string(),
            region: "us-east-1".to_string(),
            auto_create_bucket: false,
        });
        let user = || auth::middleware::AuthUser {
            user_id: "user-1".to_string(),
            email: "a@b.com".to_string(),
            name: None,
            provider: "local".to_string(),
            jti: String::new(),
            session_id: None,
        };
        let evil = "../../users/victim/x".to_string();
        let r = abort_multipart(
            State(state.clone()),
            user(),
            Path((evil.clone(), "id".to_string())),
        )
        .await;
        assert!(matches!(r, Err(ApiError::ValidationError(_))));
        let r = complete_multipart(
            State(state.clone()),
            user(),
            Path((evil.clone(), "id".to_string())),
            Json(MultipartCompleteRequest { parts: vec![] }),
        )
        .await;
        assert!(matches!(r, Err(ApiError::ValidationError(_))));
        let r = upload_part(
            State(state),
            user(),
            Path((evil, "id".to_string(), 1)),
            HeaderMap::new(),
            Body::empty(),
        )
        .await;
        assert!(matches!(r, Err(ApiError::ValidationError(_))));
    }

    #[test]
    fn user_key_prefixes_with_user_id() {
        assert_eq!(user_key("user-123", "file.txt"), "users/user-123/file.txt");
    }

    #[test]
    fn user_key_handles_nested_paths() {
        assert_eq!(
            user_key("user-123", "a/b/c.png"),
            "users/user-123/a/b/c.png"
        );
    }

    /// The route must not use the client with a read timeout: that one also
    /// counts the time in which the browser reads nothing.
    #[tokio::test]
    async fn the_download_route_waits_for_a_slow_reader() {
        let config = crate::client::tests::serve_4mb(4 << 20).await;
        let state = StorageState::with_idle_timeout(config, Duration::from_millis(300));
        let auth_user = auth::middleware::AuthUser {
            user_id: "user-123".to_string(),
            email: "test@example.com".to_string(),
            name: None,
            provider: "local".to_string(),
            jti: "test-jti-3".to_string(),
            session_id: None,
        };
        let response = download(State(state), auth_user, Path("k".to_string())).await;
        let mut body = response
            .unwrap()
            .into_response()
            .into_body()
            .into_data_stream();
        let mut got = body.next().await.unwrap().unwrap().len();
        tokio::time::sleep(Duration::from_millis(900)).await;
        while let Some(chunk) = body.next().await {
            got += chunk.expect("the download was cut off").len();
        }
        assert_eq!(got, 4 << 20);
    }

    #[tokio::test]
    async fn presign_handler_returns_url() {
        let state = StorageState::new(crate::StorageConfig {
            endpoint: "http://localhost:9000".to_string(),
            public_endpoint: "http://pub.local:9000".to_string(),
            access_key: "dummy_access_key".to_string(),
            secret_key: "dummy_secret_key".to_string(),
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            auto_create_bucket: false,
        });

        let auth_user = auth::middleware::AuthUser {
            user_id: "user-123".to_string(),
            email: "test@example.com".to_string(),
            name: None,
            provider: "local".to_string(),
            jti: "test-jti-1".to_string(),
            session_id: None,
        };

        let body = PresignRequest {
            key: "file.txt".to_string(),
            method: Some("GET".to_string()),
            expiry_secs: Some(3600),
        };

        let response = presign(State(state), auth_user, Json(body)).await;
        assert!(response.is_ok());

        let resp = response.unwrap().into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);

        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let url_str = v["url"].as_str().unwrap();
        assert!(
            url_str.starts_with("http://pub.local:9000/test-bucket/users/user-123/file.txt?"),
            "URL should start with base and contain query params: {url_str}"
        );
        assert!(
            url_str.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"),
            "URL should contain SigV4 algorithm: {url_str}"
        );
        assert!(
            url_str.contains("X-Amz-Signature="),
            "URL should contain signature: {url_str}"
        );
        assert!(
            url_str.contains("X-Amz-Expires=3600"),
            "URL should contain expiry: {url_str}"
        );
        assert_eq!(v["method"], "GET");
        assert_eq!(v["expires_in"], 3600);
    }

    #[tokio::test]
    async fn presign_handler_uses_defaults() {
        let state = StorageState::new(crate::StorageConfig {
            endpoint: "http://localhost:9000".to_string(),
            public_endpoint: "http://pub.local:9000".to_string(),
            access_key: "dummy_access_key".to_string(),
            secret_key: "dummy_secret_key".to_string(),
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            auto_create_bucket: false,
        });

        let auth_user = auth::middleware::AuthUser {
            user_id: "user-456".to_string(),
            email: "test@example.com".to_string(),
            name: None,
            provider: "local".to_string(),
            jti: "test-jti-2".to_string(),
            session_id: None,
        };

        let body = PresignRequest {
            key: "file.txt".to_string(),
            method: None,
            expiry_secs: None,
        };

        let response = presign(State(state), auth_user, Json(body)).await;
        assert!(response.is_ok());

        let resp = response.unwrap().into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);

        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["method"], "GET");
        assert_eq!(v["expires_in"], 3600);
    }
}
