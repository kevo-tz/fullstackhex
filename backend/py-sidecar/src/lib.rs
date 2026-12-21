pub mod signing;

pub use signing::SidecarIdentity;
use std::path::PathBuf;
use std::time::Duration;

/// Errors that can occur when communicating with the Python sidecar.
#[derive(Debug, thiserror::Error)]
pub enum SidecarError {
    #[error("socket not found at {0}")]
    SocketNotFound(PathBuf),
    #[error("connection failed: {0}")]
    ConnectionFailed(String),
    #[error("request timed out after {0:?}")]
    Timeout(Duration),
    #[error("invalid JSON response: {0}")]
    InvalidResponse(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("HTTP error from sidecar: {status} — {body}")]
    HttpError { status: u16, body: String },
}

#[derive(Clone)]
pub struct PythonSidecar {
    socket_path: PathBuf,
    timeout: Duration,
    max_retries: u32,
    /// `SIDECAR_SHARED_SECRET`, used to sign authenticated requests.
    shared_secret: Option<String>,
}

const MAX_HEADER_VALUE_LEN: usize = 256;
const BACKOFF_BASE_MS: u64 = 100;
const MAX_BACKOFF_MS: u64 = 30_000;

/// Compute exponential backoff for retry attempt (1-indexed).
fn backoff_for_attempt(attempt: u32) -> Duration {
    let raw_ms = BACKOFF_BASE_MS.saturating_mul(2u64.saturating_pow(attempt.saturating_sub(1)));
    Duration::from_millis(raw_ms.min(MAX_BACKOFF_MS))
}

/// Validate a header value: reject CR, LF, and overlong values.
fn validate_header_value(name: &str, value: &str) -> Result<(), SidecarError> {
    if value.contains('\r') || value.contains('\n') {
        return Err(SidecarError::InvalidInput(format!(
            "{} contains invalid characters",
            name
        )));
    }
    if value.len() > MAX_HEADER_VALUE_LEN {
        return Err(SidecarError::InvalidInput(format!(
            "{} exceeds maximum length (256 bytes)",
            name
        )));
    }
    Ok(())
}

impl PythonSidecar {
    /// Create a new handle with explicit configuration.
    pub fn new(socket_path: impl Into<PathBuf>, timeout: Duration, max_retries: u32) -> Self {
        Self {
            socket_path: socket_path.into(),
            timeout,
            max_retries,
            shared_secret: None,
        }
    }

    /// Set the secret used to sign requests made with a [`SidecarIdentity`].
    pub fn with_shared_secret(mut self, secret: impl Into<String>) -> Self {
        let secret = secret.into();
        self.shared_secret = (!secret.is_empty()).then_some(secret);
        self
    }

