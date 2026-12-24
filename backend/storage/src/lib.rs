//! S3-compatible object storage for FullStackHex.
//!
//! Provides streaming upload/download, presigned URLs, and multipart upload
//! backed by RustFS (or any S3-compatible storage). Uses SigV4 signing over HTTP.

pub mod client;
pub mod routes;

use domain::error::ApiError;
use std::time::Duration;

/// Storage configuration.
#[derive(Debug, Clone)]
pub struct StorageConfig {
    pub endpoint: String,
    pub public_endpoint: String,
    pub access_key: String,
    pub secret_key: String,
    pub bucket: String,
    pub region: String,
    pub auto_create_bucket: bool,
}

impl StorageConfig {
    /// Load storage config from environment variables.
    pub fn from_env() -> Option<Self> {
        let endpoint = std::env::var("RUSTFS_ENDPOINT")
            .ok()
            .map(|v| v.trim_end_matches('/').to_string())
            .filter(|v| !v.is_empty())?;
        let access_key = std::env::var("RUSTFS_ACCESS_KEY").ok()?;
        let secret_key = std::env::var("RUSTFS_SECRET_KEY").ok()?;

        if access_key == "CHANGE_ME" || secret_key == "CHANGE_ME" {
            tracing::warn!(
                "RUSTFS_ACCESS_KEY or RUSTFS_SECRET_KEY is CHANGE_ME — storage disabled"
            );
            return None;
        }

        Some(Self {
            public_endpoint: std::env::var("RUSTFS_PUBLIC_ENDPOINT")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| endpoint.clone()),
            bucket: std::env::var("RUSTFS_BUCKET").unwrap_or_else(|_| "fullstackhex".to_string()),
            region: std::env::var("RUSTFS_REGION").unwrap_or_else(|_| "us-east-1".to_string()),
            auto_create_bucket: std::env::var("RUSTFS_AUTO_CREATE_BUCKET")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(true),
            endpoint,
            access_key,
            secret_key,
        })
    }
}

/// Storage client wrapping HTTP + SigV4 signing for S3-compatible APIs.
pub struct StorageClient {
    pub config: StorageConfig,
    client: reqwest::Client,
    /// The last health answer and its time, kept by the health route.
    pub health_cache: tokio::sync::RwLock<Option<(std::time::Instant, serde_json::Value)>>,
}

/// How long [`StorageClient::check`] waits. Short, because `/health` waits for
/// it and the container health check gives up after 5 s.
const CHECK_TIMEOUT: Duration = Duration::from_secs(2);

impl StorageClient {
    /// Create a new storage client.
    pub fn new(config: StorageConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("reqwest Client::new() is infallible");

        Self {
            config,
            client,
            health_cache: tokio::sync::RwLock::new(None),
        }
    }

    /// Create from environment variables. Returns None if not configured.
    pub fn from_env() -> Option<Self> {
        let config = StorageConfig::from_env()?;
        Some(Self::new(config))
    }

    /// Auto-create the bucket if `auto_create_bucket` is enabled.
    pub async fn ensure_bucket(&self) -> Result<(), ApiError> {
        if !self.config.auto_create_bucket {
            return Ok(());
        }

        let exists = self.bucket_exists().await?;
        if exists {
            tracing::info!("bucket {} exists", self.config.bucket);
            return Ok(());
        }

        tracing::info!("creating bucket {}", self.config.bucket);
        let url = format!("{}/{}", self.config.endpoint, self.config.bucket);
        let req = self.client.put(&url);
        let req = sign_request(req, &self.config, "PUT", &url, "", &[]).await?;
        let resp = req
            .send()
            .await
            .map_err(|e| ApiError::ServiceUnavailable(format!("Failed to create bucket: {e}")))?;

        if !resp.status().is_success() {
            return Err(ApiError::ServiceUnavailable(format!(
                "Failed to create bucket: HTTP {}",
                resp.status()
            )));
        }

        tracing::info!("bucket {} created", self.config.bucket);
        Ok(())
    }

    /// Whether storage answers, accepts the credentials and has the bucket.
    pub async fn check(&self) -> Result<(), ApiError> {
        let status = tokio::time::timeout(CHECK_TIMEOUT, self.head_bucket())
            .await
            .map_err(|_| {
                ApiError::ServiceUnavailable(format!("Storage silent for {CHECK_TIMEOUT:?}"))
            })??;
        if !status.is_success() {
            return Err(ApiError::ServiceUnavailable(format!(
                "Bucket {} not usable: HTTP {status}",
                self.config.bucket
            )));
        }
        Ok(())
    }

    async fn bucket_exists(&self) -> Result<bool, ApiError> {
        Ok(self.head_bucket().await?.is_success())
    }