    /// Create from environment variables.
    /// Reads `PY_API_SOCKET` (preferred) or `PYTHON_SIDECAR_SOCKET` (deprecated),
    /// `PYTHON_SIDECAR_TIMEOUT_MS`, `PYTHON_SIDECAR_MAX_RETRIES`.
    pub fn from_env() -> Self {
        let socket_path = std::env::var("PY_API_SOCKET")
            .ok()
            .or_else(|| std::env::var("PYTHON_SIDECAR_SOCKET").ok())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp/fullstackhex-python.sock"));

        let timeout_ms: u64 = std::env::var("PYTHON_SIDECAR_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5000);

        let max_retries: u32 = std::env::var("PYTHON_SIDECAR_MAX_RETRIES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3)
            .min(10);

        Self {
            socket_path,
            timeout: Duration::from_millis(timeout_ms),
            max_retries,
            shared_secret: std::env::var("SIDECAR_SHARED_SECRET")
                .ok()
                .filter(|s| !s.is_empty()),
        }
    }

    /// Returns the configured socket path.
    pub fn socket_path(&self) -> &std::path::Path {
        &self.socket_path
    }

    /// Returns true if the socket file exists on disk.
    /// Does not verify that the socket accepts connections.
    pub fn is_available(&self) -> bool {
        self.socket_path.exists()
    }

    /// GET a path from the Python sidecar. Returns parsed JSON body.
    /// Checks socket existence before connecting.
    /// Retries connection failures up to `max_retries` with backoff.
    /// Generates a UUIDv4 trace_id and sends it as an x-trace-id header.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use py_sidecar::PythonSidecar;
    /// use std::time::Duration;
    ///
    /// # async fn example() {
    /// let sidecar = PythonSidecar::new(
    ///     "/tmp/fullstackhex-python.sock",
    ///     Duration::from_secs(5),
    ///     3,
    /// );
    ///
    /// match sidecar.get("/health").await {
    ///     Ok(json) => println!("Health response: {json}"),
    ///     Err(e) => eprintln!("Sidecar error: {e}"),
    /// }
    /// # }
    /// ```
    pub async fn get(&self, path: &str) -> Result<serde_json::Value, SidecarError> {
        self.get_with_trace_id(path, &uuid::Uuid::new_v4().to_string(), None)
            .await
    }

    /// GET a path with auth headers forwarded to the Python sidecar.
    /// The request is signed per attempt with the configured shared secret,
    /// binding method, path, timestamp and a fresh nonce.
    pub async fn get_with_auth(
        &self,
        path: &str,
        auth_headers: SidecarIdentity<'_>,
    ) -> Result<serde_json::Value, SidecarError> {
        self.get_with_trace_id(path, &uuid::Uuid::new_v4().to_string(), Some(auth_headers))
            .await
    }

    /// GET a path with an explicit trace_id. Used when the caller wants to
    /// propagate an existing trace context rather than generating a new one.
    pub async fn get_with_trace_id(
        &self,
        path: &str,
        trace_id: &str,
        auth_headers: Option<SidecarIdentity<'_>>,
    ) -> Result<serde_json::Value, SidecarError> {
        self.do_get(path, Some(trace_id), auth_headers, self.max_retries)
            .await
    }

    /// GET raw bytes from a path. Returns the response body without JSON parsing.
    pub async fn get_raw(&self, path: &str) -> Result<Vec<u8>, SidecarError> {
        self.get_raw_with_trace_id(path, &uuid::Uuid::new_v4().to_string(), None)
            .await
    }

    /// GET raw bytes with an explicit trace_id.
    pub async fn get_raw_with_trace_id(
        &self,
        path: &str,
        trace_id: &str,
        auth_headers: Option<SidecarIdentity<'_>>,
    ) -> Result<Vec<u8>, SidecarError> {
        self.do_get_raw(path, Some(trace_id), auth_headers, self.max_retries)
            .await
    }

    /// GET raw bytes from a path without retries.
    /// For request paths where a negative cache absorbs outages, so backoff
    /// sleeps must not block handlers.
    pub async fn get_raw_quick(&self, path: &str) -> Result<Vec<u8>, SidecarError> {
        self.do_get_raw(path, None, None, 0).await
    }

    async fn do_get(
        &self,
        path: &str,
        trace_id: Option<&str>,
        auth_headers: Option<SidecarIdentity<'_>>,
        max_retries: u32,
    ) -> Result<serde_json::Value, SidecarError> {
        let body = self
            .do_request_inner(path, trace_id, auth_headers, max_retries)
            .await?;
        serde_json::from_slice(&body).map_err(|e| SidecarError::InvalidResponse(e.to_string()))
    }

    async fn do_get_raw(
        &self,
        path: &str,
        trace_id: Option<&str>,
        auth_headers: Option<SidecarIdentity<'_>>,
        max_retries: u32,
    ) -> Result<Vec<u8>, SidecarError> {
        self.do_request_inner(path, trace_id, auth_headers, max_retries)
            .await
    }

    /// Shared retry-with-backoff loop. Calls perform_request and handles
    /// status-code checks, retries, and fast-fail classification.
    async fn do_request_inner(
        &self,
        path: &str,
        trace_id: Option<&str>,
        auth_headers: Option<SidecarIdentity<'_>>,
        max_retries: u32,
    ) -> Result<Vec<u8>, SidecarError> {
        if !self.is_available() {
            return Err(SidecarError::SocketNotFound(self.socket_path.clone()));
        }

        let mut last_error = None;

        for attempt in 0..=max_retries {
            if attempt > 0 {
                let backoff = backoff_for_attempt(attempt);
                tokio::time::sleep(backoff).await;
            }

            match tokio::time::timeout(
                self.timeout,
                self.perform_request(path, trace_id, auth_headers),
            )
            .await
            {
                Ok(Ok((status_code, body))) => {
                    if status_code >= 400 {
                        let body_str = String::from_utf8_lossy(&body).to_string();
                        return Err(SidecarError::HttpError {
                            status: status_code,
                            body: body_str,
                        });
                    }
                    return Ok(body);
                }
                Ok(Err(e)) => {
                    // Fast-fail on non-retryable errors
                    match &e {
                        SidecarError::SocketNotFound(_)
                        | SidecarError::InvalidResponse(_)
                        | SidecarError::InvalidInput(_)
                        | SidecarError::HttpError { .. } => return Err(e),
                        SidecarError::ConnectionFailed(_) | SidecarError::Timeout(_) => {
                            last_error = Some(e);
                        }
                    }
                }
                Err(_elapsed) => {
                    last_error = Some(SidecarError::Timeout(self.timeout));
                }
            }
        }

        Err(last_error.unwrap_or(SidecarError::Timeout(self.timeout)))
    }

    async fn perform_request(
        &self,
        path: &str,
        trace_id: Option<&str>,
        auth_headers: Option<SidecarIdentity<'_>>,
    ) -> Result<(u16, Vec<u8>), SidecarError> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixStream;

        // Validate path to prevent HTTP header injection
        validate_header_value("path", path)?;

        // Validate trace_id
        if let Some(tid) = trace_id {
            validate_header_value("trace_id", tid)?;
        }

        // Validate auth headers
        if let Some(id) = auth_headers {
            if self.shared_secret.is_none() {
                return Err(SidecarError::InvalidInput(
                    "SIDECAR_SHARED_SECRET is not configured".into(),
                ));
            }
            validate_header_value("X-User-Id", id.user_id)?;
            validate_header_value("X-User-Email", id.email)?;
            validate_header_value("X-User-Name", id.name)?;
        }

        let mut stream = UnixStream::connect(&self.socket_path)
            .await
            .map_err(|e| SidecarError::ConnectionFailed(e.to_string()))?;

        let mut request = if let Some(tid) = trace_id {
            format!(
                "GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nx-trace-id: {}\r\n",
                path, tid
            )
        } else {
            format!(
                "GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n",
                path
            )
        };

        if let Some(id) = auth_headers {
            let secret = self.shared_secret.as_deref().ok_or_else(|| {
                SidecarError::InvalidInput("SIDECAR_SHARED_SECRET is not configured".into())
            })?;
            // Fresh timestamp and nonce per attempt, so retries are not replays.
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let nonce = uuid::Uuid::new_v4().to_string();
            let signature = signing::sign(
                secret,
                &signing::SignedFields {
                    method: "GET",
                    path,
                    identity: id,
                    timestamp,
                    nonce: &nonce,
                },
            )?;
            request.push_str(&format!(
                "X-User-Id: {}\r\nX-User-Email: {}\r\nX-User-Name: {}\r\nX-Timestamp: {}\r\nX-Nonce: {}\r\nX-Auth-Signature: {}\r\n",
                id.user_id, id.email, id.name, timestamp, nonce, signature,
            ));
        }

        request.push_str("\r\n");

        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|e| SidecarError::ConnectionFailed(e.to_string()))?;

        const MAX_RESPONSE_SIZE: usize = 1_048_576; // 1 MiB
        const OVERREAD_BY: u64 = 1;
        let mut response = Vec::new();
        stream
            .take(MAX_RESPONSE_SIZE as u64 + OVERREAD_BY)
            .read_to_end(&mut response)
            .await
            .map_err(|e| SidecarError::ConnectionFailed(e.to_string()))?;

        if response.len() > MAX_RESPONSE_SIZE {
            return Err(SidecarError::InvalidResponse(
                "response exceeded maximum allowed size".into(),
            ));
        }

        // Find end of HTTP headers
        let body_start = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|p| p + 4)
            .ok_or_else(|| SidecarError::InvalidResponse("missing HTTP header separator".into()))?;

        let body = response[body_start..].to_vec();

        // Parse status code from headers
        let headers = std::str::from_utf8(&response[..body_start])
            .map_err(|e| SidecarError::InvalidResponse(e.to_string()))?;

        let status_code = headers
            .lines()
            .next()
            .and_then(|status_line| {
                let parts: Vec<&str> = status_line.split_whitespace().collect();
                if parts.len() >= 2 {
                    parts[1].parse::<u16>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(502);

        Ok((status_code, body))
    }

    /// Convenience: GET /health from the sidecar.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use py_sidecar::PythonSidecar;
    /// use std::time::Duration;
    ///
    /// # async fn example() {
    /// let sidecar = PythonSidecar::new(
    ///     "/tmp/fullstackhex-python.sock",
    ///     Duration::from_secs(5),
    ///     3,
    /// );
    ///
    /// match sidecar.health().await {
    ///     Ok(json) => println!("Sidecar healthy: {json}"),
    ///     Err(e) => eprintln!("Sidecar unhealthy: {e}"),
    /// }
    /// # }
    /// ```
    pub async fn health(&self) -> Result<serde_json::Value, SidecarError> {
        let trace_id = uuid::Uuid::new_v4().to_string();
        tracing::info!(%trace_id, target = "py_sidecar", "health check");
        let start = std::time::Instant::now();
        let result = self.get_with_trace_id("/health", &trace_id, None).await;
        let duration_ms = start.elapsed().as_millis() as u64;
        match &result {
            Ok(_) => {
                tracing::info!(%trace_id, duration_ms, target = "py_sidecar", "health check OK")
            }
            Err(e) => {
                tracing::warn!(%trace_id, duration_ms, error = %e, target = "py_sidecar", "health check failed")
            }
        }
        result
    }

    /// GET /health from the sidecar without retries.
    /// Used in request paths where a negative cache absorbs outages, so
    /// backoff sleeps must not block handlers.
    pub async fn health_quick(&self) -> Result<serde_json::Value, SidecarError> {
        let trace_id = uuid::Uuid::new_v4().to_string();
        tracing::info!(%trace_id, target = "py_sidecar", "health check");
        let start = std::time::Instant::now();
        let result = self.do_get("/health", Some(&trace_id), None, 0).await;
        let duration_ms = start.elapsed().as_millis() as u64;
        match &result {
            Ok(_) => {
                tracing::info!(%trace_id, duration_ms, target = "py_sidecar", "health check OK")
            }
            Err(e) => {
                tracing::warn!(%trace_id, duration_ms, error = %e, target = "py_sidecar", "health check failed")
            }
        }
        result
    }
}

#[cfg(test)]
mod proptests;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn validate_header_value_rejects_cr() {
        assert!(validate_header_value("X-Test", "val\r\nInjected").is_err());
    }

    #[test]
    fn validate_header_value_rejects_lf() {
        assert!(validate_header_value("X-Test", "val\nInjected").is_err());
    }

    #[test]
    fn validate_header_value_rejects_overlong() {
        let long = "a".repeat(257);
        assert!(validate_header_value("X-Test", &long).is_err());
    }

    #[test]
    fn validate_header_value_accepts_valid() {
        assert!(validate_header_value("X-Test", "normal-value").is_ok());
        assert!(validate_header_value("X-Test", "").is_ok());
    }

    #[test]
    fn new_sets_fields() {
        let sc = PythonSidecar::new("/tmp/test.sock", Duration::from_secs(3), 5);
        assert_eq!(sc.socket_path, PathBuf::from("/tmp/test.sock"));
        assert_eq!(sc.timeout, Duration::from_secs(3));
        assert_eq!(sc.max_retries, 5);
    }

    #[test]
    #[serial_test::serial]
    fn from_env_defaults() {
        // SAFETY: serial_test ensures no other test mutates env vars concurrently.
        unsafe {
            std::env::remove_var("PYTHON_SIDECAR_SOCKET");
            std::env::remove_var("PYTHON_SIDECAR_TIMEOUT_MS");
            std::env::remove_var("PYTHON_SIDECAR_MAX_RETRIES");
        }
        let sc = PythonSidecar::from_env();
        assert_eq!(
            sc.socket_path,
            PathBuf::from("/tmp/fullstackhex-python.sock")
        );
        assert_eq!(sc.timeout, Duration::from_millis(5000));
        assert_eq!(sc.max_retries, 3);
    }

    #[test]
    #[serial_test::serial]
    fn from_env_overrides() {
        // SAFETY: serial_test ensures no other test mutates env vars concurrently.
        unsafe {
            std::env::set_var("PYTHON_SIDECAR_SOCKET", "/custom/path.sock");
            std::env::set_var("PYTHON_SIDECAR_TIMEOUT_MS", "2000");
            std::env::set_var("PYTHON_SIDECAR_MAX_RETRIES", "1");
        }
        let sc = PythonSidecar::from_env();
        assert_eq!(sc.socket_path, PathBuf::from("/custom/path.sock"));
        assert_eq!(sc.timeout, Duration::from_millis(2000));
        assert_eq!(sc.max_retries, 1);
        unsafe {
            std::env::remove_var("PYTHON_SIDECAR_SOCKET");
            std::env::remove_var("PYTHON_SIDECAR_TIMEOUT_MS");
            std::env::remove_var("PYTHON_SIDECAR_MAX_RETRIES");
        }
    }

    #[test]
    fn is_available_true() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        // NamedTempFile creates a real file — we just need a path that exists
        let sc = PythonSidecar::new(tmp.path().to_path_buf(), Duration::from_secs(1), 1);
        assert!(sc.is_available());
        // Cleanup: tempfile drops the file, but we already know it existed
        drop(tmp);
    }