    async fn head_bucket(&self) -> Result<reqwest::StatusCode, ApiError> {
        let url = format!("{}/{}", self.config.endpoint, self.config.bucket);
        let req = self.client.head(&url);
        let req = sign_request(req, &self.config, "HEAD", &url, "", &[]).await?;
        let resp = req
            .send()
            .await
            .map_err(|e| ApiError::ServiceUnavailable(format!("Storage unreachable: {e}")))?;
        Ok(resp.status())
    }
}

/// Sign a request with AWS SigV4 for internal use (e.g., bucket operations).
async fn sign_request(
    req: reqwest::RequestBuilder,
    config: &StorageConfig,
    method: &str,
    url: &str,
    content_type: &str,
    body: &[u8],
) -> Result<reqwest::RequestBuilder, ApiError> {
    let signed = client::sign_request(config, method, url, content_type, body)?;
    Ok(req
        .header("Host", &signed.host)
        .header("X-Amz-Date", &signed.amz_date)
        .header("X-Amz-Content-Sha256", &signed.payload_hash)
        .header("Authorization", &signed.authorization))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    /// `check` against a storage that gives this answer.
    async fn check_with(answer: wiremock::ResponseTemplate) -> Result<(), ApiError> {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("HEAD"))
            .and(wiremock::matchers::path("/test-bucket"))
            .respond_with(answer)
            .mount(&server)
            .await;
        check_endpoint(server.uri()).await
    }

    async fn check_endpoint(endpoint: String) -> Result<(), ApiError> {
        StorageClient::new(StorageConfig {
            public_endpoint: endpoint.clone(),
            endpoint,
            access_key: "dummy_access_key".to_string(),
            secret_key: "dummy_secret_key".to_string(),
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            auto_create_bucket: false,
        })
        .check()
        .await
    }

    #[tokio::test]
    async fn check_wants_a_usable_bucket_soon() {
        use wiremock::ResponseTemplate;
        assert!(check_with(ResponseTemplate::new(200)).await.is_ok());
        for status in [403, 404, 500] {
            let result = check_with(ResponseTemplate::new(status)).await;
            assert!(result.is_err(), "HTTP {status}");
        }
        assert!(
            check_endpoint("http://127.0.0.1:1".to_string())
                .await
                .is_err()
        );
        let start = std::time::Instant::now();
        let slow = ResponseTemplate::new(200).set_delay(Duration::from_secs(20));
        assert!(check_with(slow).await.is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn config_from_env_missing_returns_none() {
        // SAFETY: test-only, single-threaded context
        unsafe {
            std::env::remove_var("RUSTFS_ENDPOINT");
        }
        assert!(StorageConfig::from_env().is_none());
    }

    #[test]
    #[serial]
    fn config_from_env_with_change_me_returns_none() {
        // SAFETY: test-only, serialised with #[serial]
        unsafe {
            std::env::set_var("RUSTFS_ENDPOINT", "http://localhost:9000");
            std::env::set_var("RUSTFS_ACCESS_KEY", "CHANGE_ME");
            std::env::set_var("RUSTFS_SECRET_KEY", "secret");
        }
        assert!(StorageConfig::from_env().is_none());
        unsafe {
            std::env::remove_var("RUSTFS_ENDPOINT");
            std::env::remove_var("RUSTFS_ACCESS_KEY");
            std::env::remove_var("RUSTFS_SECRET_KEY");
        }
    }

    #[test]
    #[serial]
    fn config_from_env_with_valid_values() {
        // SAFETY: test-only, serialised with #[serial]
        unsafe {
            std::env::set_var("RUSTFS_ENDPOINT", "http://localhost:9000");
            std::env::set_var("RUSTFS_ACCESS_KEY", "valid-key");
            std::env::set_var("RUSTFS_SECRET_KEY", "valid-secret");
        }
        let config = StorageConfig::from_env().unwrap();
        assert_eq!(config.endpoint, "http://localhost:9000");
        assert_eq!(config.access_key, "valid-key");
        assert_eq!(config.secret_key, "valid-secret");
        assert_eq!(config.bucket, "fullstackhex");
        assert_eq!(config.region, "us-east-1");
        unsafe {
            std::env::remove_var("RUSTFS_ENDPOINT");
            std::env::remove_var("RUSTFS_ACCESS_KEY");
            std::env::remove_var("RUSTFS_SECRET_KEY");
        }
    }

    #[test]
    fn storage_client_new_creates_client() {
        let config = StorageConfig {
            endpoint: "http://localhost:9000".to_string(),
            public_endpoint: "http://pub.local:9000".to_string(),
            access_key: "dummy_access_key".to_string(),
            secret_key: "dummy_secret_key".to_string(),
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            auto_create_bucket: false,
        };
        let client = StorageClient::new(config);
        assert_eq!(client.config.bucket, "test-bucket");
        assert_eq!(client.config.region, "us-east-1");
    }
}