    #[test]
    fn is_available_false() {
        let sc = PythonSidecar::new(
            "/tmp/__nonexistent_fullstackhex_test__.sock",
            Duration::from_secs(1),
            1,
        );
        assert!(!sc.is_available());
    }

    #[test]
    fn health_delegates_to_get() {
        // Verify health() uses the right path by checking the error type.
        // With a nonexistent socket, get("/health") → SocketNotFound.
        let sc = PythonSidecar::new(
            "/tmp/__nonexistent_health_test__.sock",
            Duration::from_secs(1),
            1,
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(sc.health());
        assert!(matches!(result, Err(SidecarError::SocketNotFound(_))));
    }

    #[tokio::test]
    async fn get_socket_not_found_immediate() {
        let sc = PythonSidecar::new(
            "/tmp/__nonexistent_get_test__.sock",
            Duration::from_secs(1),
            3,
        );
        let result = sc.get("/health").await;
        assert!(matches!(result, Err(SidecarError::SocketNotFound(_))));
    }

    #[tokio::test]
    async fn get_with_auth_validates_headers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth-val.sock");
        std::fs::File::create(&path).unwrap();
        let sc = PythonSidecar::new(path, Duration::from_secs(1), 0).with_shared_secret("s");
        // CR in name should be rejected
        let result = sc
            .get_with_auth(
                "/health",
                SidecarIdentity {
                    user_id: "user-1",
                    email: "a@b.com",
                    name: "bad\nname",
                },
            )
            .await;
        assert!(matches!(result, Err(SidecarError::InvalidInput(_))));
    }

    #[tokio::test]
    async fn get_with_auth_requires_shared_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth-nosecret.sock");
        std::fs::File::create(&path).unwrap();
        let sc = PythonSidecar::new(path, Duration::from_secs(1), 0);
        let id = SidecarIdentity {
            user_id: "u",
            email: "a@b.com",
            name: "N",
        };
        let result = sc.get_with_auth("/x", id).await;
        assert!(matches!(result, Err(SidecarError::InvalidInput(_))));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn get_with_auth_sends_verifiable_signature() {
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let (sc, _dir) = with_mock_server("signed.sock", |mut stream| async move {
            let mut buf = vec![0u8; 4096];
            let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf)
                .await
                .unwrap();
            let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{}")
                .await
                .unwrap();
            stream.shutdown().await.ok();
        })
        .await;
        let sc = sc.with_shared_secret("shared");
        let id = SidecarIdentity {
            user_id: "u-9",
            email: "a@b.com",
            name: "José",
        };
        sc.get_with_auth("/notes?limit=5", id).await.unwrap();
        let req = rx.await.unwrap();
        let header = |name: &str| {
            req.lines()
                .find_map(|l| l.strip_prefix(&format!("{name}: ")))
                .unwrap()
                .to_string()
        };
        let fields = signing::SignedFields {
            method: "GET",
            path: "/notes?limit=5",
            identity: id,
            timestamp: header("X-Timestamp").parse().unwrap(),
            nonce: &header("X-Nonce"),
        };
        assert!(signing::verify(
            "shared",
            &fields,
            &header("X-Auth-Signature")
        ));
    }

    /// Spawn a mock Unix socket server that accepts one connection and
    /// calls `respond` with the accepted stream. Returns the sidecar handle
    /// and the temporary directory (kept alive so the socket file persists).
    async fn with_mock_server<F, Fut>(
        sock_name: &str,
        respond: F,
    ) -> (PythonSidecar, tempfile::TempDir)
    where
        F: FnOnce(tokio::net::UnixStream) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join(sock_name);
        let sc = PythonSidecar::new(&sock_path, Duration::from_secs(2), 0);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
            let _ = ready_tx.send(());
            let (stream, _) = listener.accept().await.unwrap();
            respond(stream).await;
        });

        ready_rx.await.unwrap();
        (sc, dir)
    }

    // ------------------------------------------------------------------
    // Socket integration tests
    // ------------------------------------------------------------------

    #[tokio::test]
    #[serial_test::serial]
    async fn get_happy_path_via_socket() {
        let (sc, _dir) = with_mock_server("happy.sock", |mut stream| async move {
            let response =
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"status\":\"ok\"}";
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.ok();
            tokio::time::sleep(Duration::from_millis(200)).await;
        })
        .await;
        let result = sc.get("/health").await;
        assert!(result.is_ok(), "expected Ok, got {:?}", result);
        assert_eq!(result.unwrap()["status"], "ok");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn get_http_error_via_socket() {
        let (sc, _dir) = with_mock_server("httperr.sock", |mut stream| async move {
            let response = "HTTP/1.1 500 Internal Server Error\r\n\r\nbang";
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.ok();
            tokio::time::sleep(Duration::from_millis(200)).await;
        })
        .await;
        let result = sc.get("/health").await;
        assert!(
            matches!(result, Err(SidecarError::HttpError { status: 500, .. })),
            "expected HttpError 500, got {:?}",
            result
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn get_invalid_json_via_socket() {
        let (sc, _dir) = with_mock_server("invalid.sock", |mut stream| async move {
            let response = "HTTP/1.1 200 OK\r\n\r\nnot-json";
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.ok();
            tokio::time::sleep(Duration::from_millis(200)).await;
        })
        .await;
        let result = sc.get("/health").await;
        assert!(
            matches!(result, Err(SidecarError::InvalidResponse(_))),
            "expected InvalidResponse, got {:?}",
            result
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn get_retries_on_connection_refused_via_socket() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("retry.sock");
        // Create file so is_available() passes, but no listener yet.
        // First connect attempt fails (ConnectionFailed), retry succeeds.
        std::fs::File::create(&sock_path).unwrap();
        let sc = PythonSidecar::new(sock_path.clone(), Duration::from_millis(500), 2);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            let _ = ready_tx.send(());
            // Wait for first attempt to fail and enter retry backoff
            tokio::time::sleep(Duration::from_millis(BACKOFF_BASE_MS * 2)).await;
            let _ = std::fs::remove_file(&sock_path);
            let listener = UnixListener::bind(&sock_path).unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            let response = "HTTP/1.1 200 OK\r\n\r\n{\"retry\":\"worked\"}";
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.ok();
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        ready_rx.await.unwrap();
        let result = sc.get("/health").await;
        assert!(result.is_ok(), "expected Ok after retry, got {:?}", result);
        assert_eq!(result.unwrap()["retry"], "worked");
    }

    #[tokio::test]
    async fn get_rejects_crlf_in_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crlf.sock");
        std::fs::File::create(&path).unwrap();
        let sc = PythonSidecar::new(path, Duration::from_secs(1), 0);
        let result = sc.get("/health\r\nX-Injected: true").await;
        assert!(matches!(result, Err(SidecarError::InvalidInput(_))));
    }

    #[tokio::test]
    async fn get_rejects_cr_only_in_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cr.sock");
        std::fs::File::create(&path).unwrap();
        let sc = PythonSidecar::new(path, Duration::from_secs(1), 0);
        let result = sc.get("/health\rX-Injected: true").await;
        assert!(matches!(result, Err(SidecarError::InvalidInput(_))));
    }

    #[tokio::test]
    async fn get_rejects_lf_only_in_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lf.sock");
        std::fs::File::create(&path).unwrap();
        let sc = PythonSidecar::new(path, Duration::from_secs(1), 0);
        let result = sc.get("/health\nX-Injected: true").await;
        assert!(matches!(result, Err(SidecarError::InvalidInput(_))));
    }

    #[tokio::test]
    async fn get_rejects_crlf_in_trace_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace-crlf.sock");
        std::fs::File::create(&path).unwrap();
        let sc = PythonSidecar::new(path, Duration::from_secs(1), 0);
        let result = sc
            .get_with_trace_id("/health", "test-id\r\nInjected", None)
            .await;
        assert!(matches!(result, Err(SidecarError::InvalidInput(_))));
    }

    #[tokio::test]
    async fn get_rejects_cr_only_in_trace_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace-cr.sock");
        std::fs::File::create(&path).unwrap();
        let sc = PythonSidecar::new(path, Duration::from_secs(1), 0);
        let result = sc
            .get_with_trace_id("/health", "test-id\rInjected", None)
            .await;
        assert!(matches!(result, Err(SidecarError::InvalidInput(_))));
    }

    #[tokio::test]
    async fn get_rejects_lf_only_in_trace_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace-lf.sock");
        std::fs::File::create(&path).unwrap();
        let sc = PythonSidecar::new(path, Duration::from_secs(1), 0);
        let result = sc
            .get_with_trace_id("/health", "test-id\nInjected", None)
            .await;
        assert!(matches!(result, Err(SidecarError::InvalidInput(_))));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn get_timeout_via_socket() {
        // Accept but never write — client should time out
        let (sc, _dir) = with_mock_server("timeout.sock", |mut stream| async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let _ = stream.shutdown().await;
        })
        .await;
        let result = sc.get("/health").await;
        assert!(
            matches!(result, Err(SidecarError::Timeout(_))),
            "expected Timeout, got {:?}",
            result
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn get_missing_json_fields_via_socket() {
        let (sc, _dir) = with_mock_server("missing.sock", |mut stream| async move {
            let response = "HTTP/1.1 200 OK\r\n\r\n{\"foo\":\"bar\"}";
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.ok();
            tokio::time::sleep(Duration::from_millis(200)).await;
        })
        .await;
        let result = sc.get("/health").await;
        // Parses successfully — missing fields are fine, JSON is valid
        assert!(result.is_ok(), "expected Ok, got {:?}", result);
        let v = result.unwrap();
        assert_eq!(v["foo"], "bar");
        // Verify no spurious status field
        assert!(v.get("status").is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn get_empty_body_via_socket() {
        let (sc, _dir) = with_mock_server("empty.sock", |mut stream| async move {
            let response = "HTTP/1.1 200 OK\r\n\r\n";
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.ok();
            tokio::time::sleep(Duration::from_millis(200)).await;
        })
        .await;
        let result = sc.get("/health").await;
        assert!(
            matches!(result, Err(SidecarError::InvalidResponse(_))),
            "expected InvalidResponse for empty body, got {:?}",
            result
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn get_trace_id_propagation_via_socket() {
        let (sc, _dir) = with_mock_server("trace.sock", |mut stream| async move {
            use tokio::io::AsyncReadExt;
            let mut buf = [0u8; 512];
            let n = stream.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]);
            let received = request.contains("x-trace-id:") && request.contains("qa-propagate-123");
            let response = format!(
                "HTTP/1.1 200 OK\r\n\r\n{{\"status\":\"ok\",\"trace_present\":{}}}",
                received
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.ok();
            tokio::time::sleep(Duration::from_millis(200)).await;
        })
        .await;
        let result = sc
            .get_with_trace_id("/health", "qa-propagate-123", None)
            .await;
        assert!(result.is_ok(), "expected Ok, got {:?}", result);
        let v = result.unwrap();
        assert_eq!(v["status"], "ok");
        assert!(v["trace_present"].as_bool().unwrap_or(false));
    }

    // ── Backoff calculation tests ───────────────────────────────────────

    #[test]
    fn backoff_attempt_1_is_base() {
        let d = backoff_for_attempt(1);
        assert_eq!(d, Duration::from_millis(100));
    }

    #[test]
    fn backoff_attempt_2_doubles() {
        let d = backoff_for_attempt(2);
        assert_eq!(d, Duration::from_millis(200));
    }

    #[test]
    fn backoff_attempt_9_is_25s() {
        let d = backoff_for_attempt(9);
        assert_eq!(d, Duration::from_millis(25600));
    }

    #[test]
    fn backoff_attempt_10_saturates() {
        let d = backoff_for_attempt(10);
        assert_eq!(d, Duration::from_millis(MAX_BACKOFF_MS));
    }

    #[test]
    fn backoff_attempt_3_is_400ms() {
        let d = backoff_for_attempt(3);
        assert_eq!(d, Duration::from_millis(400));
    }

    #[test]
    fn backoff_saturates_at_max() {
        for attempt in 9..=20 {
            let d = backoff_for_attempt(attempt);
            assert!(
                d <= Duration::from_millis(MAX_BACKOFF_MS),
                "attempt {attempt}: {d:?} exceeds max",
            );
        }
    }
}
